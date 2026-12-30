//! Exact + perceptual grouping and the lexicographic keep recommendation.

use crate::hash::{self, Perceptual};
use crate::mih::MihIndex;
use crate::model::{ImageRecord, MAX_NEAR_GROUP_SIZE, PIXEL_COUNT_TIE_TOLERANCE};
use crate::util;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ExactGroup {
    pub sha256: String,
    /// Members sorted best-keep first.
    pub members: Vec<ImageRecord>,
    pub keep: PathBuf,
    pub keep_reason: String,
    pub reclaimable: u64,
}

#[derive(Debug, Clone)]
pub struct NearGroup {
    /// Cluster seed path (first member in clustering order).
    pub seed: PathBuf,
    /// All members including exact copies, sorted best-keep first.
    pub members: Vec<ImageRecord>,
    /// One representative per distinct sha256, sorted best-keep first.
    pub unique_members: Vec<ImageRecord>,
    pub keep: PathBuf,
    pub keep_reason: String,
    /// Bytes reclaimable by keeping one unique image (non-keep unique representatives only;
    /// exact-copy bytes are already counted in exact groups).
    pub reclaimable: u64,
}

#[derive(Debug, Clone, Default)]
pub struct GroupingResult {
    pub exact_groups: Vec<ExactGroup>,
    pub near_groups: Vec<NearGroup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateSource {
    Exif,
    PathYear,
    Mtime,
}

#[derive(Debug, Clone)]
pub struct DateInfo {
    pub ts: i64,
    pub source: DateSource,
    pub label: String,
}

fn parse_normalized_dt(s: &str) -> Option<i64> {
    let (date, time) = s.split_once(' ')?;
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let mo: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    if dp.next().is_some() {
        return None;
    }
    let mut tp = time.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next()?.parse().ok()?;
    if tp.next().is_some() {
        return None;
    }
    Some(util::days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec)
}

/// Find the first standalone 4-digit year in 1990..=2030 in the path string.
pub fn year_in_path(path: &Path) -> Option<i64> {
    let s = path.to_string_lossy();
    let b = s.as_bytes();
    let mut i = 0;
    while i + 4 <= b.len() {
        if b[i].is_ascii_digit()
            && b[i + 1].is_ascii_digit()
            && b[i + 2].is_ascii_digit()
            && b[i + 3].is_ascii_digit()
        {
            let start_ok = i == 0 || !b[i - 1].is_ascii_digit();
            let end_ok = i + 4 == b.len() || !b[i + 4].is_ascii_digit();
            if start_ok && end_ok {
                if let Ok(y) = s[i..i + 4].parse::<i64>()
                    && (1990..=2030).contains(&y)
                {
                    return Some(y);
                }
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    None
}

/// Display/debug date info (not used for keep ranking): EXIF DateTimeOriginal, else a 4-digit
/// year in the path, else mtime.
pub fn date_info(rec: &ImageRecord) -> DateInfo {
    if let Some(exif_dt) = &rec.exif_dt
        && let Some(ts) = parse_normalized_dt(exif_dt)
    {
        return DateInfo {
            ts,
            source: DateSource::Exif,
            label: exif_dt.clone(),
        };
    }
    if let Some(y) = year_in_path(&rec.path) {
        return DateInfo {
            ts: util::days_from_civil(y, 1, 1) * 86400,
            source: DateSource::PathYear,
            label: y.to_string(),
        };
    }
    DateInfo {
        ts: rec.mtime_sec,
        source: DateSource::Mtime,
        label: util::format_datetime_utc(rec.mtime_sec),
    }
}

/// Path components that mark a "junk dump" location (messaging exports, camera dumps, backups,
/// temp/download folders). A junk marker must outrank the more-specific-path preference.
pub const JUNK_SEGMENTS: &[&str] = &[
    "whatsapp",
    "telegram",
    "messenger",
    "signal",
    "dcim",
    "dump",
    "backup",
    "temp",
    "tmp",
    ".trash",
    "download",
    "downloads",
];

/// Path quality for the keep recommendation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathQuality {
    /// Junk penalty (lower is cleaner). Junk always outranks depth.
    pub junk: u32,
    /// Human-readable cause of the junk score (first marker found), for the reason string.
    pub junk_cause: Option<String>,
    /// Number of name components (higher = more specific path).
    pub depth: usize,
}

/// Score a path for "cleanliness" (junk markers) and specificity (depth). Deeper paths are
/// preferred (more specific), but not when they contain junk markers.
pub fn path_quality(path: &Path) -> PathQuality {
    let s = path.to_string_lossy().to_lowercase();
    let mut junk = 0u32;
    let mut junk_cause: Option<String> = None;
    for comp in path.components() {
        let std::path::Component::Normal(part) = comp else {
            continue;
        };
        let seg = part.to_string_lossy().to_lowercase();
        if JUNK_SEGMENTS.contains(&seg.as_str()) || seg.contains("whatsapp") {
            junk += 50;
            if junk_cause.is_none() {
                junk_cause = Some(format!("junk dir '{seg}'"));
            }
        }
    }
    if s.contains("copy of") {
        junk += 50;
        if junk_cause.is_none() {
            junk_cause = Some("copy marker 'copy of'".to_string());
        }
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'(' && bytes[i + 1].is_ascii_digit() {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b')' {
                junk += 20;
                if junk_cause.is_none() {
                    junk_cause = Some(format!("copy suffix '{}'", &s[i..=j]));
                }
                i = j;
            }
        }
        i += 1;
    }
    let depth = path
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    PathQuality {
        junk,
        junk_cause,
        depth,
    }
}

/// Lower junk wins; at equal junk, the more specific (deeper) path wins.
fn path_rank_cmp(a: &Path, b: &Path) -> Ordering {
    let qa = path_quality(a);
    let qb = path_quality(b);
    qa.junk.cmp(&qb.junk).then_with(|| qb.depth.cmp(&qa.depth))
}

/// EXIF DateTimeOriginal timestamp for ranking. Path year and mtime are deliberately ignored.
fn exif_ts(rec: &ImageRecord) -> Option<i64> {
    rec.exif_dt.as_deref().and_then(parse_normalized_dt)
}

/// Date key: both EXIF -> earlier wins; exactly one EXIF -> the one with EXIF wins; neither ties.
fn date_rank_cmp(a: &ImageRecord, b: &ImageRecord) -> Ordering {
    match (exif_ts(a), exif_ts(b)) {
        (Some(at), Some(bt)) => at.cmp(&bt),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Reason label for an EXIF DateTimeOriginal: `YYYY-MM-DD HH:MM`.
fn exif_label(dt: &str) -> String {
    if dt.len() == 19 && dt.as_bytes().get(16) == Some(&b':') {
        dt[..16].to_string()
    } else {
        dt.to_string()
    }
}

fn pixel_tier(rec: &ImageRecord, max_pixels: u64) -> u8 {
    let px = rec.pixel_count();
    if max_pixels == 0 || (px as f64) >= (max_pixels as f64) * (1.0 - PIXEL_COUNT_TIE_TOLERANCE) {
        0
    } else {
        1
    }
}

fn rank_cmp(a: &ImageRecord, b: &ImageRecord, max_pixels: u64, org: Option<&Path>) -> Ordering {
    let ao = a.in_tree(org);
    let bo = b.in_tree(org);
    bo.cmp(&ao)
        .then_with(|| date_rank_cmp(a, b))
        .then_with(|| pixel_tier(a, max_pixels).cmp(&pixel_tier(b, max_pixels)))
        .then_with(|| b.size.cmp(&a.size))
        .then_with(|| path_rank_cmp(&a.path, &b.path))
        .then_with(|| a.path.cmp(&b.path))
}

/// Transparent reason string explaining why `winner` beats `runner_up` (lexicographic keys).
pub fn keep_reason(
    winner: &ImageRecord,
    runner_up: Option<&ImageRecord>,
    max_pixels: u64,
    org: Option<&Path>,
) -> String {
    let Some(other) = runner_up else {
        return "only candidate".to_string();
    };
    let win_org = winner.in_tree(org);
    let other_org = other.in_tree(org);
    if win_org != other_org && win_org {
        return "in organised tree".to_string();
    }
    match (exif_ts(winner), exif_ts(other)) {
        (Some(wt), Some(ot)) if wt != ot => {
            let label = winner.exif_dt.as_deref().map(exif_label).unwrap_or_default();
            return format!("earliest EXIF DateTimeOriginal ({label})");
        }
        (Some(_), None) => {
            return "has EXIF capture date (other copy has none)".to_string();
        }
        _ => {}
    }
    if pixel_tier(winner, max_pixels) != pixel_tier(other, max_pixels) {
        return format!(
            "larger pixel count ({}x{} = {} px)",
            winner.width,
            winner.height,
            winner.pixel_count()
        );
    }
    if winner.size != other.size {
        return format!("larger file size ({} bytes)", winner.size);
    }
    let wq = path_quality(&winner.path);
    let oq = path_quality(&other.path);
    if wq.junk != oq.junk {
        let cause = if wq.junk < oq.junk {
            oq.junk_cause
        } else {
            wq.junk_cause
        };
        return match cause {
            Some(c) => format!("cleaner path ({c})"),
            None => "cleaner path (fewer junk markers)".to_string(),
        };
    }
    if wq.depth != oq.depth {
        return format!(
            "more specific path ({} vs {} levels)",
            wq.depth, oq.depth
        );
    }
    "tie-break: lexicographic path".to_string()
}

/// Lexicographic keep recommendation over a set of related records.
pub fn recommend_keep(records: &[ImageRecord], org: Option<&Path>) -> (ImageRecord, String) {
    let max_pixels = records.iter().map(|r| r.pixel_count()).max().unwrap_or(0);
    let mut sorted: Vec<ImageRecord> = records.to_vec();
    sorted.sort_by(|a, b| rank_cmp(a, b, max_pixels, org));
    let reason = keep_reason(&sorted[0], sorted.get(1), max_pixels, org);
    (sorted[0].clone(), reason)
}

/// Group records into exact (sha256) groups and near-duplicate clusters.
pub fn group_records(records: &[ImageRecord], org: Option<&Path>) -> GroupingResult {
    // 1. Collapse exact sha256 groups; pick a representative per unique image.
    let mut by_sha: BTreeMap<String, Vec<ImageRecord>> = BTreeMap::new();
    for r in records {
        by_sha.entry(r.sha256.clone()).or_default().push(r.clone());
    }

    let mut exact_groups = Vec::new();
    let mut reps: Vec<ImageRecord> = Vec::new();
    let mut copy_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (sha, members) in &by_sha {
        copy_counts.insert(sha.clone(), members.len());
        let max_pixels = members.iter().map(|m| m.pixel_count()).max().unwrap_or(0);
        let mut sorted = members.clone();
        sorted.sort_by(|a, b| rank_cmp(a, b, max_pixels, org));
        reps.push(sorted[0].clone());
        if sorted.len() >= 2 {
            let reason = keep_reason(&sorted[0], sorted.get(1), max_pixels, org);
            let reclaimable: u64 = sorted[1..].iter().map(|m| m.size).sum();
            exact_groups.push(ExactGroup {
                sha256: sha.clone(),
                keep: sorted[0].path.clone(),
                members: sorted,
                keep_reason: reason,
                reclaimable,
            });
        }
    }

    // 2. Perceptual clustering on unique images only.
    let n = reps.len();
    let percs: Vec<Perceptual> = reps.iter().map(Perceptual::from).collect();
    let hashes: Vec<u64> = reps.iter().map(|r| r.phash).collect();
    let mut neighbors: Vec<Vec<usize>> = vec![Vec::new(); n];
    if n >= 2 {
        let index = MihIndex::build(&hashes);
        for i in 0..n {
            for j in index.candidates(hashes[i]) {
                if j <= i {
                    continue;
                }
                if hash::gate(&percs[i], &percs[j]).is_some() {
                    neighbors[i].push(j);
                    neighbors[j].push(i);
                }
            }
        }
        for list in &mut neighbors {
            list.sort_unstable();
            list.dedup();
        }
    }

    // Deterministic candidate order: organised tree first, then higher pixel count, then path.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        let ao = reps[a].in_tree(org);
        let bo = reps[b].in_tree(org);
        bo.cmp(&ao)
            .then_with(|| reps[b].pixel_count().cmp(&reps[a].pixel_count()))
            .then_with(|| reps[a].path.cmp(&reps[b].path))
    });

    // 3. Star / greedy medoid clustering: join only if gate passes against cluster seed.
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    let mut cluster_sizes: Vec<usize> = Vec::new();
    for &idx in &order {
        let copy_n = *copy_counts.get(&reps[idx].sha256).unwrap_or(&1);
        let mut joined = false;
        for (c, members) in clusters.iter().enumerate() {
            let seed = members[0];
            if neighbors[idx].binary_search(&seed).is_ok()
                && cluster_sizes[c] + copy_n <= MAX_NEAR_GROUP_SIZE
            {
                clusters[c].push(idx);
                cluster_sizes[c] += copy_n;
                joined = true;
                break;
            }
        }
        if !joined {
            clusters.push(vec![idx]);
            cluster_sizes.push(copy_n);
        }
    }

    // 4. Expand clusters with exact copies and build near groups (>= 2 distinct images).
    let mut near_groups = Vec::new();
    for cluster in clusters {
        if cluster.len() < 2 {
            continue;
        }
        let seed = reps[cluster[0]].path.clone();
        let mut expanded: Vec<ImageRecord> = Vec::new();
        let mut unique: Vec<ImageRecord> = Vec::new();
        for &idx in &cluster {
            let rep = &reps[idx];
            unique.push(rep.clone());
            if let Some(copies) = by_sha.get(&rep.sha256) {
                expanded.extend(copies.iter().cloned());
            }
        }
        let max_pixels = expanded.iter().map(|m| m.pixel_count()).max().unwrap_or(0);
        expanded.sort_by(|a, b| rank_cmp(a, b, max_pixels, org));
        unique.sort_by(|a, b| rank_cmp(a, b, max_pixels, org));
        let keep_sha = expanded[0].sha256.clone();
        let reason = keep_reason(&expanded[0], expanded.get(1), max_pixels, org);
        let reclaimable: u64 = unique
            .iter()
            .filter(|r| r.sha256 != keep_sha)
            .map(|r| r.size)
            .sum();
        near_groups.push(NearGroup {
            seed,
            keep: expanded[0].path.clone(),
            members: expanded,
            unique_members: unique,
            keep_reason: reason,
            reclaimable,
        });
    }
    near_groups.sort_by(|a, b| a.seed.cmp(&b.seed));

    GroupingResult {
        exact_groups,
        near_groups,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(path: &str, sha: &str, phash: u64, w: u32, h: u32, size: u64) -> ImageRecord {
        ImageRecord {
            path: PathBuf::from(path),
            size,
            mtime_sec: 1_600_000_000,
            sha256: sha.to_string(),
            phash,
            rgb16: vec![100u8; 768],
            width: w,
            height: h,
            exif_dt: None,
        }
    }

    #[test]
    fn path_year_and_penalty() {
        assert_eq!(
            year_in_path(Path::new("/photos/2019/IMG_0001.jpg")),
            Some(2019)
        );
        assert_eq!(
            year_in_path(Path::new("/photos/1980/x.jpg")),
            None
        );
        assert_eq!(
            year_in_path(Path::new("/photos/IMG_20190507.jpg")),
            None
        );
        let junk = path_quality(Path::new("/a/b/WhatsApp/Copy of x (1).jpg"));
        let clean = path_quality(Path::new("/a/b/x.jpg"));
        assert!(junk.junk > clean.junk);
        assert!(
            junk.junk_cause
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains("whatsapp")
        );
        for segment in [
            "telegram",
            "messenger",
            "signal",
            "dcim",
            "dump",
            "backup",
            "temp",
            "tmp",
            ".trash",
            "download",
            "downloads",
        ] {
            let q = path_quality(&PathBuf::from(format!("/photos/2020/{segment}/x.jpg")));
            assert!(q.junk > 0, "expected junk penalty for {segment}");
        }
    }

    #[test]
    fn more_specific_path_wins_and_junk_loses() {
        // Neither has EXIF (path year and mtime differ too): date key ties, deeper path wins.
        let shallow = ImageRecord {
            mtime_sec: 1_000_000_000,
            ..rec("/photos/holidays/photo.jpg", "shallow", 0, 100, 100, 100)
        };
        let year = ImageRecord {
            mtime_sec: 1_600_000_000,
            ..rec("/photos/holidays/2015/photo.jpg", "year", 0, 100, 100, 100)
        };
        let deeper = ImageRecord {
            mtime_sec: 1_700_000_000,
            ..rec(
                "/photos/holidays/2015/nz/photo.jpg",
                "deeper",
                0,
                100,
                100,
                100,
            )
        };
        let (win, reason) = recommend_keep(&[shallow.clone(), year.clone()], None);
        assert_eq!(win.path, year.path);
        assert!(reason.contains("more specific path"), "{reason}");
        let (win, reason) = recommend_keep(&[year.clone(), deeper.clone()], None);
        assert_eq!(win.path, deeper.path);
        assert!(reason.contains("more specific path"), "{reason}");

        // A junk dir outranks depth: deep WhatsApp path loses to shallower clean path.
        let clean = ImageRecord {
            exif_dt: Some("2014-01-01 00:00:00".into()),
            ..rec("/photos/2014/photo.jpg", "clean", 0, 100, 100, 100)
        };
        let whatsapp = ImageRecord {
            exif_dt: Some("2014-01-01 00:00:00".into()),
            ..rec(
                "/photos/2014/phone/WhatsApp/photo.jpg",
                "junk-wa",
                0,
                100,
                100,
                100,
            )
        };
        let (win, reason) = recommend_keep(&[whatsapp.clone(), clean.clone()], None);
        assert_eq!(win.path, clean.path);
        assert!(reason.contains("cleaner path"), "{reason}");
        assert!(reason.to_lowercase().contains("whatsapp"), "{reason}");

        // DCIM camera dump also loses to a shallower clean path.
        let clean_dcim = ImageRecord {
            exif_dt: Some("2014-01-01 00:00:00".into()),
            ..rec("/photos/2014/IMG_1.jpg", "clean-dcim", 0, 100, 100, 100)
        };
        let dcim = ImageRecord {
            exif_dt: Some("2014-01-01 00:00:00".into()),
            ..rec(
                "/photos/2014/phone/DCIM/IMG_1.jpg",
                "junk-dcim",
                0,
                100,
                100,
                100,
            )
        };
        let (win, reason) = recommend_keep(&[dcim, clean_dcim.clone()], None);
        assert_eq!(win.path, clean_dcim.path);
        assert!(reason.contains("cleaner path"), "{reason}");
        assert!(reason.to_lowercase().contains("dcim"), "{reason}");
    }

    #[test]
    fn keep_ordering_lexicographic() {
        let org = Path::new("/org");
        // organized beats earlier date outside
        let a = ImageRecord {
            exif_dt: Some("2020-01-01 00:00:00".into()),
            ..rec("/org/x.jpg", "a", 0, 100, 100, 10)
        };
        let b = ImageRecord {
            exif_dt: Some("2010-01-01 00:00:00".into()),
            ..rec("/backlog/y.jpg", "b", 0, 100, 100, 999)
        };
        let (win, reason) = recommend_keep(&[b.clone(), a.clone()], Some(org));
        assert_eq!(win.path, a.path);
        assert_eq!(reason, "in organised tree");

        // earliest date wins within same tree
        let c = ImageRecord {
            exif_dt: Some("2021-06-01 10:00:00".into()),
            ..rec("/org/c.jpg", "c", 0, 100, 100, 10)
        };
        let (win, reason) = recommend_keep(&[c.clone(), a.clone()], Some(org));
        assert_eq!(win.path, a.path);
        assert!(reason.contains("earliest EXIF DateTimeOriginal"), "{reason}");

        // pixel count within 5% is treated as equal -> larger size wins
        let big = rec("/org/big.jpg", "big", 0, 1000, 1000, 500);
        let big_small_file = rec("/org/big2.jpg", "big2", 0, 1000, 1000, 400);
        let (win, reason) = recommend_keep(&[big_small_file.clone(), big.clone()], Some(org));
        assert_eq!(win.path, big.path);
        assert!(reason.contains("larger file size"));

        // 6% smaller pixels loses on pixel count even with bigger size
        let small_px = rec("/org/small.jpg", "s", 0, 940, 1000, 10_000);
        let (win, reason) = recommend_keep(&[small_px, big.clone()], Some(org));
        assert_eq!(win.path, big.path);
        assert!(reason.contains("larger pixel count"));
    }

    #[test]
    fn keep_date_is_exif_datetime_original_only() {
        // Both have EXIF: earlier EXIF wins even if the later one has a deeper/cleaner path.
        let earlier = ImageRecord {
            exif_dt: Some("2012-07-14 10:22:33".into()),
            ..rec("/photos/plain.jpg", "earlier", 0, 100, 100, 100)
        };
        let later_deeper = ImageRecord {
            exif_dt: Some("2013-07-14 10:22:33".into()),
            ..rec(
                "/photos/holidays/2013/nz/later.jpg",
                "later",
                0,
                100,
                100,
                100,
            )
        };
        let (win, reason) = recommend_keep(&[later_deeper.clone(), earlier.clone()], None);
        assert_eq!(win.path, earlier.path);
        assert_eq!(reason, "earliest EXIF DateTimeOriginal (2012-07-14 10:22)");

        // Exactly one has EXIF: the EXIF record wins even against a deeper junk copy whose
        // path year and mtime look earlier.
        let with_exif = ImageRecord {
            exif_dt: Some("2015-07-01 12:00:00".into()),
            ..rec(
                "/photos/holidays/2015/nz/photo.jpg",
                "with-exif",
                0,
                100,
                100,
                100,
            )
        };
        let no_exif_whatsapp = ImageRecord {
            mtime_sec: util::days_from_civil(2010, 1, 1) * 86400,
            ..rec(
                "/photos/2014/WhatsApp/photo.jpg",
                "no-exif",
                0,
                100,
                100,
                100,
            )
        };
        let (win, reason) = recommend_keep(
            &[no_exif_whatsapp.clone(), with_exif.clone()],
            None,
        );
        assert_eq!(win.path, with_exif.path);
        assert_eq!(reason, "has EXIF capture date (other copy has none)");

        // Neither has EXIF: date key ties and path specificity decides
        // (holidays/2015/nz > holidays/2015 > holidays).
        let a = rec("/photos/holidays/photo.jpg", "a", 0, 100, 100, 100);
        let b = rec("/photos/holidays/2015/photo.jpg", "b", 0, 100, 100, 100);
        let c = rec("/photos/holidays/2015/nz/photo.jpg", "c", 0, 100, 100, 100);
        let (win, reason) = recommend_keep(&[a.clone(), b.clone()], None);
        assert_eq!(win.path, b.path);
        assert!(reason.contains("more specific path"), "{reason}");
        let (win, reason) = recommend_keep(&[b.clone(), c.clone()], None);
        assert_eq!(win.path, c.path);
        assert!(reason.contains("more specific path"), "{reason}");

        // Same EXIF date with different path years (2012 vs 2016): path year must not act as
        // the date; the date key ties and deeper path specificity decides instead.
        let dir_2012 = ImageRecord {
            exif_dt: Some("2015-06-01 09:30:00".into()),
            ..rec("/photos/2012/photo.jpg", "p2012", 0, 100, 100, 100)
        };
        let dir_2016 = ImageRecord {
            exif_dt: Some("2015-06-01 09:30:00".into()),
            ..rec(
                "/photos/2016/holidays/photo.jpg",
                "p2016",
                0,
                100,
                100,
                100,
            )
        };
        let (win, reason) = recommend_keep(&[dir_2012.clone(), dir_2016.clone()], None);
        assert_eq!(win.path, dir_2016.path);
        assert!(reason.contains("more specific path"), "{reason}");
        assert!(!reason.contains("EXIF"), "{reason}");
    }

    #[test]
    fn exact_and_near_groups_with_expansion() {
        let org = Path::new("/org");
        let base = rec("/org/2019/base.jpg", "sha-base", 0b1010, 100, 100, 1000);
        let copy = rec("/backlog/2019/base_copy.jpg", "sha-base", 0b1010, 100, 100, 1000);
        // near: shares high bits -> hamming 2, same rgb16/thumbs -> passes gate
        let near = rec("/backlog/2019/base_small.jpg", "sha-near", 0b1010 ^ 0b11, 90, 90, 700);
        let unrelated = rec("/backlog/2019/other.jpg", "sha-other", !0b1010u64, 100, 100, 900);

        let res = group_records(
            &[base.clone(), copy.clone(), near.clone(), unrelated.clone()],
            Some(org),
        );
        assert_eq!(res.exact_groups.len(), 1);
        assert_eq!(res.exact_groups[0].members.len(), 2);
        assert_eq!(res.exact_groups[0].keep, base.path);

        assert_eq!(res.near_groups.len(), 1);
        let ng = &res.near_groups[0];
        assert_eq!(ng.unique_members.len(), 2);
        assert_eq!(ng.members.len(), 3, "near group expands exact copies");
        assert_eq!(ng.keep, base.path);
        let paths: Vec<_> = ng.members.iter().map(|m| m.path.clone()).collect();
        assert!(paths.contains(&copy.path));
        assert!(paths.contains(&near.path));
        assert!(!paths.contains(&unrelated.path));
    }

    #[test]
    fn near_cluster_cap_and_seed_rule() {
        // 25 unique sha images all identical perceptually -> cluster capped at 20, remainder in
        // a second cluster of 5.
        let mut records = Vec::new();
        for i in 0..25 {
            records.push(rec(
                &format!("/b/{i:02}.jpg"),
                &format!("sha-{i}"),
                0x5555_5555_5555_5555,
                100,
                100,
                100 + i as u64,
            ));
        }
        let res = group_records(&records, None);
        assert_eq!(res.near_groups.len(), 2);
        let mut sizes: Vec<usize> = res
            .near_groups
            .iter()
            .map(|g| g.unique_members.len())
            .collect();
        sizes.sort_unstable();
        assert_eq!(sizes, vec![5, 20]);
        assert!(res.near_groups.iter().all(|g| g.members.len() <= 20));

        // seed rule: C matches B but not A (seed), so C starts its own cluster.
        let a = rec("/b/a.jpg", "a", 0x0000_0000_0000_0000, 100, 100, 3);
        let b = rec("/b/b.jpg", "b", 0x0000_0000_0000_00ff, 100, 100, 2);
        let c = rec("/b/c.jpg", "c", 0x0000_0000_0000_ffff, 100, 100, 1);
        // hamming(a,b)=8<=10 pass; hamming(b,c)=8 pass; hamming(a,c)=16 fail
        assert_eq!(crate::hash::hamming(a.phash, b.phash), 8);
        assert_eq!(crate::hash::hamming(b.phash, c.phash), 8);
        assert_eq!(crate::hash::hamming(a.phash, c.phash), 16);
        let res = group_records(&[a.clone(), b.clone(), c.clone()], None);
        // order by pixel count equal -> path asc: a(seed), b joins a, c fails against seed a -> own
        assert_eq!(res.near_groups.len(), 1);
        assert_eq!(res.near_groups[0].unique_members.len(), 2);
        assert!(!res.near_groups[0].members.iter().any(|m| m.path == c.path));
    }

    #[test]
    fn date_fallbacks() {
        let mut r = rec("/photos/2015/IMG.jpg", "s", 0, 10, 10, 1);
        r.mtime_sec = util::days_from_civil(2022, 1, 1) * 86400;
        let d = date_info(&r);
        assert_eq!(d.source, DateSource::PathYear);
        assert_eq!(d.label, "2015");

        let mut r2 = rec("/photos/no_year.jpg", "s", 0, 10, 10, 1);
        r2.mtime_sec = util::days_from_civil(2022, 1, 1) * 86400;
        let d2 = date_info(&r2);
        assert_eq!(d2.source, DateSource::Mtime);
        assert_eq!(d2.ts, r2.mtime_sec);

        let mut r3 = rec("/photos/no_year.jpg", "s", 0, 10, 10, 1);
        r3.exif_dt = Some("2021-06-01 10:00:00".into());
        let d3 = date_info(&r3);
        assert_eq!(d3.source, DateSource::Exif);
        assert_eq!(d3.ts, util::days_from_civil(2021, 6, 1) * 86400 + 10 * 3600);
    }
}
