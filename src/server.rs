//! Small std-only HTTP/1.1 server on 127.0.0.1 for the local review UI.
//! Threaded per connection; token-protected; Range-capable original file serving.

use crate::session::{self, ActionError, ReviewSession};
use crate::thumb;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const REVIEW_HTML: &str = include_str!("../assets/review.html");

pub struct ServerOptions {
    pub session: ReviewSession,
    pub session_path: PathBuf,
    pub cache_dir: PathBuf,
    pub port: u16,
    pub token: String,
}

struct State {
    session: ReviewSession,
    session_path: PathBuf,
    cache_dir: PathBuf,
    token: String,
}

pub struct RunningServer {
    pub port: u16,
    pub token: String,
    pub addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RunningServer {
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.port, self.token)
    }

    /// Stop accepting and wait for the accept loop to exit.
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Block until the server exits (CLI use; killed by signal normally).
    pub fn join(mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

pub fn start_server(opts: ServerOptions) -> Result<RunningServer> {
    let listener = TcpListener::bind(("127.0.0.1", opts.port))
        .with_context(|| format!("cannot bind 127.0.0.1:{}", opts.port))?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let port = addr.port();
    let token = opts.token;
    let state = Arc::new(Mutex::new(State {
        session: opts.session,
        session_path: opts.session_path,
        cache_dir: opts.cache_dir,
        token: token.clone(),
    }));
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_thread = shutdown.clone();
    let handle = thread::spawn(move || {
        while !shutdown_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let state = state.clone();
                    thread::spawn(move || {
                        let _ = handle_connection(stream, state);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Ok(RunningServer {
        port,
        token,
        addr,
        shutdown,
        handle: Some(handle),
    })
}

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query_param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.push((percent_decode(k), percent_decode(v)));
    }
    out
}

fn read_request(stream: &TcpStream) -> io::Result<Request> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty request",
        ));
    }
    let line = line.trim_end_matches(['\r', '\n']);
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h)?;
        if n == 0 {
            break;
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        if headers.len() > 200 {
            break;
        }
    }
    let content_length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > 32 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request body too large",
        ));
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    let (raw_path, query_str) = target.split_once('?').unwrap_or((&target, ""));
    Ok(Request {
        method,
        path: percent_decode(raw_path),
        query: parse_query(query_str),
        headers,
        body,
    })
}

fn request_token(req: &Request) -> Option<String> {
    if let Some(t) = req.header("x-pd-token") {
        return Some(t.to_string());
    }
    if let Some(t) = req.query_param("token") {
        return Some(t.to_string());
    }
    if let Some(auth) = req.header("authorization") {
        for prefix in ["Bearer ", "bearer "] {
            if let Some(rest) = auth.strip_prefix(prefix) {
                return Some(rest.trim().to_string());
            }
        }
    }
    if !req.body.is_empty()
        && let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&req.body)
        && let Some(Value::String(t)) = map.get("token")
    {
        return Some(t.clone());
    }
    None
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "Unknown",
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    extra: &[(&str, String)],
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reason_phrase(status),
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    value: &Value,
    head_only: bool,
) -> io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(stream, status, "application/json", &[], &body, head_only)
}

fn write_error(
    stream: &mut TcpStream,
    status: u16,
    message: &str,
    head_only: bool,
) -> io::Result<()> {
    write_json(stream, status, &json!({"error": message}), head_only)
}

fn content_type_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("jpg") | Some("jpeg") | Some("jpe") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("tif") | Some("tiff") => "image/tiff",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("m4v") => "video/x-m4v",
        Some("3gp") => "video/3gpp",
        Some("avi") => "video/x-msvideo",
        _ => "application/octet-stream",
    }
}

