//! SQLite cache: `~/.cache/photodedupe/photodedupe.db` (WAL, batched commits).

use crate::model::{DbRow, ImageRecord, PerceptualData, Status};
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS files (
    path TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    mtime_sec INTEGER NOT NULL,
    sha256 TEXT,
    phash INTEGER,
    rgb16 BLOB,
    width INTEGER,
    height INTEGER,
    exif_dt TEXT,
    status TEXT NOT NULL,
    skip_reason TEXT,
    indexed_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_files_sha256 ON files(sha256);
"#;

const SELECT_COLS: &str = "path, size, mtime_sec, sha256, phash, rgb16, width, height, exif_dt, status, skip_reason, indexed_at";

/// Default cache directory: `$HOME/.cache/photodedupe`.
pub fn default_cache_dir() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(".cache").join("photodedupe"),
        _ => std::env::temp_dir().join("photodedupe-cache"),
    }
}

/// Resolve the cache dir: explicit flag > `PHOTODEDUPE_CACHE_DIR` env > default.
pub fn resolve_cache_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(env_dir) = std::env::var_os("PHOTODEDUPE_CACHE_DIR")
        && !env_dir.is_empty()
    {
        return PathBuf::from(env_dir);
    }
    default_cache_dir()
}

/// Cache hit rule from PLAN.md: same path, same size, |mtime_sec difference| <= 2.
pub fn is_cache_hit(row: &DbRow, size: i64, mtime_sec: i64) -> bool {
    row.size == size && (row.mtime_sec - mtime_sec).abs() <= 2
}

pub struct Cache {
    conn: Connection,
}

