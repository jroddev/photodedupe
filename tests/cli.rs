mod common;

use common::*;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_photodedupe")
}

fn run(args: &[&str], envs: &[(&str, &str)]) -> (bool, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("failed to run photodedupe");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn find_manifest(backlog: &Path) -> std::path::PathBuf {
    let runs = backlog.join("_photodedupe/dedupe/_photodedupe/runs");
    let mut found = Vec::new();
    for entry in fs::read_dir(&runs).unwrap() {
        let p = entry.unwrap().path().join("moves.jsonl");
        if p.exists() {
            found.push(p);
        }
    }
    assert_eq!(found.len(), 1, "expected exactly one run manifest");
    found.pop().unwrap()
}

#[test]
fn cli_scan_match_apply_undo_smoke() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let cache_dir = root.join("cache");
    let cache_s = cache_dir.to_string_lossy().into_owned();

    // --- scan (cache via env var) ---
    let photos = root.join("photos");
    let base = encode_jpeg(&scene_a(128, 96), 90);
    write_file(&photos.join("a.jpg"), &base);
    write_file(&photos.join("copy.jpg"), &base);
    write_file(
        &photos.join("near.jpg"),
        &encode_jpeg(
            &scene_a(128, 96).resize_exact(96, 72, image::imageops::FilterType::Lanczos3),
            65,
        ),
    );
    write_file(&photos.join("bad.jpg"), b"corrupt");
    write_file(&photos.join("raw.NEF"), b"raw");
    let (ok, out, err) = run(
        &["scan", photos.to_str().unwrap()],
        &[("PHOTODEDUPE_CACHE_DIR", cache_s.as_str())],
    );
    assert!(ok, "scan failed: {err}");
    assert!(out.contains("files seen"), "{out}");
    assert!(out.contains("unique images"), "{out}");
    assert!(out.contains("exact groups:      1"), "{out}");
    assert!(out.contains("near groups:       1"), "{out}");
    assert!(out.contains("corrupt: 1"), "{out}");
    assert!(out.contains("raw: 1"), "{out}");
    assert!(cache_dir.join("photodedupe.db").exists());

    // --- match dry-run (default) ---
    let org = root.join("organized");
    let backlog = root.join("backlog");
    write_file(&org.join("2019/base.jpg"), &base);
    let near_bytes = encode_jpeg(
        &scene_a(128, 96).resize_exact(96, 72, image::imageops::FilterType::Lanczos3),
        65,
    );
    write_file(&backlog.join("exact_copy.jpg"), &base);
    write_file(&backlog.join("near_copy.jpg"), &near_bytes);
    write_file(
        &backlog.join("unrelated.jpg"),
        &encode_jpeg(&scene_b(128, 96), 90),
    );

    let args_dry = [
        "--cache-dir",
        cache_s.as_str(),
        "match",
        "--organized",
        org.to_str().unwrap(),
        "--backlog",
        backlog.to_str().unwrap(),
    ];
    let (ok, out, err) = run(&args_dry, &[]);
    assert!(ok, "match dry-run failed: {err}");
    assert!(out.contains("Exact matches"), "{out}");
    assert!(out.contains("Near matches"), "{out}");
    assert!(out.contains("review needed (P1 UI)"), "{out}");
    assert!(out.contains("[exact]"), "{out}");
    assert!(out.contains("[near]"), "{out}");
    assert!(out.contains("Dry run"), "{out}");
    assert!(out.contains("destination:"), "{out}");
    assert!(
        out.contains("_photodedupe/dedupe/exact_copy.jpg"),
        "dry-run should show where the exact copy would move: {out}"
    );
    assert!(backlog.join("exact_copy.jpg").exists(), "dry-run must not move");
    assert!(backlog.join("near_copy.jpg").exists());

    // --- match --apply ---
    let mut args_apply = args_dry.to_vec();
    args_apply.push("--apply");
    let (ok, out, err) = run(&args_apply, &[]);
    assert!(ok, "match apply failed: {err}");
    assert!(out.contains("Applied: moved 1 exact duplicate"), "{out}");
    assert!(!backlog.join("exact_copy.jpg").exists());

    let manifest = find_manifest(&backlog);
    let moved = backlog.join("_photodedupe/dedupe/exact_copy.jpg");
    assert!(moved.exists());
    assert_eq!(fs::read(&moved).unwrap(), base);
    // near match never moved
    assert!(backlog.join("near_copy.jpg").exists());
    assert_eq!(fs::read(backlog.join("near_copy.jpg")).unwrap(), near_bytes);

    // --- undo ---
    let (ok, out, err) = run(&["undo", manifest.to_str().unwrap()], &[]);
    assert!(ok, "undo failed: {err}");
    assert!(out.contains("Restored 1 file"), "{out}");
    assert!(!moved.exists());
    assert_eq!(fs::read(backlog.join("exact_copy.jpg")).unwrap(), base);
    assert_eq!(fs::read(backlog.join("near_copy.jpg")).unwrap(), near_bytes);

    // second undo is a no-op
    let (ok, out, err) = run(&["undo", manifest.to_str().unwrap()], &[]);
    assert!(ok, "second undo failed: {err}");
    assert!(out.contains("Nothing to undo"), "{out}");
}

#[test]
fn cli_overlap_is_refused_with_nonzero_exit() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let cache = root.join("cache");
    let dir = root.join("tree");
    write_file(
        &dir.join("a.jpg"),
        &encode_jpeg(&scene_a(80, 60), 80),
    );
    let (ok, _out, err) = run(
        &[
            "--cache-dir",
            cache.to_str().unwrap(),
            "match",
            "--organized",
            dir.to_str().unwrap(),
            "--backlog",
            dir.to_str().unwrap(),
        ],
        &[],
    );
    assert!(!ok);
    assert!(err.contains("overlap"), "{err}");
}
