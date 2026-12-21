// `#[path = "mock_s3.rs"] mod mock` means every consumer test file
// sees the full surface, so items each individual test doesn't call
// show up as dead code. This whole module is test support — the
// unused-in-this-build pieces are used by siblings.
#![allow(dead_code)]

//! Shared mock S3 server for the remote-writer integration tests.
//!
//! Factored out of `writer_s3.rs` (which was right at deslop-please's
//! long-file 2000-line limit) via `#[path = "mock_s3.rs"] mod mock;`
//! on the consumer side. Keeps the mock's wire-format fixtures in
//! one place so test files can stay focused on individual behaviours.
//!
//! API surface:
//! - [`serve_mock_s3_mpu`] / [`ServerGuard`] — spin up on an ephemeral port.
//! - `force_*` / `fail_after_part_n` — arm failure-mode hooks.
//! - [`env_s3`] / [`env_s3_refs`] — AWS env vars to point the client at it.
//! - [`run_tzip`] / [`run_tzip_create`] — shell out to the compiled `tzip`.
//! - [`make_big_corpus`] — 40 MiB corpus so multipart dispatch fires.
//!
//! This file is a `#[path]`-included module, NOT a test crate — no
//! `#[test]` functions here. Keep that boundary clean so the consumer
//! files are the only place `#[test]` lives.

use std::collections::BTreeMap;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread;

pub fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

