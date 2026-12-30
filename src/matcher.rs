//! Flow B: `match --organized <dir> --backlog <dir> [--apply]`.
//! Exact matches by sha256; perceptual candidates via exact multi-index hashing.
//! Only exact matches are ever moved (and only with `--apply`).

use crate::cache::Cache;
use crate::grouper::recommend_keep;
use crate::hash::{self, Perceptual};
use crate::mih::MihIndex;
use crate::model::{ImageRecord, ScanSummary};
use crate::mover::{MoveRecord, RunManifest, dry_run_destination};
use crate::scanner::{self, ScanOptions};
use crate::util;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct MatchOptions {
    pub organized: PathBuf,
    pub backlog: PathBuf,
    pub apply: bool,
    pub out: Option<PathBuf>,
    pub workers: usize,
    pub cache_dir: PathBuf,
}

#[derive(Debug, Clone, Copy)]
pub struct Confidence {
    pub hamming: u32,
    pub mad: f64,
}

#[derive(Debug, Clone)]
pub struct ExactMatch {
    pub organized: ImageRecord,
    pub backlog: ImageRecord,
    pub keep_path: PathBuf,
    pub keep_reason: String,
}

#[derive(Debug, Clone)]
pub struct NearMatch {
    pub organized: ImageRecord,
    pub backlog: ImageRecord,
    pub confidence: Confidence,
    pub keep_path: PathBuf,
    pub keep_reason: String,
}

/// Everything computed by scanning and matching, before any file is moved.
#[derive(Debug, Clone)]
pub struct MatchPlan {
    pub organized_root: PathBuf,
    pub backlog_root: PathBuf,
    pub dedupe_root: PathBuf,
    pub exact: Vec<ExactMatch>,
    pub near: Vec<NearMatch>,
    pub organized_summary: ScanSummary,
    pub backlog_summary: ScanSummary,
}

#[derive(Debug, Clone)]
pub struct MatchReport {
    pub organized_root: PathBuf,
    pub backlog_root: PathBuf,
    pub dedupe_root: PathBuf,
    pub apply_requested: bool,
    pub exact: Vec<ExactMatch>,
    pub near: Vec<NearMatch>,
    pub organized_summary: ScanSummary,
    pub backlog_summary: ScanSummary,
    pub applied: Vec<MoveRecord>,
    pub manifest: Option<PathBuf>,
}

impl MatchPlan {
    pub fn into_report(
        self,
        apply_requested: bool,
        applied: Vec<MoveRecord>,
        manifest: Option<PathBuf>,
    ) -> MatchReport {
        MatchReport {
            organized_root: self.organized_root,
            backlog_root: self.backlog_root,
            dedupe_root: self.dedupe_root,
            apply_requested,
            exact: self.exact,
            near: self.near,
            organized_summary: self.organized_summary,
            backlog_summary: self.backlog_summary,
            applied,
            manifest,
        }
    }
}

/// Refuse when organized and backlog canonical paths overlap.
pub fn check_overlap(organized: &Path, backlog: &Path) -> Result<()> {
    if organized == backlog {
        bail!(
            "organized and backlog trees overlap: both are {}",
            organized.display()
        );
    }
    if organized.starts_with(backlog) || backlog.starts_with(organized) {
        bail!(
            "organized and backlog trees overlap: {} and {}",
            organized.display(),
            backlog.display()
        );
    }
    Ok(())
}

fn group_by_sha(records: &[ImageRecord]) -> HashMap<String, Vec<ImageRecord>> {
    let mut map: HashMap<String, Vec<ImageRecord>> = HashMap::new();
    for r in records {
        map.entry(r.sha256.clone()).or_default().push(r.clone());
    }
    map
}