enum ByteRange {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

fn parse_range(header: &str, total: u64) -> ByteRange {
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return ByteRange::Full;
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return ByteRange::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return ByteRange::Full;
    };
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() {
        let Ok(n) = b.parse::<u64>() else {
            return ByteRange::Full;
        };
        if n == 0 || total == 0 {
            return ByteRange::Unsatisfiable;
        }
        let start = total.saturating_sub(n);
        ByteRange::Partial {
            start,
            end: total - 1,
        }
    } else {
        let Ok(start) = a.parse::<u64>() else {
            return ByteRange::Full;
        };
        if start >= total {
            return ByteRange::Unsatisfiable;
        }
        let end = if b.is_empty() {
            total - 1
        } else {
            match b.parse::<u64>() {
                Ok(e) => e.min(total - 1),
                Err(_) => return ByteRange::Full,
            }
        };
        if end < start {
            return ByteRange::Unsatisfiable;
        }
        ByteRange::Partial { start, end }
    }
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<State>>) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));
    let req = match read_request(&stream) {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    let head_only = req.method.eq_ignore_ascii_case("HEAD");
    let method = if head_only {
        "GET"
    } else {
        req.method.as_str()
    };

    let (expected_token, cache_dir) = {
        let st = state.lock().unwrap();
        (st.token.clone(), st.cache_dir.clone())
    };
    let provided = request_token(&req);
    let authed = provided.as_deref() == Some(expected_token.as_str());
    if !authed {
        return write_error(&mut stream, 403, "forbidden: missing or invalid token", head_only);
    }

    match (method, req.path.as_str()) {
        ("GET", "/") => {
            write_response(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                &[("Cache-Control", "no-store".to_string())],
                REVIEW_HTML.as_bytes(),
                head_only,
            )
        }
        ("GET", "/api/session") => {
            let body = {
                let st = state.lock().unwrap();
                serde_json::to_value(&st.session).unwrap_or_else(|_| json!({}))
            };
            write_json(&mut stream, 200, &body, head_only)
        }
        ("GET", p) if p.starts_with("/thumb/") => {
            let id = p.trim_start_matches("/thumb/");
            handle_thumb(&mut stream, &state, &cache_dir, id, head_only)
        }
        ("GET", p) if p.starts_with("/file/") => {
            let id = p.trim_start_matches("/file/");
            handle_file(&mut stream, &state, &req, id, head_only)
        }
        ("POST", p) if p.starts_with("/api/group/") && p.ends_with("/resolve") => {
            let id = p
                .strip_prefix("/api/group/")
                .and_then(|s| s.strip_suffix("/resolve"))
                .unwrap_or("");
            let keep = match parse_keep(&req.body) {
                Ok(k) => k,
                Err(msg) => return write_error(&mut stream, 400, &msg, false),
            };
            let (result, save_result) = {
                let mut st = state.lock().unwrap();
                let cache_dir = st.cache_dir.clone();
                let res = session::resolve_group(&mut st.session, &cache_dir, id, &keep);
                let save = if res.is_ok() {
                    session::save_session(&st.session, &st.session_path)
                } else {
                    Ok(())
                };
                (res, save)
            };
            finish_action(&mut stream, result, save_result)
        }
        ("POST", p) if p.starts_with("/api/group/") && p.ends_with("/skip") => {
            let id = p
                .strip_prefix("/api/group/")
                .and_then(|s| s.strip_suffix("/skip"))
                .unwrap_or("");
            let (result, save_result) = {
                let mut st = state.lock().unwrap();
                let res = session::skip_group(&mut st.session, id);
                let save = if res.is_ok() {
                    session::save_session(&st.session, &st.session_path)
                } else {
                    Ok(())
                };
                (res, save)
            };
            finish_action(&mut stream, result, save_result)
        }
        ("POST", "/api/exact/bulk") => {
            let (result, save_result) = {
                let mut st = state.lock().unwrap();
                let cache_dir = st.cache_dir.clone();
                let res = session::bulk_exact(&mut st.session, &cache_dir);
                let save = if res.is_ok() {
                    session::save_session(&st.session, &st.session_path)
                } else {
                    Ok(())
                };
                (res, save)
            };
            finish_action(&mut stream, result, save_result)
        }
        ("POST", "/api/undo") => {
            let (result, save_result) = {
                let mut st = state.lock().unwrap();
                let res = session::undo_last(&mut st.session);
                let save = if res.is_ok() {
                    session::save_session(&st.session, &st.session_path)
                } else {
                    Ok(())
                };
                (res, save)
            };
            finish_action(&mut stream, result, save_result)
        }
        _ => write_error(&mut stream, 404, "not found", head_only),
    }
}