pub fn run_tzip_create(cwd: &Path, args: &[&str]) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip create");
    assert!(
        out.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

pub fn run_tzip(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (bool, Vec<u8>, String) {
    let mut cmd = Command::new(tzip_bin());
    cmd.current_dir(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run tzip");
    (
        out.status.success(),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

// ── Mock state ─────────────────────────────────────────────────────────────

pub struct Upload {
    pub parts: BTreeMap<u32, Vec<u8>>,
    /// Per-part ETag the mock returned at upload time. Real S3 echoes
    /// the same ETag back from `ListParts`, so storing it per part
    /// lets `tzip u --verify-resume` MD5-check regenerated content
    /// against the server's record without a special code path.
    pub part_etags: BTreeMap<u32, String>,
}

pub struct ServerState {
    pub bucket: String,
    pub key: String,
    pub body: Vec<u8>,
    pub etag: String,
    pub uploads: BTreeMap<String, Upload>,
    /// Monotonic counter for synthesising ETags — the real S3 hashes
    /// the body; we just need a stable, unique opaque handle.
    pub etag_counter: u64,
    /// When `true`, `CompleteMultipartUpload` returns 412 and leaves
    /// the object untouched regardless of whether the client's
    /// If-Match actually matches. Lets a test force the concurrent-
    /// writer code path without racing threads.
    pub force_complete_412: bool,
    /// Same idea for the single-PUT (`PutObject`) path.
    pub force_put_412: bool,
    /// When non-zero, cause `UploadPart` / `UploadPartCopy` to return
    /// 500 once the mock has already accepted this many parts in the
    /// current upload — simulates a mid-upload connection failure.
    pub fail_after_part_n: u32,
    /// When `true`, `AbortMultipartUpload` returns 500 and leaves the
    /// MPU record in `uploads` (mirrors real S3: a failed Abort
    /// leaves the upload orphaned and billable).
    pub force_abort_500: bool,
    /// Per-verb request counts. `get_count` lets the probe-trim
    /// regression test assert that `tzip u` doesn't fan out into one
    /// LFH probe per kept entry.
    pub get_count: usize,
}

impl ServerState {
    pub fn fresh_etag(&mut self) -> String {
        self.etag_counter += 1;
        format!("mocketag-{:016x}", self.etag_counter)
    }
}

pub struct ServerGuard {
    pub addr: SocketAddr,
    pub stop: Arc<AtomicBool>,
    pub state: Arc<Mutex<ServerState>>,
    pub join: Option<thread::JoinHandle<()>>,
}

impl ServerGuard {
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }
    pub fn current_etag(&self) -> String {
        self.state.lock().unwrap().etag.clone()
    }
    pub fn current_body(&self) -> Vec<u8> {
        self.state.lock().unwrap().body.clone()
    }
    pub fn force_complete_412(&self) {
        self.state.lock().unwrap().force_complete_412 = true;
    }
    pub fn force_put_412(&self) {
        self.state.lock().unwrap().force_put_412 = true;
    }
    pub fn fail_after_part_n(&self, n: u32) {
        self.state.lock().unwrap().fail_after_part_n = n;
    }
    pub fn force_abort_500(&self) {
        self.state.lock().unwrap().force_abort_500 = true;
    }
    /// Clear the force-Complete-412 hook so a subsequent
    /// `tzip u --resume-upload-id` call can actually Complete once
    /// its content passes verify. Mirrors the `fail_after_part_n(0)`
    /// reset pattern. Does NOT touch `force_abort_500` — tests that
    /// need an orphaned MPU to survive a failed verify-then-abort
    /// cycle rely on Abort continuing to leave the MPU in place.
    pub fn clear_complete_failure(&self) {
        self.state.lock().unwrap().force_complete_412 = false;
    }
    pub fn upload_count(&self) -> usize {
        self.state.lock().unwrap().uploads.len()
    }
    pub fn get_count(&self) -> usize {
        self.state.lock().unwrap().get_count
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Spin up the mock on an ephemeral port with `fixture` as the
/// initial object body.
pub fn serve_mock_s3_mpu(bucket: &str, key: &str, fixture: Vec<u8>) -> ServerGuard {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let addr = listener.local_addr().expect("local_addr");

    let state = Arc::new(Mutex::new(ServerState {
        bucket: bucket.to_string(),
        key: key.to_string(),
        body: fixture,
        etag: "mocketag-initial".to_string(),
        uploads: BTreeMap::new(),
        etag_counter: 0,
        force_complete_412: false,
        force_put_412: false,
        fail_after_part_n: 0,
        force_abort_500: false,
        get_count: 0,
    }));
    let state_srv = Arc::clone(&state);
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let upload_id_counter = Arc::new(AtomicU64::new(0));

    let join = thread::spawn(move || {
        let server = tiny_http::Server::from_listener(listener, None)
            .expect("tiny_http from_listener");
        loop {
            if stop2.load(Ordering::SeqCst) {
                break;
            }
            let req = match server.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            handle(req, &state_srv, &upload_id_counter);
        }
    });

    ServerGuard {
        addr,
        stop,
        state,
        join: Some(join),
    }
}

fn handle(
    req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    upload_id_counter: &Arc<AtomicU64>,
) {
    // Require an Authorization header on every request — sanity that
    // tzip actually signs things.
    let has_auth = req
        .headers()
        .iter()
        .any(|h| h.field.as_str().as_str().eq_ignore_ascii_case("authorization"));
    if !has_auth {
        let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(403)));
        return;
    }

    let method = req.method().as_str().to_string();
    let url = req.url().to_string();
    let (path, query) = split_path_query(&url);

    // Route by the expected `/<bucket>/<key>` path.
    let want_path = {
        let s = state.lock().unwrap();
        format!("/{}/{}", s.bucket, s.key)
    };
    if path != want_path {
        let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(404)));
        return;
    }

    match (method.as_str(), query.as_str()) {
        ("GET", q) if q.starts_with("uploadId=") => {
            let q = q.to_string();
            handle_list_parts(req, state, &q)
        }
        ("GET", _) => handle_get(req, state),
        ("POST", q) if q == "uploads" || q == "uploads=" => {
            handle_create_mpu(req, state, upload_id_counter)
        }
        ("PUT", q) if q.contains("partNumber=") && q.contains("uploadId=") => {
            let q = q.to_string();
            handle_upload_part(req, state, &q)
        }
        ("POST", q) if q.starts_with("uploadId=") => {
            let q = q.to_string();
            handle_complete_mpu(req, state, &q)
        }
        ("DELETE", q) if q.starts_with("uploadId=") => {
            let q = q.to_string();
            handle_abort_mpu(req, state, &q)
        }
        ("PUT", "") => handle_put_object(req, state),
        _ => {
            let _ = req.respond(
                tiny_http::Response::empty(tiny_http::StatusCode(400)).with_header(
                    header("X-Mock-Why", &format!("unhandled {} ?{}", method, query)),
                ),
            );
        }
    }
}

fn handle_get(req: tiny_http::Request, state: &Arc<Mutex<ServerState>>) {
    use tiny_http::{Response, StatusCode};
    let (body, etag) = {
        let mut s = state.lock().unwrap();
        s.get_count += 1;
        (s.body.clone(), s.etag.clone())
    };
    let range_hdr = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("range"))
        .map(|h| h.value.as_str().to_string());
    if let Some(r) = range_hdr {
        if let Some((start, end)) = parse_bytes_range(&r, body.len() as u64) {
            let slice = &body[start as usize..=end as usize];
            let resp = Response::from_data(slice.to_vec())
                .with_status_code(206)
                .with_header(header("Content-Length", &slice.len().to_string()))
                .with_header(header(
                    "Content-Range",
                    &format!("bytes {}-{}/{}", start, end, body.len()),
                ))
                .with_header(header("ETag", &format!("\"{}\"", etag)))
                .with_header(header("Accept-Ranges", "bytes"));
            let _ = req.respond(resp);
            return;
        }
        let _ = req.respond(Response::empty(StatusCode(416)));
        return;
    }
    let resp = Response::from_data(body.clone())
        .with_status_code(200)
        .with_header(header("Content-Length", &body.len().to_string()))
        .with_header(header("ETag", &format!("\"{}\"", etag)))
        .with_header(header("Accept-Ranges", "bytes"));
    let _ = req.respond(resp);
}

fn handle_create_mpu(
    req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    upload_id_counter: &Arc<AtomicU64>,
) {
    let n = upload_id_counter.fetch_add(1, Ordering::SeqCst);
    let upload_id = format!("mockupload-{:08x}", n);
    state.lock().unwrap().uploads.insert(
        upload_id.clone(),
        Upload {
            parts: BTreeMap::new(),
            part_etags: BTreeMap::new(),
        },
    );
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<InitiateMultipartUploadResult>
<Bucket>mock</Bucket>
<Key>mock</Key>
<UploadId>{}</UploadId>
</InitiateMultipartUploadResult>"#,
        upload_id
    );
    let _ = req.respond(
        tiny_http::Response::from_data(body.into_bytes())
            .with_status_code(200)
            .with_header(header("Content-Type", "application/xml")),
    );
}

