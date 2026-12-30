mod common;

use common::*;
use photodedupe::server::{ServerOptions, RunningServer, start_server};
use photodedupe::session;
use photodedupe::util;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("invalid json ({}): {e}", String::from_utf8_lossy(&self.body)))
    }
}

fn http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Resp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if method == "POST" {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response header terminator");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect();
    Resp {
        status,
        headers,
        body,
    }
}

fn start(prepared: session::PreparedSession, cache_dir: &Path) -> (RunningServer, String) {
    let token = session::make_token();
    let server = start_server(ServerOptions {
        session: prepared.session,
        session_path: prepared.session_path,
        cache_dir: cache_dir.to_path_buf(),
        port: 0,
        token: token.clone(),
    })
    .unwrap();
    (server, token)
}

fn find_group<'a>(session_json: &'a Value, kind: &str) -> &'a Value {
    session_json["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["kind"] == kind)
        .unwrap_or_else(|| panic!("no group of kind {kind}"))
}

fn record_by_path<'a>(group: &'a Value, suffix: &str) -> &'a Value {
    group["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"].as_str().unwrap_or("").ends_with(suffix))
        .unwrap_or_else(|| panic!("no record ending with {suffix}"))
}

fn make_basic_tree(root: &Path) -> Vec<u8> {
    let base = encode_jpeg(&scene_a(160, 120), 90);
    write_file(&root.join("a.jpg"), &base);
    write_file(&root.join("a.MOV"), b"fake live photo movie");
    write_file(&root.join("copy.jpg"), &base);
    let small = scene_a(160, 120).resize_exact(112, 84, image::imageops::FilterType::Lanczos3);
    write_file(&root.join("near.jpg"), &encode_jpeg(&small, 60));
    write_file(
        &root.join("unrelated.jpg"),
        &encode_jpeg(&scene_b(160, 120), 90),
    );
    base
}