fn parse_keep(body: &[u8]) -> std::result::Result<Vec<String>, String> {
    if body.is_empty() {
        return Err("missing JSON body".to_string());
    }
    let value: Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid JSON body: {e}"))?;
    let Some(keep) = value.get("keep") else {
        return Err("body must contain a \"keep\" array".to_string());
    };
    let Some(arr) = keep.as_array() else {
        return Err("\"keep\" must be an array of record ids".to_string());
    };
    let mut out = Vec::new();
    for item in arr {
        match item.as_str() {
            Some(s) => out.push(s.to_string()),
            None => return Err("\"keep\" entries must be strings".to_string()),
        }
    }
    Ok(out)
}

fn finish_action(
    stream: &mut TcpStream,
    result: std::result::Result<Value, ActionError>,
    save_result: Result<()>,
) -> io::Result<()> {
    match (result, save_result) {
        (Ok(value), Ok(())) => write_json(stream, 200, &value, false),
        (Ok(_), Err(e)) => write_error(stream, 500, &format!("cannot save session: {e:#}"), false),
        (Err(e), _) => {
            let status = match &e {
                ActionError::NotFound(_) => 404,
                ActionError::BadRequest(_) => 400,
                ActionError::Conflict(_) => 409,
                ActionError::Internal(_) => 500,
            };
            write_error(stream, status, &e.to_string(), false)
        }
    }
}

fn handle_thumb(
    stream: &mut TcpStream,
    state: &Arc<Mutex<State>>,
    cache_dir: &Path,
    id: &str,
    head_only: bool,
) -> io::Result<()> {
    let rec = {
        let st = state.lock().unwrap();
        session::find_record(&st.session, id)
    };
    let Some(rec) = rec else {
        return write_error(stream, 404, "record not found", head_only);
    };
    match thumb::get_or_create_thumb(cache_dir, &rec) {
        Ok(bytes) => write_response(
            stream,
            200,
            "image/jpeg",
            &[("Cache-Control", "private, max-age=3600".to_string())],
            &bytes,
            head_only,
        ),
        Err(e) => write_error(stream, 404, &format!("thumbnail unavailable: {e:#}"), head_only),
    }
}

fn handle_file(
    stream: &mut TcpStream,
    state: &Arc<Mutex<State>>,
    req: &Request,
    id: &str,
    head_only: bool,
) -> io::Result<()> {
    let rec = {
        let st = state.lock().unwrap();
        session::find_record(&st.session, id)
    };
    let Some(rec) = rec else {
        return write_error(stream, 404, "record not found", head_only);
    };
    let path = PathBuf::from(&rec.path);
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return write_error(stream, 404, "file not found", head_only),
    };
    let total = file.metadata()?.len();
    let ctype = content_type_for(&path);
    let range_header = req.header("range");

    let (status, start, len, content_range) = match range_header {
        Some(h) => match parse_range(h, total) {
            ByteRange::Full => (200, 0, total, None),
            ByteRange::Partial { start, end } => (
                206,
                start,
                end - start + 1,
                Some(format!("bytes {start}-{end}/{total}")),
            ),
            ByteRange::Unsatisfiable => {
                let head = format!(
                    "HTTP/1.1 416 {}\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    reason_phrase(416)
                );
                stream.write_all(head.as_bytes())?;
                return stream.flush();
            }
        },
        None => (200, 0, total, None),
    };

    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nConnection: close\r\n",
        reason_phrase(status)
    );
    if let Some(cr) = &content_range {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !head_only && len > 0 {
        file.seek(SeekFrom::Start(start))?;
        let mut limited = file.take(len);
        io::copy(&mut limited, stream)?;
    }
    stream.flush()
}
