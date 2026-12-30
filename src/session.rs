//! Review session model, builders for Flow A / Flow B `--ui`, persistence under
//! `<cache-dir>/reviews/<session-id>.json`, and the actions the web UI can perform
//! (resolve / skip / bulk exact / undo). All moves go through the shared safe mover.

use crate::cache::Cache;
use crate::grouper::{self, GroupingResult};
use crate::matcher::{MatchOptions, plan_match};
use crate::model::{ImageRecord, ScanSummary};
use crate::mover::{
    MoveRecord, RunManifest, dry_run_destination, dry_run_preview_destination, undo,
};
use crate::scanner::{ScanOptions, format_scan_summary, run_scan};
use crate::util;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const KIND_EXACT: &str = "exact";
pub const KIND_NEAR: &str = "near";
pub const KIND_FLOWB_NEAR: &str = "flowb_near";

pub const STATE_OPEN: &str = "open";
pub const STATE_RESOLVED: &str = "resolved";
pub const STATE_SKIPPED: &str = "skipped";

/// One record shown in a group card. Also serialized into the session JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRecord {
    pub id: String,
    pub path: String,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub keep_suggested: bool,
    pub keep_reason: String,
    pub badges: Vec<String>,
    pub thumb_url: String,
    pub full_url: String,
    /// Content hash (also used as the thumbnail cache key). Extra field, harmless to clients.
    #[serde(default)]
    pub sha256: String,
    /// Absolute path this record would move to if it is not kept (dry-run; collisions resolved
    /// with the same policy the mover uses, without reserving anything on disk).
    #[serde(default)]
    pub destination: String,
    /// Flow B role: `organised` or `backlog` (empty for Flow A).
    #[serde(default)]
    pub role: String,
    /// EXIF DateTimeOriginal (normalized `YYYY-MM-DD HH:MM:SS`), if present.
    #[serde(default)]
    pub exif_dt: Option<String>,
}

/// A file moved by a resolve / bulk action (for display and responses).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MovedInfo {
    pub src: String,
    pub dst: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewGroup {
    pub id: String,
    pub kind: String,
    pub records: Vec<ReviewRecord>,
    pub state: String,
    #[serde(default)]
    pub keep_suggested_ids: Vec<String>,
    #[serde(default)]
    pub resolved_keep: Vec<String>,
    #[serde(default)]
    pub moved: Vec<MovedInfo>,
    #[serde(default)]
    pub reclaimable: u64,
    /// Resolved dedupe root for this group's moves.
    #[serde(default)]
    pub dedupe_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionEntry {
    pub manifest: String,
    pub kind: String,
    pub group_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(default)]
    pub files_seen: usize,
    #[serde(default)]
    pub indexed_images: usize,
    #[serde(default)]
    pub unique_images: usize,
    #[serde(default)]
    pub exact_groups: usize,
    #[serde(default)]
    pub near_groups: usize,
    #[serde(default)]
    pub flowb_near_groups: usize,
    #[serde(default)]
    pub open_groups: usize,
    #[serde(default)]
    pub resolved_groups: usize,
    #[serde(default)]
    pub skipped_groups: usize,
    #[serde(default)]
    pub reclaimable_bytes: u64,
    #[serde(default)]
    pub moved_files: usize,
    #[serde(default)]
    pub moved_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewSession {
    pub session_id: String,
    /// `review` (Flow A) or `match` (Flow B `--ui`).
    pub flow: String,
    pub roots: Vec<String>,
    #[serde(default)]
    pub organized_root: Option<String>,
    #[serde(default)]
    pub backlog_root: Option<String>,
    pub dedupe_root: String,
    pub created_at: i64,
    pub summary: SessionSummary,
    pub groups: Vec<ReviewGroup>,
    #[serde(default)]
    pub actions: Vec<ActionEntry>,
}

#[derive(Debug)]
pub enum ActionError {
    NotFound(String),
    BadRequest(String),
    Conflict(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActionError::NotFound(m)
            | ActionError::BadRequest(m)
            | ActionError::Conflict(m) => f.write_str(m),
            ActionError::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ActionError {}

impl From<anyhow::Error> for ActionError {
    fn from(e: anyhow::Error) -> Self {
        ActionError::Internal(e)
    }
}

/// Per-run random bearer token (32 hex chars).
pub fn make_token() -> String {
    util::gen_uuid().replace('-', "")
}

fn short_hash(s: &str) -> String {
    util::sha256_hex(s.as_bytes())
}

pub fn record_id(path: &Path) -> String {
    format!("r{}", &short_hash(&util::path_to_string(path))[..16])
}

fn group_id(key: &str, used: &mut HashSet<String>) -> String {
    let base = format!("g{}", &short_hash(key)[..12]);
    if used.insert(base.clone()) {
        return base;
    }
    for i in 1u32.. {
        let candidate = format!("{base}-{i}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

fn root_basename(root: &Path) -> String {
    root.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".to_string())
}

pub fn session_id_for(parts: &[&str]) -> String {
    let mut s = String::new();
    for p in parts {
        s.push_str(p);
        s.push('\0');
    }
    short_hash(&s)[..16].to_string()
}

pub fn session_file_path(cache_dir: &Path, session_id: &str) -> PathBuf {
    cache_dir
        .join("reviews")
        .join(format!("{session_id}.json"))
}

pub fn save_session(session: &ReviewSession, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create review dir {}", parent.display()))?;
    }
    let data = serde_json::to_vec_pretty(session).context("cannot serialize review session")?;
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("session"),
        util::gen_uuid()
    ));
    fs::write(&tmp, &data).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot replace {}", path.display()));
    }
    Ok(())
}

pub fn load_session(path: &Path) -> Option<ReviewSession> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Companion badges: sibling `.MOV` / `.AAE` with the same stem in the same directory.
fn companion_badges(path: &Path, dir_cache: &mut HashMap<PathBuf, HashSet<String>>) -> Vec<String> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().to_lowercase()) else {
        return Vec::new();
    };
    let names = dir_cache
        .entry(parent.to_path_buf())
        .or_insert_with(|| {
            fs::read_dir(parent)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_lowercase())
                        .collect()
                })
                .unwrap_or_default()
        });
    let mut badges = Vec::new();
    if names.contains(&format!("{stem}.mov")) {
        badges.push("has .MOV companion".to_string());
    }
    if names.contains(&format!("{stem}.aae")) {
        badges.push("has .AAE companion".to_string());
    }
    badges
}