fn handle_upload_part(
    req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    query: &str,
) {
    let params = query_params(query);
    let part_number: u32 = match params.get("partNumber").and_then(|v| v.parse().ok()) {
        Some(n) => n,
        None => {
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(400)));
            return;
        }
    };
    let upload_id = match params.get("uploadId").cloned() {
        Some(u) => u,
        None => {
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(400)));
            return;
        }
    };

    let copy_source = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("x-amz-copy-source"))
        .map(|h| h.value.as_str().to_string());

    if let Some(_src) = copy_source {
        handle_upload_part_copy(req, state, &upload_id, part_number);
    } else {
        handle_upload_part_body(req, state, &upload_id, part_number);
    }
}

fn handle_upload_part_body(
    mut req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    upload_id: &str,
    part_number: u32,
) {
    let mut body = Vec::new();
    if req.as_reader().read_to_end(&mut body).is_err() {
        let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(400)));
        return;
    }
    let etag = {
        let mut s = state.lock().unwrap();
        let threshold = s.fail_after_part_n;
        let already_in_upload = s
            .uploads
            .get(upload_id)
            .map(|u| u.parts.len() as u32)
            .unwrap_or(0);
        if threshold > 0 && already_in_upload >= threshold {
            drop(s);
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(500)));
            return;
        }
        // Real S3 returns MD5(body) as the UploadPart ETag for a
        // simple-body unencrypted object. Mirror that so
        // `tzip u --verify-resume` can spot-check parts against
        // the server-reported ETag.
        use md5::{Digest, Md5};
        let mut hasher = Md5::new();
        hasher.update(&body);
        let part_etag = format!("{:x}", hasher.finalize());
        match s.uploads.get_mut(upload_id) {
            Some(u) => {
                u.parts.insert(part_number, body);
                u.part_etags.insert(part_number, part_etag.clone());
            }
            None => {
                drop(s);
                let _ =
                    req.respond(tiny_http::Response::empty(tiny_http::StatusCode(404)));
                return;
            }
        }
        part_etag
    };
    let _ = req.respond(
        tiny_http::Response::empty(tiny_http::StatusCode(200))
            .with_header(header("ETag", &format!("\"{}\"", etag))),
    );
}

