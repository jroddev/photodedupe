//! Safe move primitives (never delete, dry-run default elsewhere), collision handling,
//! run manifest (moves.jsonl + summary.txt) and undo.

use crate::util;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// One manifest line: either a move (`event: "move"`) or an undo event (`event: "undo"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveRecord {
    pub run_id: String,
    pub ts: String,
    pub src: String,
    pub dst: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub matched_against: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
}

impl MoveRecord {
    pub fn is_undo(&self) -> bool {
        self.event.as_deref() == Some("undo")
    }
}

fn dir_entry_names(parent: &Path) -> Result<HashSet<String>> {
    match fs::read_dir(parent) {
        Ok(rd) => Ok(rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_lowercase())
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
        Err(e) => {
            Err(e).with_context(|| format!("cannot read destination dir {}", parent.display()))
        }
    }
}

fn pick_collision_free(dst: &Path, existing: &HashSet<String>) -> Result<PathBuf> {
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!("destination has no parent directory: {}", dst.display()))?;
    let file_name = dst
        .file_name()
        .ok_or_else(|| anyhow!("invalid destination path: {}", dst.display()))?
        .to_string_lossy()
        .into_owned();
    if !existing.contains(&file_name.to_lowercase()) {
        return Ok(dst.to_path_buf());
    }
    let stem = dst
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name.clone());
    let ext = dst.extension().map(|s| s.to_string_lossy().into_owned());
    for i in 1u64.. {
        let candidate = match &ext {
            Some(e) => format!("{stem}__dup{i}.{e}"),
            None => format!("{stem}__dup{i}"),
        };
        if !existing.contains(&candidate.to_lowercase()) {
            return Ok(parent.join(candidate));
        }
    }
    unreachable!("integer suffix space exhausted")
}

/// Resolve a destination collision by inserting `__dupN` before the extension, checking
/// existing directory entries case-insensitively.
pub fn resolve_collision(dst: &Path) -> Result<PathBuf> {
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!("destination has no parent directory: {}", dst.display()))?;
    let existing = dir_entry_names(parent)?;
    pick_collision_free(dst, &existing)
}

fn dry_run_pick(
    dst_base: &Path,
    claimed: &mut HashMap<PathBuf, HashSet<String>>,
    claim: bool,
) -> Result<PathBuf> {
    let parent = dst_base
        .parent()
        .ok_or_else(|| anyhow!("destination has no parent directory: {}", dst_base.display()))?;
    if !claimed.contains_key(parent) {
        let names = dir_entry_names(parent)?;
        claimed.insert(parent.to_path_buf(), names);
    }
    let existing = claimed.get_mut(parent).expect("inserted above");
    let chosen = pick_collision_free(dst_base, existing)?;
    if claim && let Some(name) = chosen.file_name() {
        existing.insert(name.to_string_lossy().to_lowercase());
    }
    Ok(chosen)
}

/// Dry-run destination: apply the same collision policy as [`resolve_collision`] without
/// touching the filesystem. `claimed` records names already chosen by earlier would-be moves
/// so consecutive hypothetical moves do not land on the same name.
pub fn dry_run_destination(
    dst_base: &Path,
    claimed: &mut HashMap<PathBuf, HashSet<String>>,
) -> Result<PathBuf> {
    dry_run_pick(dst_base, claimed, true)
}

/// Like [`dry_run_destination`] but does not reserve the chosen name (for records that are
/// not expected to move, such as the suggested keep).
pub fn dry_run_preview_destination(
    dst_base: &Path,
    claimed: &mut HashMap<PathBuf, HashSet<String>>,
) -> Result<PathBuf> {
    dry_run_pick(dst_base, claimed, false)
}

