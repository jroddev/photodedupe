//! Incremental directory scanner: walkdir, single-read sha256, decode from memory,
//! perceptual fingerprints, batched SQLite commits, junk exclusions.

use crate::cache::{Cache, is_cache_hit};
use crate::grouper::group_records;
use crate::hash;
use crate::model::{
    DbRow, IMAGE_EXTENSIONS, ImageRecord, RAW_EXTENSIONS, ScanSummary, Status, VIDEO_EXTENSIONS,
};
use crate::util;
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub dirs: Vec<PathBuf>,
    pub workers: usize,
    pub cache_dir: PathBuf,
    /// Explicit dedupe root to exclude (default per-root `<root>/_photodedupe/dedupe` is also
    /// excluded via the `_photodedupe` rule).
    pub dedupe_root: Option<PathBuf>,
    /// Emit st_dev warnings when the dedupe root is on a different filesystem than a source.
    pub warn_dedupe_dev: bool,
}

#[derive(Debug, Clone)]
pub struct ScanOutcome {
    pub roots: Vec<PathBuf>,
    pub dedupe_roots: Vec<PathBuf>,
    pub summary: ScanSummary,
    pub records: Vec<ImageRecord>,
}

struct ProcessResult {
    row: DbRow,
    cache_hit: bool,
    decoded: bool,
    sha_reused: bool,
    warning: Option<String>,
}

impl ProcessResult {
    fn skipped(
        path: &Path,
        path_str: String,
        size: i64,
        mtime_sec: i64,
        reason: &str,
        warning: Option<String>,
    ) -> Self {
        ProcessResult {
            row: DbRow {
                path: path_str,
                size,
                mtime_sec,
                sha256: None,
                phash: None,
                rgb16: None,
                width: None,
                height: None,
                exif_dt: None,
                status: Status::Skipped,
                skip_reason: Some(reason.to_string()),
                indexed_at: util::now_unix(),
            },
            cache_hit: false,
            decoded: false,
            sha_reused: false,
            warning: warning.map(|w| format!("skipped {}: {} ({w})", path.display(), reason)),
        }
    }
}

/// Names skipped anywhere in a walk (files and directories).
pub fn is_ignored_name(name: &OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    if s.starts_with('.') {
        return true;
    }
    matches!(s, "@eaDir" | "#recycle" | "@Recycle" | "lost+found" | "_photodedupe")
}

fn extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

fn process_file(conn: &Cache, path: &Path) -> Result<ProcessResult> {
    let path_str = util::path_to_string(path);
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            return Ok(ProcessResult::skipped(
                path,
                path_str,
                0,
                0,
                "read_error",
                Some(e.to_string()),
            ));
        }
    };
    let file_size = meta.len();
    let mtime_sec = util::mtime_sec(&meta);

    // 1. Path cache hit: same path, same size, |mtime_sec diff| <= 2 -> no read, no decode.
    if let Some(row) = conn.lookup_path(&path_str)?
        && is_cache_hit(&row, file_size as i64, mtime_sec)
    {
        return Ok(ProcessResult {
            row,
            cache_hit: true,
            decoded: false,
            sha_reused: false,
            warning: None,
        });
    }

    let ext = extension_lower(path);

    // 2. Cheap exclusions that never read the file.
    if file_size == 0 {
        return Ok(ProcessResult::skipped(
            path,
            path_str,
            0,
            mtime_sec,
            "empty",
            None,
        ));
    }
    if RAW_EXTENSIONS.contains(&ext.as_str()) {
        return Ok(ProcessResult::skipped(
            path,
            path_str,
            file_size as i64,
            mtime_sec,
            "raw",
            None,
        ));
    }
    if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        return Ok(ProcessResult::skipped(
            path,
            path_str,
            file_size as i64,
            mtime_sec,
            "video",
            None,
        ));
    }
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Ok(ProcessResult::skipped(
            path,
            path_str,
            file_size as i64,
            mtime_sec,
            "unsupported",
            None,
        ));
    }

    // 3. Read once into memory.
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            return Ok(ProcessResult::skipped(
                path,
                path_str,
                file_size as i64,
                mtime_sec,
                "read_error",
                Some(e.to_string()),
            ));
        }
    };
    let sha256 = util::sha256_hex(&bytes);

    // 4. If this sha256 is already indexed, reuse perceptual data and skip the decode.
    let (phash, rgb16, width, height, exif_dt, decoded, sha_reused) =
        if let Some(p) = conn.lookup_sha(&sha256)? {
            (p.phash, p.rgb16, p.width, p.height, p.exif_dt, false, true)
        } else {
            let exif = hash::read_exif(&bytes);
            let img = match image::load_from_memory(&bytes) {
                Ok(i) => i,
                Err(e) => {
                    return Ok(ProcessResult::skipped(
                        path,
                        path_str,
                        bytes.len() as i64,
                        mtime_sec,
                        "corrupt",
                        Some(e.to_string()),
                    ));
                }
            };
            let oriented = hash::apply_orientation(img, exif.orientation);
            let ph = hash::phash(&oriented);
            let thumb = hash::rgb16(&oriented);
            let w = oriented.width();
            let h = oriented.height();
            (
                ph,
                thumb,
                w,
                h,
                exif.datetime_original,
                true,
                false,
            )
        };

    let row = DbRow {
        path: path_str,
        size: bytes.len() as i64,
        mtime_sec,
        sha256: Some(sha256),
        phash: Some(phash),
        rgb16: Some(rgb16),
        width: Some(width),
        height: Some(height),
        exif_dt,
        status: Status::Ok,
        skip_reason: None,
        indexed_at: util::now_unix(),
    };
    Ok(ProcessResult {
        row,
        cache_hit: false,
        decoded,
        sha_reused,
        warning: None,
    })
}