fn review_record(
    rec: &ImageRecord,
    keep_suggested: bool,
    keep_reason: &str,
    dir_cache: &mut HashMap<PathBuf, HashSet<String>>,
) -> ReviewRecord {
    let id = record_id(&rec.path);
    ReviewRecord {
        thumb_url: format!("/thumb/{id}"),
        full_url: format!("/file/{id}"),
        id,
        path: util::path_to_string(&rec.path),
        size: rec.size,
        width: rec.width,
        height: rec.height,
        keep_suggested,
        keep_reason: if keep_suggested {
            keep_reason.to_string()
        } else {
            String::new()
        },
        badges: companion_badges(&rec.path, dir_cache),
        sha256: rec.sha256.clone(),
        destination: String::new(),
        role: String::new(),
        exif_dt: rec.exif_dt.clone(),
    }
}

fn flow_a_groups(records: &[ImageRecord]) -> Vec<ReviewGroup> {
    let grouping: GroupingResult = grouper::group_records(records, None);
    let mut used = HashSet::new();
    let mut dir_cache = HashMap::new();
    let mut groups = Vec::new();

    for g in &grouping.exact_groups {
        let mut recs = Vec::new();
        for m in &g.members {
            let suggested = m.path == g.keep;
            recs.push(review_record(m, suggested, &g.keep_reason, &mut dir_cache));
        }
        let suggested_ids: Vec<String> = recs
            .iter()
            .filter(|r| r.keep_suggested)
            .map(|r| r.id.clone())
            .collect();
        groups.push(ReviewGroup {
            id: group_id(&format!("exact:{}", g.sha256), &mut used),
            kind: KIND_EXACT.to_string(),
            records: recs,
            state: STATE_OPEN.to_string(),
            keep_suggested_ids: suggested_ids,
            resolved_keep: Vec::new(),
            moved: Vec::new(),
            reclaimable: g.reclaimable,
            dedupe_root: String::new(),
        });
    }

    for g in &grouping.near_groups {
        let mut recs = Vec::new();
        for m in &g.members {
            let suggested = m.path == g.keep;
            recs.push(review_record(m, suggested, &g.keep_reason, &mut dir_cache));
        }
        let suggested_ids: Vec<String> = recs
            .iter()
            .filter(|r| r.keep_suggested)
            .map(|r| r.id.clone())
            .collect();
        groups.push(ReviewGroup {
            id: group_id(
                &format!("near:{}", util::path_to_string(&g.seed)),
                &mut used,
            ),
            kind: KIND_NEAR.to_string(),
            records: recs,
            state: STATE_OPEN.to_string(),
            keep_suggested_ids: suggested_ids,
            resolved_keep: Vec::new(),
            moved: Vec::new(),
            reclaimable: g.reclaimable,
            dedupe_root: String::new(),
        });
    }

    groups
}

