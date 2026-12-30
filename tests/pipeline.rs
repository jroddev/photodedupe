mod common;

use common::*;
use photodedupe::cache::Cache;
use photodedupe::hash;
use photodedupe::matcher::{MatchOptions, format_match_report, run_match};
use photodedupe::mover;
use photodedupe::scanner::{ScanOptions, format_scan_summary, run_scan};
use photodedupe::util;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn scan_opts(dirs: Vec<PathBuf>, cache_dir: &Path, workers: usize) -> ScanOptions {
    ScanOptions {
        dirs,
        workers,
        cache_dir: cache_dir.to_path_buf(),
        dedupe_root: None,
        warn_dedupe_dev: false,
    }
}

fn make_scan_tree(root: &Path) {
    let base = encode_jpeg(&scene_a(160, 120), 90);
    write_file(&root.join("base.jpg"), &base);
    write_file(&root.join("base_copy.jpg"), &base);
    let small = scene_a(160, 120).resize_exact(112, 84, image::imageops::FilterType::Lanczos3);
    write_file(&root.join("base_small.jpg"), &encode_jpeg(&small, 60));
    write_file(
        &root.join("unrelated.jpg"),
        &encode_jpeg(&scene_b(160, 120), 90),
    );
    write_file(
        &root.join("png_photo.png"),
        &encode_png(&scene_c(120, 90)),
    );
    write_file(&root.join("corrupt.jpg"), b"this is not a jpeg at all");
    write_file(&root.join("empty.jpg"), b"");
    write_file(&root.join("raw.CR2"), b"fake raw bytes");
    write_file(&root.join("clip.mp4"), b"fake video bytes");
    write_file(&root.join("notes.txt"), b"unsupported extension");
    // ignored locations
    write_file(
        &root.join(".hidden/secret.jpg"),
        &encode_jpeg(&scene_c(80, 60), 80),
    );
    write_file(
        &root.join("@eaDir/thumb.jpg"),
        &encode_jpeg(&scene_c(80, 60), 80),
    );
    write_file(
        &root.join("_photodedupe/old.jpg"),
        &encode_jpeg(&scene_c(80, 60), 80),
    );
    write_file(
        &root.join("sub/.hidden.jpg"),
        &encode_jpeg(&scene_c(80, 60), 80),
    );
}

#[test]
fn scan_indexes_skips_groups_and_rescans_with_zero_decodes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    make_scan_tree(&root);

    let first = run_scan(&scan_opts(vec![root.clone()], &cache_dir, 1)).unwrap();
    let s = &first.summary;
    assert_eq!(s.files_seen, 10, "5 images + corrupt + empty + raw + video + txt");
    assert_eq!(s.indexed_images, 5, "base, copy, small, unrelated, png");
    assert_eq!(s.unique_images, 4, "base/copy share sha");
    assert_eq!(s.exact_groups, 1);
    assert_eq!(s.near_groups, 1, "base+copy+small cluster");
    assert_eq!(s.skipped.get("corrupt"), Some(&1));
    assert_eq!(s.skipped.get("empty"), Some(&1));
    assert_eq!(s.skipped.get("raw"), Some(&1));
    assert_eq!(s.skipped.get("video"), Some(&1));
    assert_eq!(s.skipped.get("unsupported"), Some(&1));
    assert!(!s.skipped.contains_key("read_error"));
    assert!(s.decoded > 0);
    assert_eq!(s.reclaimable_exact, s.reclaimable_exact.max(1));

    // ignored dirs are not indexed at all
    let db = Cache::open(&cache_dir).unwrap();
    assert!(db.lookup_path(&util::path_to_string(&root.join(".hidden/secret.jpg"))).unwrap().is_none());
    assert!(db.lookup_path(&util::path_to_string(&root.join("@eaDir/thumb.jpg"))).unwrap().is_none());
    assert!(db.lookup_path(&util::path_to_string(&root.join("_photodedupe/old.jpg"))).unwrap().is_none());

    let text = format_scan_summary(s);
    assert!(text.contains("files seen"));
    assert!(text.contains("unique images"));
    assert!(text.contains("exact groups"));
    assert!(text.contains("near groups"));
    assert!(text.contains("reclaimable bytes"));
    assert!(text.contains("skipped"));
    assert!(text.contains("corrupt: 1"));

    // Rescan unchanged tree: every file is a cache hit and nothing is decoded.
    let second = run_scan(&scan_opts(vec![root.clone()], &cache_dir, 1)).unwrap();
    let s2 = &second.summary;
    assert_eq!(s2.decoded, 0, "rescan must perform zero decodes");
    assert_eq!(s2.cache_hits, 10);
    assert_eq!(s2.files_seen, 10);
    assert_eq!(s2.indexed_images, 5);
    assert_eq!(s2.unique_images, 4);
    assert_eq!(s2.exact_groups, 1);
    assert_eq!(s2.near_groups, 1);
    assert_eq!(s2.skipped, s.skipped);
}