#[test]
fn review_server_auth_session_thumbs_and_range() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    let base = make_basic_tree(&root);

    let prepared = session::prepare_flow_a(std::slice::from_ref(&root), None, 1, &cache_dir).unwrap();
    assert!(!prepared.resumed);
    assert!(prepared.preflight.contains("files seen"));
    let (server, token) = start(prepared, &cache_dir);
    assert_eq!(server.addr.ip().to_string(), "127.0.0.1");
    assert_ne!(server.port, 0);
    let port = server.port;

    // GET / requires the token.
    let r = http(port, "GET", "/", &[], b"");
    assert_eq!(r.status, 403, "GET / without token must be forbidden");
    let r = http(port, "GET", "/?token=deadbeef", &[], b"");
    assert_eq!(r.status, 403);
    let r = http(port, "GET", &format!("/?token={token}"), &[], b"");
    assert_eq!(r.status, 200);
    assert!(r.header("content-type").unwrap().contains("text/html"));
    let html = String::from_utf8_lossy(&r.body);
    assert!(html.contains("photodedupe"));
    assert!(html.contains("Bulk apply exact suggestions"));

    // /api/session requires token too.
    let r = http(port, "GET", "/api/session", &[], b"");
    assert_eq!(r.status, 403);
    let r = http(
        port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token.as_str())],
        b"",
    );
    assert_eq!(r.status, 200);
    let session_json = r.json();
    assert_eq!(session_json["flow"], "review");

    let exact = find_group(&session_json, "exact");
    assert_eq!(exact["state"], "open");
    assert_eq!(exact["records"].as_array().unwrap().len(), 2);
    let near = find_group(&session_json, "near");
    assert!(near["records"].as_array().unwrap().len() >= 2);

    // Record shape and keep suggestion.
    let a_rec = record_by_path(exact, "a.jpg");
    for field in [
        "id",
        "path",
        "size",
        "width",
        "height",
        "keep_suggested",
        "keep_reason",
        "badges",
        "thumb_url",
        "full_url",
        "destination",
        "role",
        "exif_dt",
    ] {
        assert!(a_rec.get(field).is_some(), "record missing {field}");
    }
    assert_eq!(a_rec["keep_suggested"], true);
    assert!(a_rec["keep_reason"].as_str().unwrap().contains("tie-break") || !a_rec["keep_reason"].as_str().unwrap().is_empty());
    assert!(a_rec["destination"].as_str().is_some_and(|d| Path::new(d).is_absolute()));
    let expected_dedupe_root = root.join("_photodedupe").join("dedupe");
    assert_eq!(
        exact["dedupe_root"].as_str().unwrap(),
        expected_dedupe_root.to_string_lossy().as_ref()
    );
    assert!(html.contains("Tick the photos to keep · click a photo to zoom"));
    assert!(html.contains("Dedupe folder:"));
    assert!(html.contains("No EXIF date"));
    assert!(html.contains("role=\"dialog\""));
    assert!(html.contains("→ "));
    assert!(!html.contains("Keep more than one"), "multi-keep mode is gone");
    assert!(!html.contains("multiModes"), "multiModes is gone");
    assert_eq!(a_rec["width"], 160);
    assert_eq!(a_rec["height"], 120);
    assert_eq!(a_rec["size"], base.len() as u64);
    assert!(
        a_rec["badges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b.as_str().unwrap().contains(".MOV")),
        "companion badge expected on a.jpg"
    );
    let suggested_count = exact["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["keep_suggested"] == true)
        .count();
    assert_eq!(suggested_count, 1);

    // Thumbnail: valid JPEG and cached on disk.
    let id = a_rec["id"].as_str().unwrap();
    let thumb_path = format!("/thumb/{id}?token={token}");
    let r = http(port, "GET", &thumb_path, &[], b"");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("image/jpeg"));
    assert!(r.body.len() > 2);
    assert_eq!(&r.body[..2], &[0xff, 0xd8], "JPEG magic bytes");
    let thumbs_dir = cache_dir.join("thumbs");
    let cached: Vec<PathBuf> = fs::read_dir(&thumbs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    assert!(!cached.is_empty(), "thumbnail must be cached under <cache>/thumbs");
    assert!(cached.iter().any(|p| p.extension().and_then(|e| e.to_str()) == Some("jpg")));
    let r2 = http(port, "GET", &thumb_path, &[], b"");
    assert_eq!(r2.status, 200);
    assert_eq!(r2.body, r.body);

    // Original file: plain 200 and Range 206.
    let file_path = format!("/file/{id}?token={token}");
    let r = http(port, "GET", &file_path, &[], b"");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(r.body, base);
    assert_eq!(
        r.header("content-length").unwrap().parse::<usize>().unwrap(),
        base.len()
    );
    assert_eq!(r.header("content-type"), Some("image/jpeg"));

    let r = http(
        port,
        "GET",
        &file_path,
        &[("Range", "bytes=0-99")],
        b"",
    );
    assert_eq!(r.status, 206);
    assert_eq!(r.body.len(), 100);
    assert_eq!(&r.body[..], &base[..100]);
    assert_eq!(
        r.header("content-range"),
        Some(format!("bytes 0-99/{}", base.len()).as_str())
    );
    assert_eq!(r.header("content-length"), Some("100"));

    let r = http(
        port,
        "GET",
        &file_path,
        &[("Range", "bytes=100-")],
        b"",
    );
    assert_eq!(r.status, 206);
    assert_eq!(r.body.len(), base.len() - 100);
    assert_eq!(&r.body[..], &base[100..]);

    server.shutdown();
}

#[test]
fn review_resolve_undo_round_trip_and_auth() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    let base = make_basic_tree(&root);
    let dedupe_root = root.join("_photodedupe/dedupe");

    let prepared = session::prepare_flow_a(std::slice::from_ref(&root), None, 1, &cache_dir).unwrap();
    let (server, token) = start(prepared, &cache_dir);
    let port = server.port;

    let sess = http(
        port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token.as_str())],
        b"",
    )
    .json();
    let exact = find_group(&sess, "exact");
    let group_id = exact["id"].as_str().unwrap().to_string();
    let keep_id = record_by_path(exact, "a.jpg")["id"].as_str().unwrap().to_string();

    // Bad token: 403 and nothing moved.
    let body = serde_json::json!({"keep": [keep_id]}).to_string();
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/resolve"),
        &[("X-PD-Token", "wrong")],
        body.as_bytes(),
    );
    assert_eq!(r.status, 403);
    assert!(root.join("copy.jpg").exists(), "no file may move on 403");

    // Empty keep: 400 and nothing moved.
    let empty = serde_json::json!({"keep": []}).to_string();
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/resolve"),
        &[("X-PD-Token", token.as_str())],
        empty.as_bytes(),
    );
    assert_eq!(r.status, 400);
    assert!(root.join("copy.jpg").exists());

    // Valid resolve: keep a.jpg, move copy.jpg to dedupe root preserving tree.
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/resolve"),
        &[("X-PD-Token", token.as_str())],
        body.as_bytes(),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let resolved = r.json();
    assert_eq!(resolved["moved_files"], 1);
    assert_eq!(resolved["group"]["state"], "resolved");
    assert!(root.join("a.jpg").exists(), "kept file stays");
    assert!(!root.join("copy.jpg").exists(), "duplicate moved away");
    let moved = dedupe_root.join("copy.jpg");
    assert!(moved.exists(), "tree-preserving dedupe path expected at {}", moved.display());
    assert_eq!(fs::read(&moved).unwrap(), base);
    let manifest = resolved["manifest"].as_str().unwrap().to_string();
    assert!(Path::new(&manifest).exists(), "run manifest written");
    assert!(manifest.contains("_photodedupe/runs/"));
    assert_eq!(
        resolved["undo_command"].as_str().unwrap(),
        format!("photodedupe undo {}", util::shell_quote(&manifest))
    );
    let manifest_text = fs::read_to_string(&manifest).unwrap();
    assert!(manifest_text.lines().any(|l| l.contains("copy.jpg")));

    // Undo restores byte-identically.
    let r = http(
        port,
        "POST",
        "/api/undo",
        &[("X-PD-Token", token.as_str())],
        b"",
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let undo = r.json();
    assert_eq!(undo["restored_count"], 1);
    assert_eq!(undo["failures"].as_array().unwrap().len(), 0);
    assert!(root.join("copy.jpg").exists());
    assert_eq!(fs::read(root.join("copy.jpg")).unwrap(), base);
    assert!(!moved.exists());
    assert_eq!(undo["groups"][0]["state"], "open");

    // Second undo is a no-op.
    let r = http(
        port,
        "POST",
        "/api/undo",
        &[("X-PD-Token", token.as_str())],
        b"",
    );
    assert_eq!(r.status, 200);
    let undo2 = r.json();
    assert_eq!(undo2["restored_count"], 0);
    assert!(undo2["failures"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(root.join("copy.jpg")).unwrap(), base);
    assert!(root.join("a.jpg").exists());

    // Skip via JSON body token (no auth header).
    let skip_body = serde_json::json!({"token": token}).to_string();
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/skip"),
        &[],
        skip_body.as_bytes(),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["group"]["state"], "skipped");

    server.shutdown();
}

