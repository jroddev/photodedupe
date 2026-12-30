//! Shared data types and tunable constants.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Tunable perceptual gating constants (single block, per PLAN.md).
// ---------------------------------------------------------------------------

/// Two images must have aspect ratios within 10% of each other to be near-duplicates.
pub const ASPECT_RATIO_TOLERANCE: f64 = 0.10;
/// Maximum pHash Hamming distance for a near-duplicate candidate.
pub const PHASH_MAX_HAMMING: u32 = 10;
/// At or below this Hamming distance the RGB MAD gate is looser.
pub const PHASH_CLOSE_HAMMING: u32 = 4;
/// RGB MAD threshold (0..255 scale, mean absolute channel difference) for Hamming <= 4.
pub const RGB_MAD_MAX_CLOSE: f64 = 24.0;
/// RGB MAD threshold for Hamming 5..=10 (stricter).
pub const RGB_MAD_MAX_FAR: f64 = 12.0;
/// Maximum number of members (including exact copies) in a near-duplicate cluster.
pub const MAX_NEAR_GROUP_SIZE: usize = 20;
/// Images within this fraction of the group's max pixel count tie on the pixel key.
pub const PIXEL_COUNT_TIE_TOLERANCE: f64 = 0.05;

/// Extensions counted and reported as skipped (not indexed) in P0.
pub const RAW_EXTENSIONS: &[&str] = &["cr2", "nef", "arw", "dng"];
/// Video extensions counted and reported as skipped (not indexed) in P0.
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "3gp", "avi"];
/// Image extensions P0 knows how to decode.
pub const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "jpe", "png", "gif", "webp", "tif", "tiff"];

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// An indexed image whose fingerprint is available.
#[derive(Debug, Clone)]
pub struct ImageRecord {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_sec: i64,
    pub sha256: String,
    pub phash: u64,
    pub rgb16: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub exif_dt: Option<String>,
}

/// Perceptual data shared between identical-sha files.
#[derive(Debug, Clone)]
pub struct PerceptualData {
    pub phash: u64,
    pub rgb16: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub exif_dt: Option<String>,
}

impl ImageRecord {
    pub fn pixel_count(&self) -> u64 {
        self.width as u64 * self.height as u64
    }

    pub fn in_tree(&self, root: Option<&Path>) -> bool {
        match root {
            Some(r) => self.path.starts_with(r),
            None => false,
        }
    }
}

/// Row representation used by the scanner/cache.
#[derive(Debug, Clone)]
pub struct DbRow {
    pub path: String,
    pub size: i64,
    pub mtime_sec: i64,
    pub sha256: Option<String>,
    pub phash: Option<u64>,
    pub rgb16: Option<Vec<u8>>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub exif_dt: Option<String>,
    pub status: Status,
    pub skip_reason: Option<String>,
    pub indexed_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Skipped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Skipped => "skipped",
        }
    }
}

/// Summary printed before UI/apply (scan and Flow B pre-flight).
#[derive(Debug, Clone, Default)]
pub struct ScanSummary {
    pub roots: Vec<PathBuf>,
    pub files_seen: usize,
    pub indexed_images: usize,
    pub unique_images: usize,
    pub exact_groups: usize,
    pub near_groups: usize,
    pub reclaimable_exact: u64,
    pub reclaimable_near: u64,
    pub skipped: BTreeMap<String, usize>,
    pub decoded: usize,
    pub cache_hits: usize,
    pub sha_reused: usize,
    pub warnings: Vec<String>,
}

impl ScanSummary {
    pub fn reclaimable_total(&self) -> u64 {
        self.reclaimable_exact + self.reclaimable_near
    }
}