pub fn recompute_summary(session: &mut ReviewSession) {
    let mut s = session.summary.clone();
    s.exact_groups = session
        .groups
        .iter()
        .filter(|g| g.kind == KIND_EXACT)
        .count();
    s.near_groups = session
        .groups
        .iter()
        .filter(|g| g.kind == KIND_NEAR)
        .count();
    s.flowb_near_groups = session
        .groups
        .iter()
        .filter(|g| g.kind == KIND_FLOWB_NEAR)
        .count();
    s.open_groups = session
        .groups
        .iter()
        .filter(|g| g.state == STATE_OPEN)
        .count();
    s.resolved_groups = session
        .groups
        .iter()
        .filter(|g| g.state == STATE_RESOLVED)
        .count();
    s.skipped_groups = session
        .groups
        .iter()
        .filter(|g| g.state == STATE_SKIPPED)
        .count();
    s.reclaimable_bytes = session
        .groups
        .iter()
        .filter(|g| g.state == STATE_OPEN)
        .map(|g| g.reclaimable)
        .sum();
    s.moved_files = session
        .groups
        .iter()
        .filter(|g| g.state == STATE_RESOLVED)
        .map(|g| g.moved.len())
        .sum();
    s.moved_bytes = session
        .groups
        .iter()
        .filter(|g| g.state == STATE_RESOLVED)
        .flat_map(|g| g.moved.iter())
        .map(|m| m.size)
        .sum();
    session.summary = s;
}

fn base_summary(scan: &ScanSummary) -> SessionSummary {
    SessionSummary {
        files_seen: scan.files_seen,
        indexed_images: scan.indexed_images,
        unique_images: scan.unique_images,
        ..SessionSummary::default()
    }
}

/// Result of preparing a session (before binding the server).
pub struct PreparedSession {
    pub session: ReviewSession,
    pub session_path: PathBuf,
    pub preflight: String,
    pub resumed: bool,
}