#[test]
fn scan_reuses_sha_perceptual_data_without_decoding_new_copy() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    let bytes = encode_jpeg(&scene_a(128, 96), 90);
    write_file(&root.join("one/a.jpg"), &bytes);

    let first = run_scan(&scan_opts(vec![root.clone()], &cache_dir, 1)).unwrap();
    assert_eq!(first.summary.decoded, 1);
    assert_eq!(first.summary.sha_reused, 0);

    write_file(&root.join("copy/a.jpg"), &bytes);
    let second = run_scan(&scan_opts(vec![root.clone()], &cache_dir, 1)).unwrap();
    let s = &second.summary;
    assert_eq!(s.files_seen, 2);
    assert_eq!(s.cache_hits, 1, "original path is a cache hit");
    assert_eq!(s.decoded, 0, "new copy reuses perceptual data by sha256");
    assert_eq!(s.sha_reused, 1);
    assert_eq!(s.indexed_images, 2);
    assert_eq!(s.unique_images, 1);
    assert_eq!(s.exact_groups, 1);
}

#[test]
fn scan_applies_exif_orientation_and_datetime_original() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");

    // Stored pixels are unrotated scene A; EXIF orientation 6 means "rotate 90 CW to display".
    let plain = encode_jpeg(&scene_a(160, 120), 85);
    let with_exif = add_exif(&plain, 6, "2019:05:07 12:34:56");
    write_file(&root.join("rotated.jpg"), &with_exif);

    let outcome = run_scan(&scan_opts(vec![root.clone()], &cache_dir, 1)).unwrap();
    assert_eq!(outcome.summary.indexed_images, 1, "EXIF JPEG must decode");
    let rec = &outcome.records[0];
    assert_eq!(rec.width, 120, "width/height swapped by orientation 6");
    assert_eq!(rec.height, 160);
    assert_eq!(rec.exif_dt.as_deref(), Some("2019-05-07 12:34:56"));

    // Expected perceptual data: decode the same JPEG without EXIF, rotate 90 CW.
    let decoded = image::load_from_memory(&plain).unwrap();
    let expected = decoded.rotate90();
    assert_eq!(rec.phash, hash::phash(&expected), "EXIF orientation applied to pHash");
    assert_eq!(rec.rgb16, hash::rgb16(&expected), "EXIF orientation applied to rgb16");

    // The EXIF metadata really parsed (sanity check on the fixture itself).
    let meta = hash::read_exif(&with_exif);
    assert_eq!(meta.orientation, 6);
    assert_eq!(meta.datetime_original.as_deref(), Some("2019-05-07 12:34:56"));
    let raw = hash::read_exif(&plain);
    assert_eq!(raw.orientation, 1);
    assert!(raw.datetime_original.is_none());
}

fn make_match_trees(root: &Path) -> (PathBuf, PathBuf, Vec<u8>) {
    let org = root.join("organized");
    let backlog = root.join("backlog");
    let base = encode_jpeg(&scene_a(160, 120), 90);
    write_file(&org.join("2019/base.jpg"), &base);
    write_file(
        &org.join("2020/other.jpg"),
        &encode_jpeg(&scene_c(160, 120), 90),
    );
    write_file(&backlog.join("exact.jpg"), &base);
    write_file(&backlog.join("nested/exact2.jpg"), &base);
    let small = scene_a(160, 120).resize_exact(112, 84, image::imageops::FilterType::Lanczos3);
    write_file(&backlog.join("near.jpg"), &encode_jpeg(&small, 60));
    write_file(
        &backlog.join("unique.jpg"),
        &encode_jpeg(&scene_d(160, 120), 90),
    );
    // Pre-existing file at the dedupe destination forces collision suffix naming.
    write_file(&backlog.join("_photodedupe/dedupe/exact.jpg"), b"pre-existing");
    (org, backlog, base)
}