fn handle_upload_part_copy(
    req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    upload_id: &str,
    part_number: u32,
) {
    let range_hdr = req
        .headers()
        .iter()
        .find(|h| {
            h.field
                .as_str()
                .as_str()
                .eq_ignore_ascii_case("x-amz-copy-source-range")
        })
        .map(|h| h.value.as_str().to_string());
    let if_match = req
        .headers()
        .iter()
        .find(|h| {
            h.field
                .as_str()
                .as_str()
                .eq_ignore_ascii_case("x-amz-copy-source-if-match")
        })
        .map(|h| normalize_etag(h.value.as_str()));

    let (slice, new_part_etag) = {
        let mut s = state.lock().unwrap();
        let threshold = s.fail_after_part_n;
        let already_in_upload = s
            .uploads
            .get(upload_id)
            .map(|u| u.parts.len() as u32)
            .unwrap_or(0);
        if threshold > 0 && already_in_upload >= threshold {
            drop(s);
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(500)));
            return;
        }
        if let Some(wanted) = if_match {
            if wanted != s.etag {
                drop(s);
                let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(412)));
                return;
            }
        }
        let body_len = s.body.len() as u64;
        let slice = match range_hdr.as_deref() {
            Some(r) => match parse_bytes_range(r, body_len) {
                Some((start, end)) => s.body[start as usize..=end as usize].to_vec(),
                None => {
                    drop(s);
                    let _ =
                        req.respond(tiny_http::Response::empty(tiny_http::StatusCode(416)));
                    return;
                }
            },
            None => s.body.clone(),
        };
        let part_etag = s.fresh_etag();
        match s.uploads.get_mut(upload_id) {
            Some(u) => {
                u.parts.insert(part_number, slice.clone());
                u.part_etags.insert(part_number, part_etag.clone());
            }
            None => {
                drop(s);
                let _ =
                    req.respond(tiny_http::Response::empty(tiny_http::StatusCode(404)));
                return;
            }
        }
        (slice, part_etag)
    };
    let _ = slice;
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<CopyPartResult>
<ETag>"{}"</ETag>
</CopyPartResult>"#,
        new_part_etag
    );
    let _ = req.respond(
        tiny_http::Response::from_data(body.into_bytes())
            .with_status_code(200)
            .with_header(header("Content-Type", "application/xml")),
    );
}

fn handle_complete_mpu(
    mut req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    query: &str,
) {
    let params = query_params(query);
    let upload_id = match params.get("uploadId").cloned() {
        Some(u) => u,
        None => {
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(400)));
            return;
        }
    };
    let if_match = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("if-match"))
        .map(|h| normalize_etag(h.value.as_str()));
    let mut _body = Vec::new();
    let _ = req.as_reader().read_to_end(&mut _body);

    let result = {
        let mut s = state.lock().unwrap();
        let mismatch = s.force_complete_412
            || if_match.as_deref().is_some_and(|w| w != s.etag);
        if mismatch {
            drop(s);
            let body = br#"<?xml version="1.0" encoding="UTF-8"?>
<Error><Code>PreconditionFailed</Code></Error>"#
                .to_vec();
            let resp = tiny_http::Response::from_data(body)
                .with_status_code(412)
                .with_header(header("Content-Type", "application/xml"));
            let _ = req.respond(resp);
            return;
        }
        let upload = match s.uploads.remove(&upload_id) {
            Some(u) => u,
            None => {
                drop(s);
                let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(404)));
                return;
            }
        };
        let mut composed: Vec<u8> = Vec::new();
        for (_, bytes) in upload.parts {
            composed.extend_from_slice(&bytes);
        }
        let new_etag = s.fresh_etag();
        s.body = composed;
        s.etag = new_etag.clone();
        new_etag
    };

    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<CompleteMultipartUploadResult>
<Bucket>mock</Bucket>
<Key>mock</Key>
<ETag>"{}"</ETag>
</CompleteMultipartUploadResult>"#,
        result
    );
    let resp = tiny_http::Response::from_data(body.into_bytes())
        .with_status_code(200)
        .with_header(header("Content-Type", "application/xml"))
        .with_header(header("ETag", &format!("\"{}\"", result)));
    let _ = req.respond(resp);
}

fn handle_list_parts(
    req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    query: &str,
) {
    let params = query_params(query);
    let upload_id = match params.get("uploadId") {
        Some(id) => id.clone(),
        None => {
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(400)));
            return;
        }
    };
    let xml = {
        let s = state.lock().unwrap();
        let Some(upload) = s.uploads.get(&upload_id) else {
            drop(s);
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(404)));
            return;
        };
        let mut parts_xml = String::new();
        for (pn, body) in upload.parts.iter() {
            // Echo the ETag the mock gave at upload time so
            // `tzip u --verify-resume` sees the same value it
            // would see from real S3. Fall back to a synthetic
            // marker for the (test-only) case where an older
            // upload-time path forgot to store one.
            let etag = upload
                .part_etags
                .get(pn)
                .cloned()
                .unwrap_or_else(|| format!("mock-part-etag-{}", pn));
            parts_xml.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber>\
                <ETag>\"{}\"</ETag>\
                <Size>{}</Size>\
                <LastModified>2026-11-29T00:00:00Z</LastModified>\
                </Part>",
                pn,
                etag,
                body.len()
            ));
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListPartsResult>\
             <Bucket>{}</Bucket><Key>{}</Key>\
             <UploadId>{}</UploadId>\
             <IsTruncated>false</IsTruncated>\
             {}\
             </ListPartsResult>",
            s.bucket, s.key, upload_id, parts_xml
        )
    };
    let _ = req.respond(
        tiny_http::Response::from_string(xml)
            .with_header(header("Content-Type", "application/xml")),
    );
}