#[test]
fn review_session_resumes_after_restart() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    make_basic_tree(&root);

    let prepared = session::prepare_flow_a(std::slice::from_ref(&root), None, 1, &cache_dir).unwrap();
    let session_file = prepared.session_path.clone();
    assert!(session_file.exists(), "session json persisted under cache dir");
    assert!(
        session_file
            .to_string_lossy()
            .contains("reviews"),
        "session lives under <cache>/reviews"
    );
    let (server, token) = start(prepared, &cache_dir);
    let port = server.port;
    let sess = http(
        port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token.as_str())],
        b"",
    )
    .json();
    let exact = find_group(&sess, "exact");
    let group_id = exact["id"].as_str().unwrap().to_string();
    let keep_id = record_by_path(exact, "a.jpg")["id"].as_str().unwrap().to_string();
    let body = serde_json::json!({"keep": [keep_id]}).to_string();
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/resolve"),
        &[("X-PD-Token", token.as_str())],
        body.as_bytes(),
    );
    assert_eq!(r.status, 200);
    server.shutdown();

    // Restart the same review: the resolved group stays resolved.
    let prepared2 = session::prepare_flow_a(std::slice::from_ref(&root), None, 1, &cache_dir).unwrap();
    assert!(prepared2.resumed, "same roots resume the same session");
    let g = prepared2
        .session
        .groups
        .iter()
        .find(|g| g.id == group_id)
        .expect("group persisted");
    assert_eq!(g.state, "resolved");
    let (server2, token2) = start(prepared2, &cache_dir);
    let sess2 = http(
        server2.port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token2.as_str())],
        b"",
    )
    .json();
    assert_eq!(find_group(&sess2, "exact")["state"], "resolved");
    server2.shutdown();
}