/// Flow A: scan (incremental), group exact + near, and build/resume the review session.
pub fn prepare_flow_a(
    dirs: &[PathBuf],
    out: Option<&Path>,
    workers: usize,
    cache_dir: &Path,
) -> Result<PreparedSession> {
    if dirs.is_empty() {
        bail!("review needs at least one directory");
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    for d in dirs {
        let root = d
            .canonicalize()
            .with_context(|| format!("cannot access directory {}", d.display()))?;
        if !root.is_dir() {
            bail!("not a directory: {}", d.display());
        }
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let dedupe_root = match out {
        Some(o) => util::absolutize_best(o),
        None => roots[0].join("_photodedupe").join("dedupe"),
    };

    let outcome = run_scan(&ScanOptions {
        dirs: roots.clone(),
        workers,
        cache_dir: cache_dir.to_path_buf(),
        dedupe_root: Some(dedupe_root.clone()),
        warn_dedupe_dev: true,
    })?;
    let mut preflight = format_scan_summary(&outcome.summary);

    let root_strings: Vec<String> = roots.iter().map(|r| util::path_to_string(r)).collect();
    let dedupe_str = util::path_to_string(&dedupe_root);
    let mut id_parts: Vec<&str> = vec!["review", dedupe_str.as_str()];
    for r in &root_strings {
        id_parts.push(r.as_str());
    }
    let session_id = session_id_for(&id_parts);
    let session_path = session_file_path(cache_dir, &session_id);

    if let Some(mut saved) = load_session(&session_path)
        && saved.flow == "review"
    {
        populate_destinations(&mut saved);
        preflight.push_str(&format_dedupe_preflight(&saved));
        return Ok(PreparedSession {
            session: saved,
            session_path,
            preflight,
            resumed: true,
        });
    }

    let groups = flow_a_groups(&outcome.records);
    let mut session = ReviewSession {
        session_id,
        flow: "review".to_string(),
        roots: root_strings,
        organized_root: None,
        backlog_root: None,
        dedupe_root: dedupe_str,
        created_at: util::now_unix(),
        summary: base_summary(&outcome.summary),
        groups,
        actions: Vec::new(),
    };
    populate_destinations(&mut session);
    recompute_summary(&mut session);
    preflight.push_str(&format_dedupe_preflight(&session));
    save_session(&session, &session_path)?;
    Ok(PreparedSession {
        session,
        session_path,
        preflight,
        resumed: false,
    })
}

/// Flow B: dry-run match plan, serve near matches for review (exact stays CLI `--apply`).
pub fn prepare_flow_b(
    organized: &Path,
    backlog: &Path,
    out: Option<&Path>,
    workers: usize,
    cache_dir: &Path,
) -> Result<PreparedSession> {
    let opts = MatchOptions {
        organized: organized.to_path_buf(),
        backlog: backlog.to_path_buf(),
        apply: false,
        out: out.map(|p| p.to_path_buf()),
        workers,
        cache_dir: cache_dir.to_path_buf(),
    };
    let plan = plan_match(&opts)?;
    let report = plan.clone().into_report(false, Vec::new(), None);
    let mut preflight = format_scan_summary(&plan.organized_summary);
    preflight.push_str(&format_scan_summary(&plan.backlog_summary));
    preflight.push_str(&crate::matcher::format_match_report(&report));

    let org_str = util::path_to_string(&plan.organized_root);
    let backlog_str = util::path_to_string(&plan.backlog_root);
    let dedupe_str = util::path_to_string(&plan.dedupe_root);
    let session_id = session_id_for(&[
        "match",
        org_str.as_str(),
        backlog_str.as_str(),
        dedupe_str.as_str(),
    ]);
    let session_path = session_file_path(cache_dir, &session_id);

    if let Some(mut saved) = load_session(&session_path)
        && saved.flow == "match"
    {
        populate_destinations(&mut saved);
        preflight.push_str(&format_dedupe_preflight(&saved));
        return Ok(PreparedSession {
            session: saved,
            session_path,
            preflight,
            resumed: true,
        });
    }

    let mut used = HashSet::new();
    let mut dir_cache = HashMap::new();
    let mut groups = Vec::new();
    for m in &plan.near {
        let keep_is_org = m.keep_path == m.organized.path;
        let reason = &m.keep_reason;
        let mut org_rec = review_record(&m.organized, keep_is_org, reason, &mut dir_cache);
        let mut backlog_rec = review_record(&m.backlog, !keep_is_org, reason, &mut dir_cache);
        org_rec.role = "organised".to_string();
        backlog_rec.role = "backlog".to_string();
        let suggested_ids: Vec<String> = [org_rec.id.clone(), backlog_rec.id.clone()]
            .into_iter()
            .filter(|id| {
                if keep_is_org {
                    *id == org_rec.id
                } else {
                    *id == backlog_rec.id
                }
            })
            .collect();
        let reclaimable = if keep_is_org {
            m.backlog.size
        } else {
            m.organized.size
        };
        groups.push(ReviewGroup {
            id: group_id(
                &format!("flowb:{}:{}", org_str, util::path_to_string(&m.backlog.path)),
                &mut used,
            ),
            kind: KIND_FLOWB_NEAR.to_string(),
            records: vec![org_rec, backlog_rec],
            state: STATE_OPEN.to_string(),
            keep_suggested_ids: suggested_ids,
            resolved_keep: Vec::new(),
            moved: Vec::new(),
            reclaimable,
            dedupe_root: String::new(),
        });
    }

    let mut summary = base_summary(&plan.organized_summary);
    summary.files_seen = plan.organized_summary.files_seen + plan.backlog_summary.files_seen;
    summary.indexed_images =
        plan.organized_summary.indexed_images + plan.backlog_summary.indexed_images;
    summary.unique_images =
        plan.organized_summary.unique_images + plan.backlog_summary.unique_images;
    let mut session = ReviewSession {
        session_id,
        flow: "match".to_string(),
        roots: vec![org_str.clone(), backlog_str.clone()],
        organized_root: Some(org_str),
        backlog_root: Some(backlog_str),
        dedupe_root: dedupe_str,
        created_at: util::now_unix(),
        summary,
        groups,
        actions: Vec::new(),
    };
    populate_destinations(&mut session);
    recompute_summary(&mut session);
    preflight.push_str(&format_dedupe_preflight(&session));
    save_session(&session, &session_path)?;
    Ok(PreparedSession {
        session,
        session_path,
        preflight,
        resumed: false,
    })
}

/// Where a moved file lands in the dedupe tree.
pub fn dedupe_dest(session: &ReviewSession, record_path: &Path) -> Result<PathBuf> {
    let dedupe = PathBuf::from(&session.dedupe_root);
    if session.flow == "review" {
        let roots: Vec<PathBuf> = session.roots.iter().map(PathBuf::from).collect();
        let mut best: Option<&PathBuf> = None;
        for r in &roots {
            if record_path.starts_with(r)
                && best.is_none_or(|b| r.as_os_str().len() > b.as_os_str().len())
            {
                best = Some(r);
            }
        }
        let root = best.ok_or_else(|| {
            anyhow!(
                "record {} is not under any review root",
                record_path.display()
            )
        })?;
        let rel = record_path
            .strip_prefix(root)
            .with_context(|| format!("cannot relativize {}", record_path.display()))?;
        if roots.len() == 1 {
            Ok(dedupe.join(rel))
        } else {
            Ok(dedupe.join(root_basename(root)).join(rel))
        }
    } else {
        if let Some(b) = &session.backlog_root {
            let bp = PathBuf::from(b);
            if record_path.starts_with(&bp) {
                let rel = record_path
                    .strip_prefix(&bp)
                    .with_context(|| format!("cannot relativize {}", record_path.display()))?;
                return Ok(dedupe.join(rel));
            }
        }
        if let Some(o) = &session.organized_root {
            let op = PathBuf::from(o);
            if record_path.starts_with(&op) {
                let rel = record_path
                    .strip_prefix(&op)
                    .with_context(|| format!("cannot relativize {}", record_path.display()))?;
                return Ok(dedupe.join(root_basename(&op)).join(rel));
            }
        }
        bail!(
            "record {} is not under backlog or organized root",
            record_path.display()
        )
    }
}

/// Fill each record's dry-run `destination` (absolute path if not kept) and each group's
/// resolved `dedupe_root`. Existing destinations are left alone so resumed sessions keep the
/// values recorded before files moved; records already moved get their actual `dst`.
pub fn populate_destinations(session: &mut ReviewSession) {
    let dedupe_root = session.dedupe_root.clone();
    let mut bases: Vec<Vec<Option<PathBuf>>> = Vec::with_capacity(session.groups.len());
    for g in &session.groups {
        let mut row = Vec::with_capacity(g.records.len());
        for rec in &g.records {
            let path = PathBuf::from(&rec.path);
            row.push(dedupe_dest(session, &path).ok());
        }
        bases.push(row);
    }
    let mut claimed: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for (gi, group) in session.groups.iter_mut().enumerate() {
        group.dedupe_root = dedupe_root.clone();
        let moved: Vec<(String, String)> = group
            .moved
            .iter()
            .map(|m| (m.src.clone(), m.dst.clone()))
            .collect();
        for (ri, rec) in group.records.iter_mut().enumerate() {
            if rec.destination.is_empty()
                && let Some((_, dst)) = moved.iter().find(|(src, _)| *src == rec.path)
            {
                rec.destination = dst.clone();
                continue;
            }
            if !rec.destination.is_empty() {
                continue;
            }
            let Some(base) = bases[gi][ri].as_ref() else {
                continue;
            };
            let dst = if rec.keep_suggested {
                dry_run_preview_destination(base, &mut claimed)
            } else {
                dry_run_destination(base, &mut claimed)
            };
            rec.destination = match dst {
                Ok(p) => util::path_to_string(&p),
                Err(_) => util::path_to_string(base),
            };
        }
    }
}

/// Preflight lines showing where files will go: the dedupe root and one example destination.
pub fn format_dedupe_preflight(session: &ReviewSession) -> String {
    let mut out = format!("Dedupe root: {}\n", session.dedupe_root);
    let mut example = None;
    for g in &session.groups {
        if let Some(r) = g
            .records
            .iter()
            .find(|r| !r.keep_suggested && !r.destination.is_empty())
        {
            example = Some(r.destination.clone());
            break;
        }
    }
    if example.is_none() {
        for g in &session.groups {
            if let Some(r) = g.records.iter().find(|r| !r.destination.is_empty()) {
                example = Some(r.destination.clone());
                break;
            }
        }
    }
    match example {
        Some(d) => out.push_str(&format!("Example destination: {d}\n")),
        None => out.push_str("Example destination: (no duplicate groups; nothing would move)\n"),
    }
    out
}

pub fn find_record(session: &ReviewSession, id: &str) -> Option<ReviewRecord> {
    for g in &session.groups {
        if let Some(r) = g.records.iter().find(|r| r.id == id) {
            return Some(r.clone());
        }
    }
    None
}

fn keep_reason_for_group(group: &ReviewGroup) -> String {
    group
        .records
        .iter()
        .find(|r| r.keep_suggested)
        .map(|r| r.keep_reason.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user selection".to_string())
}

fn move_group_files(
    session: &ReviewSession,
    cache_dir: &Path,
    manifest: &mut RunManifest,
    group: &ReviewGroup,
    keep_ids: &[String],
) -> Result<(Vec<MovedInfo>, Vec<MoveRecord>)> {
    let keep_set: HashSet<&str> = keep_ids.iter().map(|s| s.as_str()).collect();
    let kept_paths: Vec<String> = group
        .records
        .iter()
        .filter(|r| keep_set.contains(r.id.as_str()))
        .map(|r| r.path.clone())
        .collect();
    let matched_against = kept_paths.join("; ");
    let reason = format!(
        "{} group; keep: {}",
        group.kind,
        keep_reason_for_group(group)
    );
    let mut infos = Vec::new();
    let mut records = Vec::new();
    let mut cache_writer: Option<Cache> = None;
    for rec in &group.records {
        if keep_set.contains(rec.id.as_str()) {
            continue;
        }
        let src = PathBuf::from(&rec.path);
        let dst_base = dedupe_dest(session, &src)?;
        let mrec = manifest.record_move(
            &src,
            &dst_base,
            &rec.sha256,
            rec.size,
            &matched_against,
            &reason,
        )?;
        if cache_writer.is_none() {
            cache_writer = Cache::open(cache_dir).ok();
        }
        if let Some(c) = cache_writer.as_mut() {
            let _ = c.delete_path(&rec.path);
        }
        infos.push(MovedInfo {
            src: mrec.src.clone(),
            dst: mrec.dst.clone(),
            sha256: mrec.sha256.clone(),
            size: mrec.size,
        });
        records.push(mrec);
    }
    Ok((infos, records))
}

fn write_run_summary(
    manifest: &RunManifest,
    session: &ReviewSession,
    kind: &str,
    detail: &str,
    moved: &[MovedInfo],
) -> Result<()> {
    let bytes: u64 = moved.iter().map(|m| m.size).sum();
    let text = format!(
        "run_id: {}\nstarted: {}\nflow: {}\ndedupe_root: {}\naction: {}\n{}\nmoved: {}\nbytes_moved: {}\nmanifest: {}\n",
        manifest.run_id,
        util::format_iso(util::now_unix()),
        session.flow,
        session.dedupe_root,
        kind,
        detail,
        moved.len(),
        bytes,
        manifest.moves_path.display()
    );
    manifest.write_summary(&text)
}

/// Keep exactly `keep_ids` in the group; move the rest through the shared mover.
pub fn resolve_group(
    session: &mut ReviewSession,
    cache_dir: &Path,
    group_id: &str,
    keep_ids: &[String],
) -> Result<Value, ActionError> {
    let idx = session
        .groups
        .iter()
        .position(|g| g.id == group_id)
        .ok_or_else(|| ActionError::NotFound(format!("group not found: {group_id}")))?;
    let group = session.groups[idx].clone();
    if group.state != STATE_OPEN {
        return Err(ActionError::Conflict(format!(
            "group {group_id} is already {}",
            group.state
        )));
    }
    if keep_ids.is_empty() {
        return Err(ActionError::BadRequest(
            "keep must contain at least one record id".to_string(),
        ));
    }
    let record_ids: HashSet<&str> = group.records.iter().map(|r| r.id.as_str()).collect();
    let mut keep: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for id in keep_ids {
        if !record_ids.contains(id.as_str()) {
            return Err(ActionError::BadRequest(format!(
                "record {id} is not in group {group_id}"
            )));
        }
        if seen.insert(id.clone()) {
            keep.push(id.clone());
        }
    }

    let to_move = group
        .records
        .iter()
        .any(|r| !seen.contains(&r.id));

    let mut moved_infos: Vec<MovedInfo> = Vec::new();
    let mut manifest_path: Option<String> = None;

    if to_move {
        let dedupe_root = PathBuf::from(&session.dedupe_root);
        let mut manifest = RunManifest::create(&dedupe_root).map_err(ActionError::Internal)?;
        let (infos, _recs) =
            move_group_files(session, cache_dir, &mut manifest, &group, &keep)
                .map_err(ActionError::Internal)?;
        write_run_summary(
            &manifest,
            session,
            "group",
            &format!("group: {group_id}\nkind: {}\nkept: {}", group.kind, keep.join(", ")),
            &infos,
        )
        .map_err(ActionError::Internal)?;
        manifest_path = Some(util::path_to_string(&manifest.moves_path));
        moved_infos = infos;
        let entry = ActionEntry {
            manifest: manifest_path.clone().unwrap_or_default(),
            kind: "group".to_string(),
            group_ids: vec![group_id.to_string()],
        };
        session.actions.push(entry);
    }

    let g = &mut session.groups[idx];
    g.state = STATE_RESOLVED.to_string();
    g.resolved_keep = keep.clone();
    g.moved = moved_infos.clone();
    recompute_summary(session);

    let updated = session.groups[idx].clone();
    let undo_command = manifest_path
        .as_ref()
        .map(|m| format!("photodedupe undo {}", util::shell_quote(m)));
    Ok(json!({
        "group": updated,
        "groups": [updated],
        "moved": moved_infos,
        "moved_files": moved_infos.len(),
        "bytes_moved": moved_infos.iter().map(|m| m.size).sum::<u64>(),
        "manifest": manifest_path,
        "undo_command": undo_command,
        "summary": session.summary,
    }))
}

pub fn skip_group(session: &mut ReviewSession, group_id: &str) -> Result<Value, ActionError> {
    let idx = session
        .groups
        .iter()
        .position(|g| g.id == group_id)
        .ok_or_else(|| ActionError::NotFound(format!("group not found: {group_id}")))?;
    if session.groups[idx].state == STATE_RESOLVED {
        return Err(ActionError::Conflict(format!(
            "group {group_id} is already resolved"
        )));
    }
    session.groups[idx].state = STATE_SKIPPED.to_string();
    recompute_summary(session);
    let updated = session.groups[idx].clone();
    Ok(json!({
        "group": updated,
        "groups": [updated],
        "summary": session.summary,
    }))
}

/// Apply the suggested keep for every still-open exact group in one manifest.
pub fn bulk_exact(session: &mut ReviewSession, cache_dir: &Path) -> Result<Value, ActionError> {
    let open_indices: Vec<usize> = session
        .groups
        .iter()
        .enumerate()
        .filter(|(_, g)| g.kind == KIND_EXACT && g.state == STATE_OPEN)
        .map(|(i, _)| i)
        .collect();
    if open_indices.is_empty() {
        return Ok(json!({
            "moved": [],
            "moved_files": 0,
            "bytes_moved": 0,
            "groups_resolved": [],
            "groups": [],
            "manifest": null,
            "undo_command": null,
            "summary": session.summary,
            "counts": {"moved_files": 0, "groups": 0, "bytes": 0},
        }));
    }

    let dedupe_root = PathBuf::from(&session.dedupe_root);
    let mut manifest = RunManifest::create(&dedupe_root).map_err(ActionError::Internal)?;
    let mut all_infos: Vec<MovedInfo> = Vec::new();
    let mut per_group: Vec<(usize, Vec<String>, Vec<MovedInfo>)> = Vec::new();
    for &idx in &open_indices {
        let group = session.groups[idx].clone();
        let keep: Vec<String> = {
            let mut keep = Vec::new();
            for r in &group.records {
                if r.keep_suggested {
                    keep.push(r.id.clone());
                }
            }
            if keep.is_empty()
                && let Some(first) = group.records.first()
            {
                keep.push(first.id.clone());
            }
            keep
        };
        let (infos, _recs) =
            move_group_files(session, cache_dir, &mut manifest, &group, &keep)
                .map_err(ActionError::Internal)?;
        all_infos.extend(infos.clone());
        per_group.push((idx, keep, infos));
    }

    let group_ids: Vec<String> = per_group
        .iter()
        .map(|(i, _, _)| session.groups[*i].id.clone())
        .collect();
    let detail = format!(
        "groups: {}\nfiles: {}",
        group_ids.join(", "),
        all_infos.len()
    );
    write_run_summary(&manifest, session, "bulk_exact", &detail, &all_infos)
        .map_err(ActionError::Internal)?;
    let manifest_path = util::path_to_string(&manifest.moves_path);
    let undo_command = format!("photodedupe undo {}", util::shell_quote(&manifest_path));
    session.actions.push(ActionEntry {
        manifest: manifest_path.clone(),
        kind: "bulk".to_string(),
        group_ids: group_ids.clone(),
    });

    let mut updated_groups = Vec::new();
    for (idx, keep, infos) in per_group {
        let g = &mut session.groups[idx];
        g.state = STATE_RESOLVED.to_string();
        g.resolved_keep = keep;
        g.moved = infos;
        updated_groups.push(g.clone());
    }
    recompute_summary(session);

    let moved_count = all_infos.len();
    let bytes: u64 = all_infos.iter().map(|m| m.size).sum();
    let groups_count = group_ids.len();
    Ok(json!({
        "moved": all_infos,
        "moved_files": moved_count,
        "bytes_moved": bytes,
        "groups_resolved": group_ids,
        "groups": updated_groups,
        "manifest": manifest_path,
        "undo_command": undo_command,
        "summary": session.summary,
        "counts": {"moved_files": moved_count, "groups": groups_count, "bytes": bytes},
    }))
}

/// Undo the last successful action (group or bulk); repeated calls walk the stack backwards.
pub fn undo_last(session: &mut ReviewSession) -> Result<Value, ActionError> {
    let Some(action) = session.actions.last().cloned() else {
        return Ok(json!({
            "restored": [],
            "restored_count": 0,
            "already_undone": 0,
            "failures": [],
            "reopened_groups": [],
            "groups": [],
            "summary": session.summary,
            "message": "nothing to undo",
        }));
    };
    let report = undo(Path::new(&action.manifest)).map_err(ActionError::Internal)?;
    let failures: Vec<Value> = report
        .failures
        .iter()
        .map(|(src, err)| json!({"src": src, "error": err}))
        .collect();
    if !report.failures.is_empty() {
        return Ok(json!({
            "restored": report.restored,
            "restored_count": report.restored.len(),
            "already_undone": report.already_undone,
            "failures": failures,
            "reopened_groups": [],
            "groups": [],
            "summary": session.summary,
            "message": "undo completed with failures",
        }));
    }

    session.actions.pop();
    let reopened_ids: Vec<String> = action.group_ids.clone();
    let mut updated_groups = Vec::new();
    for gid in &reopened_ids {
        if let Some(g) = session.groups.iter_mut().find(|g| &g.id == gid) {
            g.state = STATE_OPEN.to_string();
            g.resolved_keep.clear();
            g.moved.clear();
            updated_groups.push(g.clone());
        }
    }
    recompute_summary(session);
    Ok(json!({
        "restored": report.restored,
        "restored_count": report.restored.len(),
        "already_undone": report.already_undone,
        "failures": failures,
        "reopened_groups": reopened_ids,
        "groups": updated_groups,
        "summary": session.summary,
        "manifest": action.manifest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_is_stable_and_short() {
        let a = session_id_for(&["review", "/x", "/y"]);
        let b = session_id_for(&["review", "/x", "/y"]);
        let c = session_id_for(&["review", "/x", "/z"]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn token_shape() {
        let t = make_token();
        assert_eq!(t.len(), 32);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(t, make_token());
    }

    #[test]
    fn dedupe_dest_multi_root_includes_basename() {
        let session = ReviewSession {
            session_id: "s".into(),
            flow: "review".into(),
            roots: vec!["/a/one".into(), "/a/two".into()],
            organized_root: None,
            backlog_root: None,
            dedupe_root: "/out".into(),
            created_at: 0,
            summary: SessionSummary::default(),
            groups: vec![],
            actions: vec![],
        };
        assert_eq!(
            dedupe_dest(&session, Path::new("/a/one/sub/x.jpg")).unwrap(),
            PathBuf::from("/out/one/sub/x.jpg")
        );
        assert_eq!(
            dedupe_dest(&session, Path::new("/a/two/x.jpg")).unwrap(),
            PathBuf::from("/out/two/x.jpg")
        );
    }
}