#[test]
fn flow_b_dry_run_apply_and_undo_round_trip() {
    let tmp = tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let (org, backlog, base) = make_match_trees(tmp.path());

    let opts = MatchOptions {
        organized: org.clone(),
        backlog: backlog.clone(),
        apply: false,
        out: None,
        workers: 2,
        cache_dir: cache_dir.clone(),
    };
    let report = run_match(&opts).unwrap();
    assert_eq!(report.exact.len(), 2, "two exact backlog copies");
    assert!(report.exact.iter().all(|m| m.organized.path == org.join("2019/base.jpg")));
    assert_eq!(report.near.len(), 1, "resized/recompressed copy is a near match");
    assert_eq!(report.near[0].backlog.path, backlog.join("near.jpg"));
    assert_eq!(report.near[0].organized.path, org.join("2019/base.jpg"));
    assert!(report.near[0].keep_reason.contains("in organised tree"));
    assert!(report.near[0].confidence.hamming <= 4);
    assert!(!report.exact.iter().any(|m| m.backlog.path == backlog.join("unique.jpg")));
    assert!(!report.near.iter().any(|m| m.backlog.path == backlog.join("unique.jpg")));
    assert!(report.applied.is_empty());
    assert!(report.manifest.is_none());
    // dry-run moved nothing
    assert!(backlog.join("exact.jpg").exists());
    assert!(backlog.join("near.jpg").exists());
    assert!(backlog.join("unique.jpg").exists());

    let text = format_match_report(&report);
    assert!(text.contains("Exact matches"));
    assert!(text.contains("Near matches"));
    assert!(text.contains("review needed (P1 UI)"));
    assert!(text.contains("kind") || text.contains("[exact]"));
    assert!(text.contains("[near]"));
    assert!(text.contains("Dry run"));
    // Dry run prints the per-file destination for each would-be exact move, including the
    // collision suffix forced by the pre-existing file at the dedupe destination.
    assert!(text.contains("destination:"), "{text}");
    assert!(text.contains("exact__dup1.jpg"), "{text}");
    assert!(text.contains("nested/exact2.jpg"), "{text}");

    // ---- apply ----
    let opts = MatchOptions {
        apply: true,
        ..opts
    };
    let report = run_match(&opts).unwrap();
    assert_eq!(report.applied.len(), 2);
    let manifest_path = report.manifest.clone().expect("manifest path");
    assert!(manifest_path.exists());
    assert!(manifest_path.ends_with("moves.jsonl"));
    assert!(manifest_path.to_string_lossy().contains("_photodedupe/runs/"));
    let run_dir = manifest_path.parent().unwrap();
    assert!(run_dir.join("summary.txt").exists());

    // exact matches moved (with collision suffix), near & unique untouched
    assert!(!backlog.join("exact.jpg").exists());
    assert!(!backlog.join("nested/exact2.jpg").exists());
    assert!(backlog.join("near.jpg").exists());
    assert!(backlog.join("unique.jpg").exists());
    let dedupe = backlog.join("_photodedupe/dedupe");
    let moved_collision = dedupe.join("exact__dup1.jpg");
    let moved_nested = dedupe.join("nested/exact2.jpg");
    assert!(moved_collision.exists(), "collision suffix should be used");
    assert!(moved_nested.exists());
    assert_eq!(fs::read(&moved_collision).unwrap(), base);
    assert_eq!(fs::read(&moved_nested).unwrap(), base);
    assert_eq!(fs::read(dedupe.join("exact.jpg")).unwrap(), b"pre-existing");

    // manifest content
    let manifest_text = fs::read_to_string(&manifest_path).unwrap();
    let lines: Vec<&str> = manifest_text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 2);
    for line in &lines {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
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
            assert!(v.get(field).is_some(), "manifest missing {field}");
        }
        assert_eq!(v["sha256"], util::sha256_hex(&base));
        assert_eq!(v["matched_against"], util::path_to_string(&org.join("2019/base.jpg")));
    }
    assert!(lines.iter().any(|l| l.contains("exact__dup1.jpg")));

    // ---- undo ----
    let undo = mover::undo(&manifest_path).unwrap();
    assert_eq!(undo.restored.len(), 2);
    assert!(undo.failures.is_empty());
    assert_eq!(fs::read(backlog.join("exact.jpg")).unwrap(), base);
    assert_eq!(fs::read(backlog.join("nested/exact2.jpg")).unwrap(), base);
    assert!(!moved_collision.exists());
    assert!(!moved_nested.exists());
    assert_eq!(fs::read(dedupe.join("exact.jpg")).unwrap(), b"pre-existing");
    let original_hashes: HashMap<_, _> = [
        ("exact.jpg", util::sha256_hex(&fs::read(backlog.join("exact.jpg")).unwrap())),
        (
            "nested/exact2.jpg",
            util::sha256_hex(&fs::read(backlog.join("nested/exact2.jpg")).unwrap()),
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(original_hashes["exact.jpg"], util::sha256_hex(&base));
    assert_eq!(original_hashes["nested/exact2.jpg"], util::sha256_hex(&base));

    // second undo is a no-op
    let before = fs::read(&manifest_path).unwrap();
    let undo2 = mover::undo(&manifest_path).unwrap();
    assert!(undo2.restored.is_empty());
    assert_eq!(undo2.already_undone, 2);
    assert!(undo2.failures.is_empty());
    assert_eq!(fs::read(&manifest_path).unwrap(), before);
}

#[test]
fn flow_b_refuses_overlapping_trees() {
    let tmp = tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let root = tmp.path().join("tree");
    let sub = root.join("sub");
    write_file(
        &sub.join("a.jpg"),
        &encode_jpeg(&scene_a(80, 60), 80),
    );

    for (organized, backlog) in [
        (root.clone(), root.clone()),
        (root.clone(), sub.clone()),
        (sub.clone(), root.clone()),
    ] {
        let err = run_match(&MatchOptions {
            organized,
            backlog,
            apply: false,
            out: None,
            workers: 1,
            cache_dir: cache_dir.clone(),
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("overlap"),
            "expected overlap error, got: {err}"
        );
    }
}