#[test]
fn review_multi_root_dedupe_path_includes_root_basename() {
    let tmp = tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let root_one = tmp.path().join("root_one");
    let root_two = tmp.path().join("root_two");
    let bytes = encode_jpeg(&scene_c(140, 100), 85);
    write_file(&root_one.join("a.jpg"), &bytes);
    write_file(&root_two.join("sub/dup.jpg"), &bytes);

    let prepared =
        session::prepare_flow_a(&[root_one.clone(), root_two.clone()], None, 1, &cache_dir)
            .unwrap();
    assert_eq!(prepared.session.roots.len(), 2);
    assert_eq!(
        PathBuf::from(&prepared.session.dedupe_root),
        root_one.join("_photodedupe/dedupe")
    );
    let (server, token) = start(prepared, &cache_dir);
    let port = server.port;

    let sess = http(
        port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token.as_str())],
        b"",
    )
    .json();
    let exact = find_group(&sess, "exact");
    assert_eq!(exact["records"].as_array().unwrap().len(), 2);
    let group_id = exact["id"].as_str().unwrap().to_string();
    let keep_id = record_by_path(exact, "root_one/a.jpg")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let body = serde_json::json!({"keep": [keep_id]}).to_string();
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/resolve"),
        &[("X-PD-Token", token.as_str())],
        body.as_bytes(),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(root_one.join("a.jpg").exists());
    assert!(!root_two.join("sub/dup.jpg").exists());
    let moved = root_one
        .join("_photodedupe/dedupe/root_two/sub/dup.jpg");
    assert!(
        moved.exists(),
        "multi-root dedupe path must include root basename; expected {}",
        moved.display()
    );
    assert_eq!(fs::read(&moved).unwrap(), bytes);
    server.shutdown();
}

#[test]
fn review_bulk_exact_moves_several_groups_and_undoes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    let a = encode_jpeg(&scene_a(150, 110), 90);
    let b = encode_jpeg(&scene_b(150, 110), 90);
    write_file(&root.join("a1.jpg"), &a);
    write_file(&root.join("a2.jpg"), &a);
    write_file(&root.join("b1.jpg"), &b);
    write_file(&root.join("b2.jpg"), &b);

    let prepared = session::prepare_flow_a(std::slice::from_ref(&root), None, 1, &cache_dir).unwrap();
    let (server, token) = start(prepared, &cache_dir);
    let port = server.port;
    let sess = http(
        port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token.as_str())],
        b"",
    )
    .json();
    let exact_groups: Vec<&Value> = sess["groups"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["kind"] == "exact")
        .collect();
    assert_eq!(exact_groups.len(), 2);

    // Bulk apply with bad token is refused and moves nothing.
    let r = http(
        port,
        "POST",
        "/api/exact/bulk",
        &[("X-PD-Token", "nope")],
        b"",
    );
    assert_eq!(r.status, 403);
    assert!(root.join("a2.jpg").exists() && root.join("b2.jpg").exists());

    let r = http(
        port,
        "POST",
        "/api/exact/bulk",
        &[("X-PD-Token", token.as_str())],
        b"",
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let out = r.json();
    assert_eq!(out["moved_files"], 2);
    assert_eq!(out["groups_resolved"].as_array().unwrap().len(), 2);
    assert_eq!(out["counts"]["moved_files"], 2);
    assert_eq!(out["counts"]["groups"], 2);
    assert!(root.join("a1.jpg").exists() && root.join("b1.jpg").exists());
    assert!(!root.join("a2.jpg").exists() && !root.join("b2.jpg").exists());
    let dedupe = root.join("_photodedupe/dedupe");
    assert!(dedupe.join("a2.jpg").exists());
    assert!(dedupe.join("b2.jpg").exists());
    assert_eq!(fs::read(dedupe.join("a2.jpg")).unwrap(), a);
    assert_eq!(fs::read(dedupe.join("b2.jpg")).unwrap(), b);
    let manifest = out["manifest"].as_str().unwrap().to_string();
    assert_eq!(
        out["undo_command"].as_str().unwrap(),
        format!("photodedupe undo {}", util::shell_quote(&manifest))
    );
    let lines: Vec<String> = fs::read_to_string(&manifest)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|s| s.to_string())
        .collect();
    assert_eq!(lines.len(), 2, "one manifest with both moves");

    let r = http(
        port,
        "POST",
        "/api/undo",
        &[("X-PD-Token", token.as_str())],
        b"",
    );
    assert_eq!(r.status, 200);
    let undo = r.json();
    assert_eq!(undo["restored_count"], 2);
    assert!(root.join("a2.jpg").exists() && root.join("b2.jpg").exists());
    assert_eq!(fs::read(root.join("a2.jpg")).unwrap(), a);
    assert_eq!(fs::read(root.join("b2.jpg")).unwrap(), b);
    assert!(!dedupe.join("a2.jpg").exists());
    assert!(!dedupe.join("b2.jpg").exists());
    server.shutdown();
}