/// Scan both trees (incrementally) and compute exact + near matches. Never moves anything.
pub fn plan_match(opts: &MatchOptions) -> Result<MatchPlan> {
    let organized = opts
        .organized
        .canonicalize()
        .with_context(|| format!("cannot access organized dir {}", opts.organized.display()))?;
    let backlog = opts
        .backlog
        .canonicalize()
        .with_context(|| format!("cannot access backlog dir {}", opts.backlog.display()))?;
    if !organized.is_dir() {
        bail!("not a directory: {}", organized.display());
    }
    if !backlog.is_dir() {
        bail!("not a directory: {}", backlog.display());
    }
    check_overlap(&organized, &backlog)?;

    let dedupe_root = match &opts.out {
        Some(o) => util::absolutize_best(o),
        None => backlog.join("_photodedupe").join("dedupe"),
    };

    // Ensure both trees are indexed (incremental; rescan of unchanged tree does zero decodes).
    let organized_scan = scanner::run_scan(&ScanOptions {
        dirs: vec![organized.clone()],
        workers: opts.workers,
        cache_dir: opts.cache_dir.clone(),
        dedupe_root: Some(dedupe_root.clone()),
        warn_dedupe_dev: false,
    })?;
    let backlog_scan = scanner::run_scan(&ScanOptions {
        dirs: vec![backlog.clone()],
        workers: opts.workers,
        cache_dir: opts.cache_dir.clone(),
        dedupe_root: Some(dedupe_root.clone()),
        warn_dedupe_dev: true,
    })?;

    let cache = Cache::open(&opts.cache_dir)?;
    let org_records = cache.load_ok_under(std::slice::from_ref(&organized))?;
    let backlog_records = cache.load_ok_under(std::slice::from_ref(&backlog))?;

    let org_by_sha = group_by_sha(&org_records);
    let backlog_by_sha = group_by_sha(&backlog_records);

    // ---- Exact matches (sha256) ----
    let mut exact: Vec<ExactMatch> = Vec::new();
    let mut exact_backlog_shas: HashSet<String> = HashSet::new();
    let mut backlog_sorted = backlog_records.clone();
    backlog_sorted.sort_by(|a, b| a.path.cmp(&b.path));
    for b in &backlog_sorted {
        if let Some(org_members) = org_by_sha.get(&b.sha256) {
            exact_backlog_shas.insert(b.sha256.clone());
            let mut union = org_members.clone();
            union.push(b.clone());
            let (winner, reason) = recommend_keep(&union, Some(&organized));
            let org_pick = org_members
                .iter()
                .find(|o| o.path == winner.path)
                .cloned()
                .unwrap_or_else(|| org_members[0].clone());
            exact.push(ExactMatch {
                organized: org_pick,
                backlog: b.clone(),
                keep_path: winner.path,
                keep_reason: reason,
            });
        }
    }
    exact.sort_by(|a, b| {
        a.organized
            .path
            .cmp(&b.organized.path)
            .then_with(|| a.backlog.path.cmp(&b.backlog.path))
    });

    // ---- Near matches (perceptual, unique images only, MIH candidate lookup) ----
    let mut org_reps: Vec<ImageRecord> = Vec::new();
    let mut org_shas: Vec<String> = org_by_sha.keys().cloned().collect();
    org_shas.sort();
    for sha in &org_shas {
        let members = &org_by_sha[sha];
        let (winner, _) = recommend_keep(members, Some(&organized));
        org_reps.push(winner);
    }
    org_reps.sort_by(|a, b| a.path.cmp(&b.path));

    let mut backlog_reps: Vec<ImageRecord> = Vec::new();
    let mut backlog_shas: Vec<String> = backlog_by_sha.keys().cloned().collect();
    backlog_shas.sort();
    for sha in &backlog_shas {
        if exact_backlog_shas.contains(sha) {
            continue;
        }
        let members = &backlog_by_sha[sha];
        let (winner, _) = recommend_keep(members, Some(&organized));
        backlog_reps.push(winner);
    }
    backlog_reps.sort_by(|a, b| a.path.cmp(&b.path));

    let mut near: Vec<NearMatch> = Vec::new();
    if !org_reps.is_empty() && !backlog_reps.is_empty() {
        let org_hashes: Vec<u64> = org_reps.iter().map(|r| r.phash).collect();
        let org_percs: Vec<Perceptual> = org_reps.iter().map(Perceptual::from).collect();
        let index = MihIndex::build(&org_hashes);
        for b in &backlog_reps {
            let b_perc = Perceptual::from(b);
            for idx in index.candidates(b.phash) {
                let o = &org_reps[idx];
                if o.sha256 == b.sha256 {
                    continue;
                }
                let Some(info) = hash::gate(&org_percs[idx], &b_perc) else {
                    continue;
                };
                let (winner, reason) =
                    recommend_keep(&[o.clone(), b.clone()], Some(&organized));
                near.push(NearMatch {
                    organized: o.clone(),
                    backlog: b.clone(),
                    confidence: Confidence {
                        hamming: info.hamming,
                        mad: info.mad,
                    },
                    keep_path: winner.path,
                    keep_reason: reason,
                });
            }
        }
    }
    near.sort_by(|a, b| {
        a.organized
            .path
            .cmp(&b.organized.path)
            .then_with(|| a.backlog.path.cmp(&b.backlog.path))
    });

    Ok(MatchPlan {
        organized_root: organized,
        backlog_root: backlog,
        dedupe_root,
        exact,
        near,
        organized_summary: organized_scan.summary,
        backlog_summary: backlog_scan.summary,
    })
}