/// Check a source file matches expected sha256/size, then move it to `dst` exactly (no collision
/// resolution; caller guarantees dst does not exist). Same-FS: rename. Cross-FS: copy to
/// `<dst>/.tmp.<uuid>`, fsync, verify sha256, copy perms/mtime, atomic rename, unlink source.
pub fn move_verified(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<()> {
    let parent = to
        .parent()
        .ok_or_else(|| anyhow!("destination has no parent directory: {}", to.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("cannot create destination dir {}", parent.display()))?;

    #[cfg(unix)]
    let same_fs = {
        let src_dev = meta.dev();
        let dst_dev = fs::metadata(parent)?.dev();
        src_dev == dst_dev
    };
    #[cfg(not(unix))]
    let same_fs = true;

    if same_fs {
        fs::rename(from, to).with_context(|| {
            format!("rename failed: {} -> {}", from.display(), to.display())
        })?;
        return Ok(());
    }
    copy_transfer(from, to, meta, expected_sha256, expected_size)
}

fn copy_transfer(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<()> {
    let parent = to
        .parent()
        .ok_or_else(|| anyhow!("destination has no parent directory: {}", to.display()))?;
    let tmp = parent.join(format!(".tmp.{}", util::gen_uuid()));
    let copy_result = (|| -> Result<()> {
        let mut input = File::open(from)
            .with_context(|| format!("cannot open source {}", from.display()))?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("cannot create temp file {}", tmp.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 128 * 1024];
        let mut total = 0u64;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            total += n as u64;
        }
        if let Ok(mtime) = meta.modified() {
            let _ = output.set_modified(mtime);
        }
        output.sync_all()?;
        drop(output);
        fs::set_permissions(&tmp, meta.permissions())?;
        let got = util::hex_encode(&hasher.finalize());
        if total != expected_size || got != expected_sha256 {
            bail!(
                "copy verification failed for {}: expected sha256 {} ({} bytes), got {} ({} bytes)",
                from.display(),
                expected_sha256,
                expected_size,
                got,
                total
            );
        }
        // Atomic rename into place on the destination filesystem.
        fs::rename(&tmp, to)
            .with_context(|| format!("cannot rename temp file to {}", to.display()))?;
        Ok(())
    })();
    if let Err(e) = copy_result {
        // Our own temp file only; user data is untouched.
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    // Unlink source only after the destination is safely in place.
    fs::remove_file(from).with_context(|| {
        format!(
            "copied to {} but failed to unlink source {}",
            to.display(),
            from.display()
        )
    })?;
    Ok(())
}

/// Move `src` to `dst_base` (resolving collisions), verifying the source content first.
pub fn safe_move(
    src: &Path,
    dst_base: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(src)
        .with_context(|| format!("source missing: {}", src.display()))?;
    if !meta.file_type().is_file() {
        bail!("source is not a regular file: {}", src.display());
    }
    let (actual_sha, actual_size) = util::sha256_file(src)?;
    if actual_size != expected_size || actual_sha != expected_sha256 {
        bail!(
            "source verification failed for {}: expected sha256 {} ({} bytes), got {} ({} bytes)",
            src.display(),
            expected_sha256,
            expected_size,
            actual_sha,
            actual_size
        );
    }
    let parent = dst_base
        .parent()
        .ok_or_else(|| anyhow!("destination has no parent directory: {}", dst_base.display()))?;
    fs::create_dir_all(parent)?;
    let dst = resolve_collision(dst_base)?;
    move_verified(src, &dst, &meta, expected_sha256, expected_size)?;
    Ok(dst)
}

/// Restore `from` to `to`, refusing to overwrite anything that already exists at `to`.
pub fn restore_verified(
    from: &Path,
    to: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        bail!("refusing to overwrite existing file at {}", to.display());
    }
    let meta = fs::symlink_metadata(from)
        .with_context(|| format!("moved file missing at {}", from.display()))?;
    if !meta.file_type().is_file() {
        bail!("moved path is not a regular file: {}", from.display());
    }
    let (actual_sha, actual_size) = util::sha256_file(from)?;
    if actual_size != expected_size || actual_sha != expected_sha256 {
        bail!(
            "destination verification failed for {}: expected sha256 {} ({} bytes), got {} ({} bytes)",
            from.display(),
            expected_sha256,
            expected_size,
            actual_sha,
            actual_size
        );
    }
    move_verified(from, to, &meta, expected_sha256, expected_size)
}

/// A run manifest directory: `<dedupe-root>/_photodedupe/runs/<run-id>/`.
pub struct RunManifest {
    pub run_id: String,
    pub run_dir: PathBuf,
    pub moves_path: PathBuf,
    pub summary_path: PathBuf,
    pub records: Vec<MoveRecord>,
    file: File,
}

impl RunManifest {
    pub fn create(dedupe_root: &Path) -> Result<Self> {
        let now = util::now_unix();
        let uuid = util::gen_uuid();
        let run_id = format!("{}-{}", now, &uuid[..8]);
        let run_dir = dedupe_root
            .join("_photodedupe")
            .join("runs")
            .join(&run_id);
        fs::create_dir_all(&run_dir)
            .with_context(|| format!("cannot create run dir {}", run_dir.display()))?;
        let moves_path = run_dir.join("moves.jsonl");
        let summary_path = run_dir.join("summary.txt");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&moves_path)
            .with_context(|| format!("cannot open manifest {}", moves_path.display()))?;
        Ok(Self {
            run_id,
            run_dir,
            moves_path,
            summary_path,
            records: Vec::new(),
            file,
        })
    }

    fn append_line(file: &mut File, rec: &MoveRecord) -> Result<()> {
        let line = serde_json::to_string(rec)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_data()?;
        Ok(())
    }

    /// Move one file and fsync its manifest line. Returns the actual destination path used.
    pub fn record_move(
        &mut self,
        src: &Path,
        dst_base: &Path,
        sha256: &str,
        size: u64,
        matched_against: &str,
        reason: &str,
    ) -> Result<MoveRecord> {
        let dst = safe_move(src, dst_base, sha256, size)?;
        let rec = MoveRecord {
            run_id: self.run_id.clone(),
            ts: util::format_iso(util::now_unix()),
            src: util::path_to_string(src),
            dst: util::path_to_string(&dst),
            sha256: sha256.to_string(),
            size,
            matched_against: matched_against.to_string(),
            reason: reason.to_string(),
            event: Some("move".to_string()),
        };
        Self::append_line(&mut self.file, &rec)?;
        self.records.push(rec.clone());
        Ok(rec)
    }

    pub fn write_summary(&self, text: &str) -> Result<()> {
        let mut f = File::create(&self.summary_path)
            .with_context(|| format!("cannot write {}", self.summary_path.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct UndoReport {
    pub restored: Vec<MoveRecord>,
    pub already_undone: usize,
    pub failures: Vec<(String, String)>,
}

/// Replay a manifest in reverse order. Refuses to overwrite an existing file at src and
/// verifies the moved destination's sha256/size before restoring. Appends undo events so a
/// second undo is a no-op.
pub fn undo(manifest: &Path) -> Result<UndoReport> {
    let manifest_path = if manifest.is_dir() {
        manifest.join("moves.jsonl")
    } else {
        manifest.to_path_buf()
    };
    if !manifest_path.exists() {
        bail!("manifest not found: {}", manifest_path.display());
    }
    let text = fs::read_to_string(&manifest_path)
        .with_context(|| format!("cannot read manifest {}", manifest_path.display()))?;
    let mut records: Vec<MoveRecord> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let rec: MoveRecord = serde_json::from_str(line).with_context(|| {
            format!(
                "invalid manifest line {} in {}",
                i + 1,
                manifest_path.display()
            )
        })?;
        records.push(rec);
    }

    let undone: HashSet<(String, String)> = records
        .iter()
        .filter(|r| r.is_undo())
        .map(|r| (r.src.clone(), r.dst.clone()))
        .collect();
    let total_moves = records.iter().filter(|r| !r.is_undo()).count();
    let moves: Vec<MoveRecord> = records
        .into_iter()
        .filter(|r| !r.is_undo() && !undone.contains(&(r.src.clone(), r.dst.clone())))
        .collect();
    let already_undone = total_moves - moves.len();

    let mut report = UndoReport {
        restored: Vec::new(),
        already_undone,
        failures: Vec::new(),
    };
    if moves.is_empty() {
        return Ok(report);
    }

    let mut file = OpenOptions::new()
        .append(true)
        .open(&manifest_path)
        .with_context(|| format!("cannot open manifest {}", manifest_path.display()))?;

    for m in moves.iter().rev() {
        let src = PathBuf::from(&m.src);
        let dst = PathBuf::from(&m.dst);
        if fs::symlink_metadata(&src).is_ok() {
            report.failures.push((
                m.src.clone(),
                format!("refusing to overwrite existing file at {}", m.src),
            ));
            continue;
        }
        match restore_verified(&dst, &src, &m.sha256, m.size) {
            Ok(()) => {
                let event = MoveRecord {
                    run_id: m.run_id.clone(),
                    ts: util::format_iso(util::now_unix()),
                    src: m.src.clone(),
                    dst: m.dst.clone(),
                    sha256: m.sha256.clone(),
                    size: m.size,
                    matched_against: String::new(),
                    reason: "undo".to_string(),
                    event: Some("undo".to_string()),
                };
                RunManifest::append_line(&mut file, &event)?;
                report.restored.push(event);
            }
            Err(e) => {
                report
                    .failures
                    .push((m.src.clone(), format!("{e:#}")));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn collision_naming_and_case_insensitive() {
        let dir = tempdir().unwrap();
        let d = dir.path();
        let dst = d.join("IMG_001.jpg");

        // first move: no collision
        let s1 = d.join("src1.jpg");
        write(&s1, b"one");
        let sha1 = util::sha256_hex(b"one");
        let got1 = safe_move(&s1, &dst, &sha1, 3).unwrap();
        assert_eq!(got1, dst);

        // second move: __dup1
        let s2 = d.join("src2.jpg");
        write(&s2, b"two");
        let got2 = safe_move(&s2, &dst, &util::sha256_hex(b"two"), 3).unwrap();
        assert_eq!(got2, d.join("IMG_001__dup1.jpg"));

        // case-insensitive check: precreate DSC_0001__DUP1.JPG, next should be __dup2
        write(&d.join("DSC_0001__DUP1.JPG"), b"x");
        let ds = d.join("DSC_0001.jpg");
        write(&ds, b"y");
        let got = safe_move(&ds, &ds, &util::sha256_hex(b"y"), 1).unwrap();
        assert_eq!(got, d.join("DSC_0001__dup2.jpg"));
    }

    #[test]
    fn dry_run_destination_matches_collision_policy_without_creating_files() {
        let dir = tempdir().unwrap();
        let d = dir.path().join("out");
        fs::create_dir_all(&d).unwrap();
        write(&d.join("IMG_001.jpg"), b"pre-existing");
        let base = d.join("IMG_001.jpg");
        let mut claimed = HashMap::new();
        let first = dry_run_destination(&base, &mut claimed).unwrap();
        assert_eq!(first, d.join("IMG_001__dup1.jpg"));
        let second = dry_run_destination(&base, &mut claimed).unwrap();
        assert_eq!(second, d.join("IMG_001__dup2.jpg"));
        // Dry run must not touch the filesystem.
        assert!(!first.exists());
        assert!(!second.exists());
        // A preview does not reserve the name.
        let preview = dry_run_preview_destination(&base, &mut claimed).unwrap();
        assert_eq!(preview, d.join("IMG_001__dup3.jpg"));
        let next = dry_run_destination(&base, &mut claimed).unwrap();
        assert_eq!(next, d.join("IMG_001__dup3.jpg"));
    }

    #[test]
    fn cross_fs_copy_path_verifies_and_unlinks() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("a.bin");
        let dst = dir.path().join("out/a.bin");
        let data = vec![7u8; 200_000];
        write(&src, &data);
        let sha = util::sha256_hex(&data);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        let meta = fs::symlink_metadata(&src).unwrap();
        copy_transfer(&src, &dst, &meta, &sha, data.len() as u64).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), data);
        // no temp files left behind
        assert!(
            fs::read_dir(dst.parent().unwrap())
                .unwrap()
                .all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".tmp."))
        );
        // wrong sha is rejected and source remains
        let src2 = dir.path().join("b.bin");
        write(&src2, &data);
        let meta2 = fs::symlink_metadata(&src2).unwrap();
        let dst2 = dir.path().join("out/b.bin");
        assert!(copy_transfer(&src2, &dst2, &meta2, "deadbeef", data.len() as u64).is_err());
        assert!(src2.exists());
        assert!(!dst2.exists());
    }

    #[test]
    fn manifest_undo_round_trip_and_idempotent() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let src1 = root.join("backlog/a.jpg");
        let src2 = root.join("backlog/sub/b.jpg");
        let b1 = b"first file bytes".to_vec();
        let b2 = b"second file bytes".to_vec();
        write(&src1, &b1);
        write(&src2, &b2);
        let sha1 = util::sha256_hex(&b1);
        let sha2 = util::sha256_hex(&b2);

        let dedupe = root.join("dedupe");
        let mut manifest = RunManifest::create(&dedupe).unwrap();
        let r1 = manifest
            .record_move(
                &src1,
                &dedupe.join("a.jpg"),
                &sha1,
                b1.len() as u64,
                "/org/a.jpg",
                "in organised tree",
            )
            .unwrap();
        let r2 = manifest
            .record_move(
                &src2,
                &dedupe.join("sub/b.jpg"),
                &sha2,
                b2.len() as u64,
                "/org/b.jpg",
                "in organised tree",
            )
            .unwrap();
        manifest.write_summary("summary\n").unwrap();
        assert!(manifest.moves_path.exists());
        assert!(manifest.summary_path.exists());
        assert!(!src1.exists() && !src2.exists());
        assert!(Path::new(&r1.dst).exists() && Path::new(&r2.dst).exists());

        // manifest line has required fields
        let line = fs::read_to_string(&manifest.moves_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
        for field in [
            "run_id",
            "ts",
            "src",
            "dst",
            "sha256",
            "size",
            "matched_against",
            "reason",
        ] {
            assert!(parsed.get(field).is_some(), "missing manifest field {field}");
        }

        let rep = undo(&manifest.moves_path).unwrap();
        assert_eq!(rep.restored.len(), 2);
        assert!(rep.failures.is_empty());
        assert_eq!(fs::read(&src1).unwrap(), b1);
        assert_eq!(fs::read(&src2).unwrap(), b2);
        assert!(!Path::new(&r1.dst).exists());
        assert!(!Path::new(&r2.dst).exists());

        // second undo is a no-op
        let manifest_after = fs::read(&manifest.moves_path).unwrap();
        let rep2 = undo(&manifest.moves_path).unwrap();
        assert_eq!(rep2.restored.len(), 0);
        assert_eq!(rep2.already_undone, 2);
        assert!(rep2.failures.is_empty());
        assert_eq!(fs::read(&manifest.moves_path).unwrap(), manifest_after);
    }

    #[test]
    fn undo_refuses_to_overwrite_existing_src() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let src = root.join("a.jpg");
        let b = b"payload".to_vec();
        write(&src, &b);
        let sha = util::sha256_hex(&b);
        let dedupe = root.join("dedupe");
        let mut manifest = RunManifest::create(&dedupe).unwrap();
        let rec = manifest
            .record_move(&src, &dedupe.join("a.jpg"), &sha, b.len() as u64, "/org/a.jpg", "exact")
            .unwrap();
        // someone recreates a file at src
        fs::write(&src, b"new content").unwrap();
        let rep = undo(&manifest.moves_path).unwrap();
        assert_eq!(rep.restored.len(), 0);
        assert_eq!(rep.failures.len(), 1);
        assert_eq!(fs::read(&src).unwrap(), b"new content");
        assert!(Path::new(&rec.dst).exists(), "moved file must remain");
    }

    #[test]
    fn undo_detects_tampered_destination() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let src = root.join("a.jpg");
        let b = b"payload".to_vec();
        write(&src, &b);
        let sha = util::sha256_hex(&b);
        let dedupe = root.join("dedupe");
        let mut manifest = RunManifest::create(&dedupe).unwrap();
        let rec = manifest
            .record_move(&src, &dedupe.join("a.jpg"), &sha, b.len() as u64, "/org/a.jpg", "exact")
            .unwrap();
        fs::write(&rec.dst, b"tampered").unwrap();
        let rep = undo(&manifest.moves_path).unwrap();
        assert!(rep.restored.is_empty());
        assert_eq!(rep.failures.len(), 1);
        assert!(Path::new(&rec.dst).exists());
    }
}