fn abs_dedupe_roots(roots: &[PathBuf], explicit: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(d) = explicit {
        out.push(util::absolutize_best(d));
    }
    for r in roots {
        out.push(r.join("_photodedupe").join("dedupe"));
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(unix)]
fn dedupe_dev_warnings(roots: &[PathBuf], dedupe_roots: &[PathBuf]) -> Vec<String> {
    let mut warnings = Vec::new();
    for root in roots {
        let Some(root_dev) = util::dev_of_nearest_existing(root) else {
            continue;
        };
        for dr in dedupe_roots {
            let Some(dr_dev) = util::dev_of_nearest_existing(dr) else {
                continue;
            };
            if dr_dev != root_dev {
                warnings.push(format!(
                    "dedupe root {} (st_dev {}) is on a different filesystem than source {} (st_dev {})",
                    dr.display(),
                    dr_dev,
                    root.display(),
                    root_dev
                ));
            }
        }
    }
    warnings.sort();
    warnings.dedup();
    warnings
}

#[cfg(not(unix))]
fn dedupe_dev_warnings(_roots: &[PathBuf], _dedupe_roots: &[PathBuf]) -> Vec<String> {
    Vec::new()
}

pub fn run_scan(opts: &ScanOptions) -> Result<ScanOutcome> {
    let workers = opts.workers.max(1);
    let mut roots = Vec::new();
    for d in &opts.dirs {
        let root = d
            .canonicalize()
            .with_context(|| format!("cannot access directory {}", d.display()))?;
        if !root.is_dir() {
            bail!("not a directory: {}", d.display());
        }
        roots.push(root);
    }
    roots.sort();
    roots.dedup();

    let dedupe_roots = abs_dedupe_roots(&roots, opts.dedupe_root.as_deref());

    // Collect candidate files deterministically.
    let mut path_set: BTreeSet<PathBuf> = BTreeSet::new();
    let mut walk_errors: Vec<(PathBuf, String)> = Vec::new();
    for root in &roots {
        let walker = WalkDir::new(root).follow_links(false).into_iter();
        let filtered = walker.filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if is_ignored_name(e.file_name()) {
                return false;
            }
            if e.file_type().is_dir() {
                let p = e.path();
                for dr in &dedupe_roots {
                    if p == dr || p.starts_with(dr) {
                        return false;
                    }
                }
            }
            true
        });
        for entry in filtered {
            match entry {
                Ok(e) => {
                    if e.depth() == 0 {
                        continue;
                    }
                    let ft = e.file_type();
                    if ft.is_symlink() || !ft.is_file() {
                        continue;
                    }
                    let p = e.path();
                    if dedupe_roots.iter().any(|dr| p.starts_with(dr)) {
                        continue;
                    }
                    path_set.insert(p.to_path_buf());
                }
                Err(err) => {
                    let p = err
                        .path()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| PathBuf::from("<unknown>"));
                    walk_errors.push((p, err.to_string()));
                }
            }
        }
    }
    let paths: Vec<PathBuf> = path_set.iter().cloned().collect();
    let files_seen = paths.len();

    // Process in parallel chunks; one writer connection commits each chunk as a transaction.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("cannot build worker pool")?;
    let mut writer = Cache::open(&opts.cache_dir)?;
    let cache_dir = opts.cache_dir.clone();
    let chunk_size = (workers * 64).max(64);

    let mut decoded_total = 0usize;
    let mut cache_hits = 0usize;
    let mut sha_reused = 0usize;
    let mut warnings: Vec<String> = Vec::new();

    for chunk in paths.chunks(chunk_size) {
        let results: Vec<Result<ProcessResult>> = pool.install(|| {
            chunk
                .par_iter()
                .map_init(
                    || Cache::open(&cache_dir),
                    |conn_res, path| match conn_res {
                        Ok(conn) => process_file(conn, path),
                        Err(e) => Err(anyhow::anyhow!("worker cannot open cache: {e:#}")),
                    },
                )
                .collect()
        });
        let mut rows = Vec::with_capacity(chunk.len());
        for r in results {
            let pr = r?;
            if pr.cache_hit {
                cache_hits += 1;
            }
            if pr.decoded {
                decoded_total += 1;
            }
            if pr.sha_reused {
                sha_reused += 1;
            }
            if let Some(w) = pr.warning {
                warnings.push(w);
            }
            if !pr.cache_hit {
                rows.push(pr.row);
            }
        }
        writer.upsert_batch(&rows)?;
    }

    for (p, e) in &walk_errors {
        warnings.push(format!("walk error at {}: {}", p.display(), e));
    }

    // Prune rows for files that disappeared under the scanned roots.
    let seen: HashSet<String> = paths.iter().map(|p| util::path_to_string(p)).collect();
    writer.prune_under(&roots, &seen)?;

    // Build summary from the cache (includes cache hits and previously indexed files).
    let records = writer.load_ok_under(&roots)?;
    let skipped_rows = writer.load_skipped_under(&roots)?;
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    for (_, reason) in &skipped_rows {
        *skipped.entry(reason.clone()).or_insert(0) += 1;
    }
    if !walk_errors.is_empty() {
        *skipped.entry("walk_error".to_string()).or_insert(0) += walk_errors.len();
    }

    let unique_images = records
        .iter()
        .map(|r| r.sha256.as_str())
        .collect::<HashSet<_>>()
        .len();
    let grouping = group_records(&records, None);
    let reclaimable_exact = grouping.exact_groups.iter().map(|g| g.reclaimable).sum();
    let reclaimable_near = grouping.near_groups.iter().map(|g| g.reclaimable).sum();

    let mut summary = ScanSummary {
        roots: roots.clone(),
        files_seen,
        indexed_images: records.len(),
        unique_images,
        exact_groups: grouping.exact_groups.len(),
        near_groups: grouping.near_groups.len(),
        reclaimable_exact,
        reclaimable_near,
        skipped,
        decoded: decoded_total,
        cache_hits,
        sha_reused,
        warnings: Vec::new(),
    };
    if opts.warn_dedupe_dev {
        summary.warnings = dedupe_dev_warnings(&roots, &dedupe_roots);
    }
    for w in &warnings {
        eprintln!("warning: {w}");
    }

    Ok(ScanOutcome {
        roots,
        dedupe_roots,
        summary,
        records,
    })
}