/// Move exact-match backlog files into the dedupe root (never near matches). Returns the
/// applied move records and the manifest path (None when there was nothing to move).
pub fn apply_exact_moves(
    plan: &MatchPlan,
    cache_dir: &Path,
) -> Result<(Vec<MoveRecord>, Option<PathBuf>)> {
    if plan.exact.is_empty() {
        return Ok((Vec::new(), None));
    }
    let mut manifest = RunManifest::create(&plan.dedupe_root)?;
    let mut cache_writer = Cache::open(cache_dir)?;
    let mut applied = Vec::new();
    for m in &plan.exact {
        let rel = m.backlog.path.strip_prefix(&plan.backlog_root).with_context(|| {
            format!(
                "backlog file {} is not under backlog root {}",
                m.backlog.path.display(),
                plan.backlog_root.display()
            )
        })?;
        let dst_base = plan.dedupe_root.join(rel);
        let reason = format!("exact sha256 match; {}", m.keep_reason);
        let rec = manifest.record_move(
            &m.backlog.path,
            &dst_base,
            &m.backlog.sha256,
            m.backlog.size,
            &util::path_to_string(&m.organized.path),
            &reason,
        )?;
        let _ = cache_writer.delete_path(&util::path_to_string(&m.backlog.path));
        applied.push(rec);
    }
    let bytes_moved: u64 = applied.iter().map(|r| r.size).sum();
    let summary = format!(
        "run_id: {}\nstarted: {}\norganized: {}\nbacklog: {}\ndedupe_root: {}\nexact_moved: {}\nbytes_moved: {}\nnear_review: {}\nmanifest: {}\n",
        manifest.run_id,
        util::format_iso(util::now_unix()),
        plan.organized_root.display(),
        plan.backlog_root.display(),
        plan.dedupe_root.display(),
        applied.len(),
        bytes_moved,
        plan.near.len(),
        manifest.moves_path.display()
    );
    manifest.write_summary(&summary)?;
    let manifest_path = manifest.moves_path.clone();
    Ok((applied, Some(manifest_path)))
}

/// Plan + (when `apply`) move exact matches. Used by tests and library callers; the CLI prints
/// the pre-flight plan before calling [`apply_exact_moves`].
pub fn run_match(opts: &MatchOptions) -> Result<MatchReport> {
    let plan = plan_match(opts)?;
    let (applied, manifest) = if opts.apply {
        apply_exact_moves(&plan, &opts.cache_dir)?
    } else {
        (Vec::new(), None)
    };
    Ok(plan.into_report(opts.apply, applied, manifest))
}

/// Dry-run destinations for the exact moves `--apply` would perform (in `plan.exact` order),
/// using the same collision-suffix policy as the real mover without touching the filesystem.
pub fn planned_exact_destinations(plan: &MatchPlan) -> Vec<PathBuf> {
    let mut claimed: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut out = Vec::with_capacity(plan.exact.len());
    for m in &plan.exact {
        let base = match m.backlog.path.strip_prefix(&plan.backlog_root) {
            Ok(rel) => plan.dedupe_root.join(rel),
            Err(_) => plan.dedupe_root.join(
                m.backlog
                    .path
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("unknown")),
            ),
        };
        let dst = dry_run_destination(&base, &mut claimed).unwrap_or(base);
        out.push(dst);
    }
    out
}