impl Cache {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("cannot create cache dir {}", dir.display()))?;
        let db_path = dir.join("photodedupe.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("cannot open cache db {}", db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(10))?;
        // WAL: concurrent per-worker readers with a single main-thread writer.
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("cannot enable WAL mode")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)
            .context("cannot create cache schema")?;
        Ok(Self { conn })
    }

    pub fn lookup_path(&self, path: &str) -> Result<Option<DbRow>> {
        let sql = format!("SELECT {SELECT_COLS} FROM files WHERE path = ?1");
        self.conn
            .query_row(&sql, params![path], row_to_dbrow)
            .optional()
            .map_err(Into::into)
    }

    /// Find an indexed ok image with this sha256 and reuse its perceptual data.
    pub fn lookup_sha(&self, sha: &str) -> Result<Option<PerceptualData>> {
        self.conn
            .query_row(
                "SELECT phash, rgb16, width, height, exif_dt FROM files
                 WHERE sha256 = ?1 AND status = 'ok' AND phash IS NOT NULL AND rgb16 IS NOT NULL
                 LIMIT 1",
                params![sha],
                |r| {
                    let phash: i64 = r.get(0)?;
                    let rgb16: Vec<u8> = r.get(1)?;
                    let width: i64 = r.get(2)?;
                    let height: i64 = r.get(3)?;
                    let exif_dt: Option<String> = r.get(4)?;
                    Ok(PerceptualData {
                        phash: phash as u64,
                        rgb16,
                        width: width as u32,
                        height: height as u32,
                        exif_dt,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn upsert_batch(&mut self, rows: &[DbRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO files (path, size, mtime_sec, sha256, phash, rgb16, width, height,
                                    exif_dt, status, skip_reason, indexed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(path) DO UPDATE SET
                    size = excluded.size,
                    mtime_sec = excluded.mtime_sec,
                    sha256 = excluded.sha256,
                    phash = excluded.phash,
                    rgb16 = excluded.rgb16,
                    width = excluded.width,
                    height = excluded.height,
                    exif_dt = excluded.exif_dt,
                    status = excluded.status,
                    skip_reason = excluded.skip_reason,
                    indexed_at = excluded.indexed_at",
            )?;
            for row in rows {
                stmt.execute(params![
                    row.path,
                    row.size,
                    row.mtime_sec,
                    row.sha256,
                    row.phash.map(|v| v as i64),
                    row.rgb16,
                    row.width.map(|v| v as i64),
                    row.height.map(|v| v as i64),
                    row.exif_dt,
                    row.status.as_str(),
                    row.skip_reason,
                    row.indexed_at,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn path_in_roots(p: &str, roots: &[PathBuf]) -> bool {
        let path = Path::new(p);
        roots.iter().any(|r| path.starts_with(r))
    }

    /// All ok rows whose path lies under one of `roots`, sorted by path.
    pub fn load_ok_under(&self, roots: &[PathBuf]) -> Result<Vec<ImageRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, size, mtime_sec, sha256, phash, rgb16, width, height, exif_dt
             FROM files
             WHERE status = 'ok' AND sha256 IS NOT NULL AND phash IS NOT NULL AND rgb16 IS NOT NULL
             ORDER BY path",
        )?;
        let mut out = Vec::new();
        let rows = stmt.query_map([], |r| {
            let path: String = r.get(0)?;
            let size: i64 = r.get(1)?;
            let mtime_sec: i64 = r.get(2)?;
            let sha256: String = r.get(3)?;
            let phash: i64 = r.get(4)?;
            let rgb16: Vec<u8> = r.get(5)?;
            let width: i64 = r.get(6)?;
            let height: i64 = r.get(7)?;
            let exif_dt: Option<String> = r.get(8)?;
            Ok(ImageRecord {
                path: PathBuf::from(&path),
                size: size as u64,
                mtime_sec,
                sha256,
                phash: phash as u64,
                rgb16,
                width: width as u32,
                height: height as u32,
                exif_dt,
            })
        })?;
        for row in rows {
            let rec = row?;
            if Self::path_in_roots(&util::path_to_string(&rec.path), roots) {
                out.push(rec);
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// All skipped rows under `roots` as (path, reason), sorted by path.
    pub fn load_skipped_under(&self, roots: &[PathBuf]) -> Result<Vec<(PathBuf, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, COALESCE(skip_reason, 'unknown') FROM files WHERE status = 'skipped' ORDER BY path",
        )?;
        let mut out = Vec::new();
        let rows = stmt.query_map([], |r| {
            let path: String = r.get(0)?;
            let reason: String = r.get(1)?;
            Ok((PathBuf::from(path), reason))
        })?;
        for row in rows {
            let (path, reason) = row?;
            if Self::path_in_roots(&util::path_to_string(&path), roots) {
                out.push((path, reason));
            }
        }
        Ok(out)
    }

    /// Delete rows under `roots` whose paths were not seen in the latest scan.
    pub fn prune_under(&mut self, roots: &[PathBuf], seen: &HashSet<String>) -> Result<usize> {
        let paths: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT path FROM files")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row?);
            }
            v
        };
        let stale: Vec<String> = paths
            .into_iter()
            .filter(|p| Self::path_in_roots(p, roots) && !seen.contains(p))
            .collect();
        if stale.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM files WHERE path = ?1")?;
            for p in &stale {
                stmt.execute(params![p])?;
            }
        }
        tx.commit()?;
        Ok(stale.len())
    }

    pub fn delete_path(&mut self, path: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM files WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Escape hatch for tests / debugging: count rows.
    pub fn count_rows(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        Ok(n as usize)
    }
}

fn row_to_dbrow(r: &rusqlite::Row<'_>) -> rusqlite::Result<DbRow> {
    let path: String = r.get(0)?;
    let size: i64 = r.get(1)?;
    let mtime_sec: i64 = r.get(2)?;
    let sha256: Option<String> = r.get(3)?;
    let phash: Option<i64> = r.get(4)?;
    let rgb16: Option<Vec<u8>> = r.get(5)?;
    let width: Option<i64> = r.get(6)?;
    let height: Option<i64> = r.get(7)?;
    let exif_dt: Option<String> = r.get(8)?;
    let status_str: String = r.get(9)?;
    let skip_reason: Option<String> = r.get(10)?;
    let indexed_at: i64 = r.get(11)?;
    let status = match status_str.as_str() {
        "ok" => Status::Ok,
        _ => Status::Skipped,
    };
    Ok(DbRow {
        path,
        size,
        mtime_sec,
        sha256,
        phash: phash.map(|v| v as u64),
        rgb16,
        width: width.map(|v| v as u32),
        height: height.map(|v| v as u32),
        exif_dt,
        status,
        skip_reason,
        indexed_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_row(path: &str, size: i64, mtime: i64) -> DbRow {
        DbRow {
            path: path.into(),
            size,
            mtime_sec: mtime,
            sha256: Some("deadbeef".into()),
            phash: Some(42),
            rgb16: Some(vec![7u8; 768]),
            width: Some(10),
            height: Some(10),
            exif_dt: None,
            status: Status::Ok,
            skip_reason: None,
            indexed_at: 1,
        }
    }

    #[test]
    fn cache_hit_rule() {
        let row = sample_row("/x/a.jpg", 100, 1000);
        assert!(is_cache_hit(&row, 100, 1000));
        assert!(is_cache_hit(&row, 100, 1002));
        assert!(is_cache_hit(&row, 100, 998));
        assert!(!is_cache_hit(&row, 100, 1003));
        assert!(!is_cache_hit(&row, 100, 997));
        assert!(!is_cache_hit(&row, 101, 1000));
    }

    #[test]
    fn schema_columns_and_round_trip() {
        let dir = tempdir().unwrap();
        let mut cache = Cache::open(dir.path()).unwrap();
        let row = sample_row("/root/a.jpg", 123, 456);
        cache.upsert_batch(&[row]).unwrap();
        let got = cache.lookup_path("/root/a.jpg").unwrap().unwrap();
        assert_eq!(got.size, 123);
        assert_eq!(got.mtime_sec, 456);
        assert_eq!(got.phash, Some(42));
        assert_eq!(got.status, Status::Ok);
        assert_eq!(got.rgb16.as_ref().unwrap().len(), 768);

        let per = cache.lookup_sha("deadbeef").unwrap().unwrap();
        assert_eq!(per.phash, 42);
        assert_eq!(per.width, 10);

        // schema column check matches PLAN.md
        let cols: Vec<String> = cache
            .conn
            .prepare("PRAGMA table_info(files)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            cols,
            vec![
                "path",
                "size",
                "mtime_sec",
                "sha256",
                "phash",
                "rgb16",
                "width",
                "height",
                "exif_dt",
                "status",
                "skip_reason",
                "indexed_at"
            ]
        );
        let mode: String = cache
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");

        // pruning removes only unseen paths under the roots
        let roots = vec![PathBuf::from("/root")];
        let mut seen = HashSet::new();
        seen.insert("/other/keep.jpg".to_string());
        let pruned = cache.prune_under(&roots, &seen).unwrap();
        assert_eq!(pruned, 1);
        assert!(cache.lookup_path("/root/a.jpg").unwrap().is_none());
    }
}