/// Format the pre-flight summary block.
pub fn format_scan_summary(summary: &ScanSummary) -> String {
    let mut out = String::new();
    let roots: Vec<String> = summary
        .roots
        .iter()
        .map(|r| r.display().to_string())
        .collect();
    out.push_str(&format!("Scanned: {}\n", roots.join(", ")));
    out.push_str(&format!("  files seen:        {}\n", summary.files_seen));
    out.push_str(&format!("  indexed images:    {}\n", summary.indexed_images));
    out.push_str(&format!("  unique images:     {}\n", summary.unique_images));
    out.push_str(&format!("  exact groups:      {}\n", summary.exact_groups));
    out.push_str(&format!("  near groups:       {}\n", summary.near_groups));
    out.push_str(&format!(
        "  reclaimable bytes: {} (exact {}, near {})\n",
        summary.reclaimable_total(),
        summary.reclaimable_exact,
        summary.reclaimable_near
    ));
    out.push_str(&format!(
        "  decodes:           {} (cache hits {}, sha reuse {})\n",
        summary.decoded, summary.cache_hits, summary.sha_reused
    ));
    if summary.skipped.is_empty() {
        out.push_str("  skipped:           0\n");
    } else {
        let parts: Vec<String> = summary
            .skipped
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        let total: usize = summary.skipped.values().sum();
        out.push_str(&format!("  skipped:           {total} ({})\n", parts.join(", ")));
    }
    for w in &summary.warnings {
        out.push_str(&format!("  WARNING: {w}\n"));
    }
    out
}