#[test]
fn flow_b_ui_lists_near_matches_and_resolves_backlog_copy() {
    let tmp = tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    let org = tmp.path().join("organized");
    let backlog = tmp.path().join("backlog");
    let base = encode_jpeg(&scene_a(160, 120), 90);
    write_file(&org.join("2019/base.jpg"), &base);
    let small = scene_a(160, 120).resize_exact(112, 84, image::imageops::FilterType::Lanczos3);
    let near_bytes = encode_jpeg(&small, 60);
    write_file(&backlog.join("near.jpg"), &near_bytes);

    let prepared =
        session::prepare_flow_b(&org, &backlog, None, 1, &cache_dir).unwrap();
    assert!(!prepared.resumed);
    let (server, token) = start(prepared, &cache_dir);
    let port = server.port;
    let sess = http(
        port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token.as_str())],
        b"",
    )
    .json();
    assert_eq!(sess["flow"], "match");
    let groups = sess["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let g = &groups[0];
    assert_eq!(g["kind"], "flowb_near");
    let recs = g["records"].as_array().unwrap();
    assert_eq!(recs.len(), 2);
    // organised copy left, backlog copy right
    assert!(recs[0]["path"].as_str().unwrap().ends_with("organized/2019/base.jpg"));
    assert!(recs[1]["path"].as_str().unwrap().ends_with("backlog/near.jpg"));
    assert_eq!(recs[0]["keep_suggested"], true);
    assert_eq!(recs[1]["keep_suggested"], false);
    assert_eq!(recs[0]["role"], "organised");
    assert_eq!(recs[1]["role"], "backlog");
    assert!(recs[0].get("exif_dt").is_some());
    assert!(recs[1].get("exif_dt").is_some());
    let dedupe_root = backlog.join("_photodedupe/dedupe");
    assert_eq!(
        recs[1]["destination"].as_str().unwrap(),
        dedupe_root.join("near.jpg").to_string_lossy().as_ref()
    );
    assert_eq!(g["dedupe_root"].as_str().unwrap(), dedupe_root.to_string_lossy().as_ref());

    let group_id = g["id"].as_str().unwrap().to_string();
    let keep_id = recs[0]["id"].as_str().unwrap().to_string();
    let body = serde_json::json!({"keep": [keep_id]}).to_string();
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/resolve"),
        &[("X-PD-Token", token.as_str())],
        body.as_bytes(),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(org.join("2019/base.jpg").exists());
    assert!(!backlog.join("near.jpg").exists());
    let moved = backlog.join("_photodedupe/dedupe/near.jpg");
    assert!(moved.exists(), "backlog copy should move to dedupe root");
    assert_eq!(fs::read(&moved).unwrap(), near_bytes);

    let r = http(
        port,
        "POST",
        "/api/undo",
        &[("X-PD-Token", token.as_str())],
        b"",
    );
    assert_eq!(r.status, 200);
    assert!(backlog.join("near.jpg").exists());
    assert_eq!(fs::read(backlog.join("near.jpg")).unwrap(), near_bytes);
    server.shutdown();
}