fn handle_abort_mpu(
    req: tiny_http::Request,
    state: &Arc<Mutex<ServerState>>,
    query: &str,
) {
    let params = query_params(query);
    let force_500 = state.lock().unwrap().force_abort_500;
    if force_500 {
        let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(500)));
        return;
    }
    if let Some(upload_id) = params.get("uploadId") {
        state.lock().unwrap().uploads.remove(upload_id);
    }
    let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(204)));
}

fn handle_put_object(mut req: tiny_http::Request, state: &Arc<Mutex<ServerState>>) {
    let if_match = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("if-match"))
        .map(|h| normalize_etag(h.value.as_str()));
    let mut body = Vec::new();
    let _ = req.as_reader().read_to_end(&mut body);

    let new_etag = {
        let mut s = state.lock().unwrap();
        if s.force_put_412 {
            drop(s);
            let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(412)));
            return;
        }
        if let Some(wanted) = if_match {
            if wanted != s.etag {
                drop(s);
                let _ = req.respond(tiny_http::Response::empty(tiny_http::StatusCode(412)));
                return;
            }
        }
        let new_etag = s.fresh_etag();
        s.body = body;
        s.etag = new_etag.clone();
        new_etag
    };
    let resp = tiny_http::Response::empty(tiny_http::StatusCode(200))
        .with_header(header("ETag", &format!("\"{}\"", new_etag)));
    let _ = req.respond(resp);
}

// ── Helpers ────────────────────────────────────────────────────────────────

pub fn header(name: &str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn parse_bytes_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    let rest = raw.strip_prefix("bytes=")?;
    // Suffix `bytes=-N` (last N bytes) — #189-4.1.
    if let Some(n_str) = rest.strip_prefix('-') {
        let n: u64 = n_str.parse().ok()?;
        if n == 0 {
            return None;
        }
        let n = n.min(total);
        return Some((total - n, total - 1));
    }
    let (s, e) = rest.split_once('-')?;
    let start: u64 = s.parse().ok()?;
    let end: u64 = if e.is_empty() {
        total.saturating_sub(1)
    } else {
        e.parse().ok()?
    };
    if start >= total || end >= total || start > end {
        return None;
    }
    Some((start, end))
}

fn split_path_query(url: &str) -> (String, String) {
    match url.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (url.to_string(), String::new()),
    }
}

fn query_params(query: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k.to_string(), urldecode(v)),
            None => (part.to_string(), String::new()),
        };
        out.insert(k, v);
    }
    out
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) =
                (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2]))
            {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_etag(raw: &str) -> String {
    raw.trim_matches('"').to_string()
}

pub fn env_s3(server: &ServerGuard) -> Vec<(&'static str, String)> {
    vec![
        ("AWS_ENDPOINT_URL", server.endpoint()),
        ("AWS_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE".to_string()),
        (
            "AWS_SECRET_ACCESS_KEY",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
        ),
        ("AWS_REGION", "us-east-1".to_string()),
    ]
}

pub fn env_s3_refs<'a>(
    v: &'a [(&'static str, String)],
) -> Vec<(&'static str, &'a str)> {
    v.iter().map(|(k, val)| (*k, val.as_str())).collect()
}

/// Create a corpus big enough to push the composed `cd_offset +
/// tail_len` past `SINGLE_PUT_MAX_TOTAL` (32 MiB, set in
/// `src/update/s3.rs`), so the multipart (NOT single-PUT and NOT
/// small-prefix multipart) dispatch branch is exercised.
pub fn make_big_corpus(root: &Path) {
    fs::create_dir_all(root).unwrap();
    // 20 × 2 MiB = 40 MiB of raw bodies — comfortably above
    // SINGLE_PUT_MAX_TOTAL so these tests exercise the full
    // `multipart_append` path.
    for i in 0u32..20 {
        let mut body = vec![0u8; 2 * 1024 * 1024];
        for (j, b) in body.iter_mut().enumerate() {
            *b = (i.wrapping_mul(97).wrapping_add(j as u32)) as u8;
        }
        fs::write(root.join(format!("page_{:03}.bin", i)), &body).unwrap();
    }
}