fn format_match_body(plan: &MatchPlan) -> String {
    let mut out = String::new();
    let exact_bytes: u64 = plan.exact.iter().map(|m| m.backlog.size).sum();
    let near_bytes: u64 = plan.near.iter().map(|m| m.backlog.size).sum();
    let exact_dests: HashMap<PathBuf, PathBuf> = planned_exact_destinations(plan)
        .into_iter()
        .zip(plan.exact.iter().map(|m| m.backlog.path.clone()))
        .map(|(dst, src)| (src, dst))
        .collect();

    out.push_str("Flow B match\n");
    out.push_str(&format!(
        "  organized:   {}\n",
        plan.organized_root.display()
    ));
    out.push_str(&format!(
        "  backlog:     {}\n",
        plan.backlog_root.display()
    ));
    out.push_str(&format!(
        "  dedupe root: {}\n",
        plan.dedupe_root.display()
    ));
    out.push_str(&format!(
        "  exact matches: {} backlog file(s), {} bytes reclaimable\n",
        plan.exact.len(),
        exact_bytes
    ));
    out.push_str(&format!(
        "  near matches:  {} pair(s), {} bytes potential (review needed (P1 UI))\n",
        plan.near.len(),
        near_bytes
    ));

    out.push_str("\nExact matches (sha256 identical) — safe to move with --apply:\n");
    if plan.exact.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let mut grouped: BTreeMap<&Path, Vec<&ExactMatch>> = BTreeMap::new();
        for m in &plan.exact {
            grouped.entry(&m.organized.path).or_default().push(m);
        }
        for (org_path, matches) in grouped {
            let first = matches[0];
            out.push_str(&format!("  organised: {}\n", org_path.display()));
            out.push_str(&format!(
                "    keep: {} — {}\n",
                first.keep_path.display(),
                first.keep_reason
            ));
            for m in matches {
                out.push_str(&format!(
                    "    backlog: {} [exact] confidence: hamming=0 mad=0.00 reclaimable={} bytes\n",
                    m.backlog.path.display(),
                    m.backlog.size
                ));
                if let Some(dst) = exact_dests.get(&m.backlog.path) {
                    out.push_str(&format!("      destination: {}\n", dst.display()));
                }
            }
        }
    }

    out.push_str("\nNear matches (perceptual) — review needed (P1 UI), never moved:\n");
    if plan.near.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let mut grouped: BTreeMap<&Path, Vec<&NearMatch>> = BTreeMap::new();
        for m in &plan.near {
            grouped.entry(&m.organized.path).or_default().push(m);
        }
        for (org_path, matches) in grouped {
            let first = matches[0];
            out.push_str(&format!("  organised: {}\n", org_path.display()));
            out.push_str(&format!(
                "    keep: {} — {}\n",
                first.keep_path.display(),
                first.keep_reason
            ));
            for m in matches {
                out.push_str(&format!(
                    "    backlog: {} [near] confidence: hamming={} mad={:.2} reclaimable={} bytes\n",
                    m.backlog.path.display(),
                    m.confidence.hamming,
                    m.confidence.mad,
                    m.backlog.size
                ));
            }
        }
    }
    out
}

/// Pre-flight report printed before any `--apply` move happens.
pub fn format_match_preflight(plan: &MatchPlan) -> String {
    let mut out = format_match_body(plan);
    out.push_str("\nPre-flight: no files moved yet. --apply moves exact matches only;\n");
    out.push_str("near matches are listed for review (P1 UI) and are never moved.\n");
    out
}

/// Format the applied moves (or a no-op message).
pub fn format_apply_outcome(applied: &[MoveRecord], manifest: Option<&Path>) -> String {
    match manifest {
        Some(manifest) => {
            let bytes: u64 = applied.iter().map(|r| r.size).sum();
            format!(
                "Applied: moved {} exact duplicate(s), {} bytes (near matches left in place).\n  manifest: {}\n  undo: photodedupe undo {}\n",
                applied.len(),
                bytes,
                manifest.display(),
                util::shell_quote(&manifest.to_string_lossy())
            )
        }
        None => "Applied: nothing to move (no exact matches).\n".to_string(),
    }
}

/// Format the Flow B dry-run / apply report (includes applied outcome).
pub fn format_match_report(report: &MatchReport) -> String {
    let plan = MatchPlan {
        organized_root: report.organized_root.clone(),
        backlog_root: report.backlog_root.clone(),
        dedupe_root: report.dedupe_root.clone(),
        exact: report.exact.clone(),
        near: report.near.clone(),
        organized_summary: report.organized_summary.clone(),
        backlog_summary: report.backlog_summary.clone(),
    };
    let mut out = format_match_body(&plan);
    out.push('\n');
    if report.apply_requested {
        out.push_str(&format_apply_outcome(&report.applied, report.manifest.as_deref()));
    } else {
        out.push_str("Dry run: no files moved. Re-run with --apply to move exact matches;\n");
        out.push_str("near matches are listed for review (P1 UI) and are never moved.\n");
    }
    out
}