#[test]
fn review_destinations_collision_suffix_single_keep_and_preflight() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    let base = encode_jpeg(&scene_a(150, 110), 90);
    write_file(&root.join("sub/a.jpg"), &base);
    write_file(&root.join("sub/copy.jpg"), &base);
    let dedupe_root = root.join("_photodedupe/dedupe");
    // A pre-existing destination forces a __dup1 suffix, exactly as the mover will choose.
    write_file(&dedupe_root.join("sub/copy.jpg"), b"existing");
    let dedupe_s = dedupe_root.to_string_lossy().to_string();

    let prepared =
        session::prepare_flow_a(std::slice::from_ref(&root), None, 1, &cache_dir).unwrap();
    assert!(
        prepared.preflight.contains(&dedupe_s),
        "preflight must show the dedupe root in use: {}",
        prepared.preflight
    );
    assert!(
        prepared.preflight.contains("Example destination"),
        "preflight must show an example destination: {}",
        prepared.preflight
    );
    let (server, token) = start(prepared, &cache_dir);
    let port = server.port;
    let sess = http(
        port,
        "GET",
        "/api/session",
        &[("X-PD-Token", token.as_str())],
        b"",
    )
    .json();
    let exact = find_group(&sess, "exact");
    assert_eq!(exact["dedupe_root"].as_str().unwrap(), dedupe_s);
    let copy_rec = record_by_path(exact, "copy.jpg");
    let a_rec = record_by_path(exact, "a.jpg");
    let copy_dest = PathBuf::from(copy_rec["destination"].as_str().unwrap());
    assert_eq!(copy_dest, dedupe_root.join("sub/copy__dup1.jpg"));
    let a_dest = PathBuf::from(a_rec["destination"].as_str().unwrap());
    assert_eq!(a_dest, dedupe_root.join("sub/a.jpg"));

    // Single-select: choose copy.jpg as the sole keep (not the suggested a.jpg).
    let group_id = exact["id"].as_str().unwrap().to_string();
    let keep_id = copy_rec["id"].as_str().unwrap().to_string();
    let body = serde_json::json!({"keep": [keep_id]}).to_string();
    let r = http(
        port,
        "POST",
        &format!("/api/group/{group_id}/resolve"),
        &[("X-PD-Token", token.as_str())],
        body.as_bytes(),
    );
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let resolved = r.json();
    let manifest = resolved["manifest"].as_str().unwrap().to_string();
    assert_eq!(
        resolved["undo_command"].as_str().unwrap(),
        format!("photodedupe undo {}", util::shell_quote(&manifest))
    );
    assert_eq!(resolved["moved_files"], 1);
    // a.jpg moved to the destination the session advertised.
    assert!(a_dest.exists(), "a.jpg should land at {}", a_dest.display());
    assert!(!root.join("sub/a.jpg").exists());
    assert!(root.join("sub/copy.jpg").exists(), "newly selected keep stays");
    assert_eq!(resolved["moved"][0]["dst"], a_dest.to_string_lossy().as_ref());
    assert_eq!(fs::read(&a_dest).unwrap(), base);
    // The pre-existing collision file is untouched; the copy keep was not moved.
    assert_eq!(
        fs::read(dedupe_root.join("sub/copy.jpg")).unwrap(),
        b"existing"
    );
    assert!(!copy_dest.exists());

    // Undo by the exact command's manifest restores a.jpg.
    let r = http(
        port,
        "POST",
        "/api/undo",
        &[("X-PD-Token", token.as_str())],
        b"",
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["restored_count"], 1);
    assert!(root.join("sub/a.jpg").exists());
    server.shutdown();
}

#[test]
fn review_session_exposes_exif_dt_and_flow_b_roles() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("photos");
    let cache_dir = tmp.path().join("cache");
    let plain = encode_jpeg(&scene_a(160, 120), 90);
    let with_exif = add_exif(&plain, 6, "2019:05:07 12:34:56");
    write_file(&root.join("with_exif.jpg"), &with_exif);
    write_file(&root.join("copy.jpg"), &with_exif);

    let prepared =
        session::prepare_flow_a(std::slice::from_ref(&root), None, 1, &cache_dir).unwrap();
    let rec = prepared
        .session
        .groups
        .iter()
        .flat_map(|g| g.records.iter())
        .find(|r| r.path.ends_with("with_exif.jpg"))
        .expect("record present");
    assert_eq!(rec.exif_dt.as_deref(), Some("2019-05-07 12:34:56"));
    assert_eq!(rec.role, "", "Flow A records have no Flow B role");
}

#[test]
fn cli_match_ui_with_apply_is_refused_politely() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let org = root.join("org");
    let backlog = root.join("backlog");
    fs::create_dir_all(&org).unwrap();
    fs::create_dir_all(&backlog).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_photodedupe"))
        .args([
            "--cache-dir",
            root.join("cache").to_str().unwrap(),
            "match",
            "--organized",
            org.to_str().unwrap(),
            "--backlog",
            backlog.to_str().unwrap(),
            "--ui",
            "--apply",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--ui"), "{stderr}");
    assert!(stderr.contains("--apply"), "{stderr}");
}
