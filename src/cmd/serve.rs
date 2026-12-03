//! `tzip serve` — HTTP server for one local archive (#126 reads,
//! #160 writes).
//!
//! The server speaks ONE OR MORE wire protocols, opted in via the
//! repeatable `--serve-protocol` flag. Each protocol gates BOTH
//! the read and write verbs it defines:
//!
//! - **`tzip-v1`**: the #159 shape. Raw archive bytes at `/` and
//!   `/<archive-basename>` with `Accept-Ranges: bytes`, a strong
//!   `ETag`, and `If-Match` / `If-None-Match` / `If-Range`
//!   handling. PLUS decompressed per-entry bodies at
//!   `/<archive-basename>/<entry>` (and the bare `/<entry>` form
//!   for prefix-stripping proxies like `tailscale serve
//!   --set-path`). Read-only.
//! - **`s3-subset`** (#160): S3-REST subset. Raw archive bytes at
//!   `/` and `/<archive-basename>` under identical GET/HEAD
//!   semantics as tzip-v1 (good enough for any HttpSource client).
//!   Writes via `PutObject` with `If-Match` CAS. NO per-entry
//!   endpoint — S3 clients address the archive as a single object.
//!
//! Stacking is allowed: `--serve-protocol tzip-v1 --serve-protocol
//! s3-subset` runs both adapters against the same archive. Overlap
//! on the raw-archive-bytes read path is harmless — both route to
//! the same handler.
//!
//! `--read-only` downgrades every enabled write-capable protocol to
//! RO (a no-op for tzip-v1, which has no writes).
//!
//! The file is re-`stat`ed on every request. When it changes (e.g. a
//! `tzip u` atomic rename or an s3-subset PUT), the ETag changes
//! with it and the central directory is re-parsed from the same fd
//! the request reads, so the entry offsets and the bytes served
//! always describe one snapshot.
//!
//! Deliberately out of scope for v1: auth (put Tailscale / Caddy /
//! nginx in front), directory listings, multi-range responses (a
//! multi-range request gets a plain 200 — allowed by RFC 9110).

use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use md5::{Digest, Md5};
use rand::RngCore;

use crate::zipformat::ReadEntry;
use crate::zipreader::{stream_entry_source_to, Archive};

/// stderr logging that never panics. `eprintln!` panics when stderr
/// is gone (e.g. `tzip serve … 2>&1 | head -1` after `head` exits),
/// which would take down a worker thread; a server should keep
/// serving with nobody reading its log.
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// Bounded hand-off between the decoder thread and the HTTP writer:
/// at most this many chunks (≈ decoder write size each) in flight.
const STREAM_CHANNEL_DEPTH: usize = 8;

pub struct ServeOptions {
    pub archive: PathBuf,
    pub listen: String,
    pub password: Option<String>,
    pub threads: usize,
    pub quiet: bool,
    pub verbose: bool,
    /// Protocols the server speaks. MUST be non-empty — the server
    /// refuses to start otherwise. Each protocol gates BOTH the
    /// read and write verbs it defines: s3-subset enables S3-shaped
    /// GET/HEAD/PUT on the archive; tzip-v1 enables #159's raw-
    /// archive + `/<archive>/<entry>` endpoints (RO only).
    ///
    /// Stacking is allowed — `tzip-v1 + s3-subset` runs both
    /// adapters against the same archive. Overlap on the raw-
    /// archive-bytes read path is harmless: both route to the
    /// same handler.
    pub serve_protocols: Vec<ServeProtocol>,
    /// Force every enabled protocol into read-only mode. Useful
    /// when a protocol is enabled for its READs but writes should
    /// be rejected (staging / demos). A no-op for protocols that
    /// are RO-only (like tzip-v1).
    pub read_only: bool,
}

/// Wire protocols `tzip serve` can speak. Each protocol gates
/// BOTH reads and writes of its own verb shapes; see #160 for the
/// three-adapter plan — v1 landed `TzipV1` + `S3Subset`, v4 added
/// `TzipMpuV1` (tzip-native entry verbs so clients don't have to
/// re-encode ZIP structure for small edits); WebDAV tracks as
/// follow-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeProtocol {
    /// The #159 shape: raw archive bytes at `/` and
    /// `/<archive-basename>` with Range/If-Match/If-None-Match
    /// support, PLUS the decompressed per-entry endpoint at
    /// `/<archive-basename>/<entry>` (and the bare `/<entry>`
    /// form for prefix-stripping proxies). Read-only.
    TzipV1,
    /// Minimum S3 REST verbs for an atomic archive replace +
    /// multipart commit. Reads expose the archive as a single S3
    /// object (GET/HEAD /<key> with Range + If-Match); writes
    /// land via `PutObject` with `If-Match` CAS. No per-entry
    /// decompression endpoint — that's a tzip-v1 convenience.
    S3Subset,
    /// Tzip-native MPU v1 (#160 phase 4). Entry-level verbs:
    /// `POST /<archive>/_entries/<name>` adds one entry,
    /// `DELETE /<archive>/_entries/<name>` removes one. The server
    /// handles CDR parsing, LFH encoding, and the atomic rewrite
    /// — a client doing a small mount commit (add 1-2 files)
    /// skips the CDR-parse-and-re-encode work s3-subset forces.
    /// Supports `If-Match` CAS and `If-None-Match: *` for
    /// "fail-if-exists" semantics on add.
    TzipMpuV1,
}

impl ServeProtocol {
    /// Case-insensitive parse from the CLI `--serve-protocol` flag.
    pub fn parse(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "tzip-v1" | "tzip_v1" | "tzip" | "v1" => Ok(Self::TzipV1),
            "s3-subset" | "s3_subset" | "s3" => Ok(Self::S3Subset),
            "tzip-mpu-v1" | "tzip_mpu_v1" | "tzip-mpu" | "mpu-v1" => {
                Ok(Self::TzipMpuV1)
            }
            other => bail!(
                "unknown --serve-protocol {:?}; known protocols: \
                 tzip-v1, s3-subset, tzip-mpu-v1",
                other
            ),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::TzipV1 => "tzip-v1",
            Self::S3Subset => "s3-subset",
            Self::TzipMpuV1 => "tzip-mpu-v1",
        }
    }
}

pub fn run(opts: ServeOptions) -> Result<()> {
    let spec = opts.archive.to_string_lossy();
    if spec.starts_with("http://") || spec.starts_with("https://") || spec.starts_with("s3://") {
        bail!("tzip serve only serves local archives (got {})", spec);
    }
    if opts.serve_protocols.is_empty() {
        bail!(
            "tzip serve needs at least one --serve-protocol \
             (known: tzip-v1, s3-subset). \
             For today's #159 read-only behaviour use `--serve-protocol tzip-v1`."
        );
    }
    // `main` restores SIGPIPE to SIG_DFL for `tzip ls | head`
    // ergonomics. A long-running server must not die because a log
    // reader (or anything else on a pipe) went away: ignore it and
    // let writes report EPIPE instead (sockets already use
    // MSG_NOSIGNAL / SO_NOSIGPIPE in std).
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let path = std::fs::canonicalize(&opts.archive)
        .with_context(|| format!("open {}", opts.archive.display()))?;
    let basename = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?;

    let state = Arc::new(ServeState {
        path,
        basename,
        password: opts.password,
        verbose: opts.verbose,
        snapshot: Mutex::new(None),
        serve_protocols: opts.serve_protocols.clone(),
        read_only: opts.read_only,
        commit_lock: Mutex::new(()),
        mpu: Mutex::new(HashMap::new()),
    });
    // Discard any leftover MPU staging directory from a prior
    // crashed run. Clients would have seen their uploads fail
    // with a connection error; re-doing them against a fresh
    // server is the right recovery.
    if state.writes_enabled(ServeProtocol::S3Subset) {
        let mpu_dir = state.mpu_dir();
        let _ = fs::remove_dir_all(&mpu_dir);
    }
    // Parse the CDR up front so a corrupt / multi-disk / missing
    // archive fails at startup instead of on the first request.
    {
        let (file, id) = state.open_current()?;
        state.snapshot_for(&file, &id)?;
    }

    let server = tiny_http::Server::http(&opts.listen)
        .map_err(|e| anyhow!("bind {}: {}", opts.listen, e))?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| anyhow!("listener is not an IP socket"))?;
    if !opts.quiet {
        log!(
            "tzip serve: http://{}/{} ({}; Ctrl-C to stop)",
            addr,
            url_path_encode(&state.basename),
            describe_mode(&state),
        );
    }

    let server = Arc::new(server);
    let workers: Vec<_> = (0..opts.threads.max(1))
        .map(|_| {
            let server = Arc::clone(&server);
            let state = Arc::clone(&state);
            thread::spawn(move || loop {
                match server.recv() {
                    Ok(req) => state.handle(req),
                    Err(e) => {
                        log!("tzip serve: accept failed: {}", e);
                        return;
                    }
                }
            })
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

// ── Archive snapshot ──────────────────────────────────────────────────────

/// What makes two opens "the same file": inode (where available),
/// length, and mtime to the nanosecond. Also the ETag source.
#[derive(Clone, PartialEq, Eq, Debug)]
struct FileId {
    ino: u64,
    len: u64,
    mtime_ns: u128,
}

impl FileId {
    fn of(file: &File) -> io::Result<Self> {
        let md = file.metadata()?;
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(&md);
        #[cfg(not(unix))]
        let ino = 0;
        let mtime_ns = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Ok(FileId { ino, len: md.len(), mtime_ns })
    }

    fn etag(&self) -> String {
        format!("\"{:x}-{:x}-{:x}\"", self.ino, self.len, self.mtime_ns)
    }
}

struct Snapshot {
    id: FileId,
    /// Parsed central directory. Behind a mutex because the lazy
    /// LFH-size probe (`lfh_total_size_of`) needs `&mut`; held only
    /// for the O(1) lookup + probe, never while streaming a body.
    archive: Mutex<Archive>,
}

struct ServeState {
    path: PathBuf,
    basename: String,
    password: Option<String>,
    verbose: bool,
    snapshot: Mutex<Option<Arc<Snapshot>>>,
    /// Enabled protocols — populated from `--serve-protocol` CLI
    /// flags. MUST be non-empty (enforced in `run()`). Each
    /// protocol gates BOTH its read and write verbs.
    serve_protocols: Vec<ServeProtocol>,
    /// Force every enabled protocol into RO mode.
    read_only: bool,
    /// Serialises archive-commit operations so two concurrent
    /// mutators can't race on the atomic rename. The lock is
    /// held across request-body read + validate + rename, so a
    /// long upload blocks a second one until the first finishes.
    commit_lock: Mutex<()>,
    /// In-flight S3-subset multipart uploads, keyed by upload id.
    /// Part bytes live on disk under `mpu_dir()/<upload-id>/`.
    mpu: Mutex<HashMap<String, MpuUpload>>,
}

/// One in-flight multipart upload. Parts are keyed by partNumber
/// so a client can re-upload a part before Complete — the latest
/// write wins. The `BTreeMap` gives us ordered iteration for free.
///
/// Part bodies live as files on disk (sibling to the archive);
/// the registry only tracks metadata needed to validate Complete.
#[derive(Debug)]
struct MpuUpload {
    /// ETag of the archive at CreateMultipartUpload time. Used as
    /// the default `x-amz-copy-source-if-match` guard when the
    /// client doesn't send one, so a UploadPartCopy can't silently
    /// copy from a racing writer's output.
    initial_archive_etag: String,
    /// Wall-clock creation time — recorded for a future stale-
    /// upload cleanup pass (not yet wired, but part of the
    /// debug output when the operator inspects state).
    #[allow(dead_code)]
    created_at: SystemTime,
    parts: BTreeMap<u32, MpuPart>,
}

#[derive(Debug, Clone)]
struct MpuPart {
    /// Hex-encoded MD5 of the part bytes — matches S3's ETag
    /// shape for non-MPU parts, and what our own S3 writer sends
    /// back in the CompleteMultipartUpload XML.
    md5_hex: String,
    size: u64,
}

impl ServeState {
    /// True when protocol `p` is enabled at all. Reads flow
    /// regardless of `read_only`; write verbs additionally check
    /// `!self.read_only`.
    fn protocol_enabled(&self, p: ServeProtocol) -> bool {
        self.serve_protocols.contains(&p)
    }

    /// True when protocol `p` is enabled AND writes are allowed.
    fn writes_enabled(&self, p: ServeProtocol) -> bool {
        !self.read_only && self.protocol_enabled(p)
    }

    /// Base staging directory for in-flight MPUs. Sibling to the
    /// archive so part files share the same filesystem (lets
    /// Complete rename from part → tempfile → live archive without
    /// cross-FS copies on filesystems where rename is atomic).
    fn mpu_dir(&self) -> PathBuf {
        let parent = self
            .path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        parent.join(".tzip-serve-mpu")
    }

    /// Per-upload staging directory. Created lazily on first
    /// UploadPart / UploadPartCopy. Not removed on error paths
    /// mid-upload — Abort or the next server restart clears it.
    fn mpu_upload_dir(&self, upload_id: &str) -> PathBuf {
        self.mpu_dir().join(upload_id)
    }
}

/// Generate an opaque upload id: 32 hex chars of CSPRNG output.
/// Short enough to fit in a URL cleanly, long enough that a
/// cross-upload collision is astronomically unlikely.
fn fresh_upload_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in &bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Parse a URL's raw query string into a key→value map. Values
/// are percent-decoded; a key without `=` maps to an empty
/// string. `?uploads` therefore shows up as `{"uploads": ""}`.
///
/// Returns an empty map when the URL has no `?`.
fn parse_query(url: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(q_start) = url.find('?') else {
        return out;
    };
    let q = &url[q_start + 1..];
    // Strip fragment.
    let q = q.split('#').next().unwrap_or("");
    for pair in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = match pair.find('=') {
            Some(i) => (&pair[..i], &pair[i + 1..]),
            None => (pair, ""),
        };
        let key = percent_decode(k).unwrap_or_else(|| k.to_string());
        let val = percent_decode(v).unwrap_or_else(|| v.to_string());
        out.insert(key, val);
    }
    out
}

/// Resolved request target.
enum Target {
    Archive,
    Entry(ReadEntry),
    NotFound,
}

impl ServeState {
    fn open_current(&self) -> Result<(File, FileId)> {
        let file = File::open(&self.path)
            .with_context(|| format!("open {}", self.path.display()))?;
        let id = FileId::of(&file).with_context(|| format!("stat {}", self.path.display()))?;
        Ok((file, id))
    }

    /// Snapshot matching `id`, re-parsing the CDR from `file` itself
    /// when the archive changed since the last request.
    fn snapshot_for(&self, file: &File, id: &FileId) -> Result<Arc<Snapshot>> {
        let mut slot = self.snapshot.lock().unwrap();
        if let Some(s) = slot.as_ref() {
            if &s.id == id {
                return Ok(Arc::clone(s));
            }
        }
        let src = file.try_clone().context("dup archive fd")?;
        let mut archive = Archive::open_source(Box::new(src))
            .with_context(|| format!("parse {}", self.path.display()))?;
        if let Some(pw) = &self.password {
            archive.attach_password(pw.clone());
        }
        let snap = Arc::new(Snapshot { id: id.clone(), archive: Mutex::new(archive) });
        *slot = Some(Arc::clone(&snap));
        Ok(snap)
    }

    fn resolve(&self, snap: &Snapshot, path: &str) -> Result<Target> {
        if path.is_empty() || path == self.basename {
            return Ok(Target::Archive);
        }
        let prefixed = path
            .strip_prefix(self.basename.as_str())
            .and_then(|r| r.strip_prefix('/'));
        let mut arch = snap.archive.lock().unwrap();
        let idx = prefixed
            .and_then(|name| arch.lookup_entry_idx(name))
            .or_else(|| arch.lookup_entry_idx(path));
        let Some(idx) = idx else {
            return Ok(Target::NotFound);
        };
        if arch.entry(idx).name.ends_with('/') {
            return Ok(Target::NotFound); // directory marker, no body
        }
        arch.lfh_total_size_of(idx)?;
        Ok(Target::Entry(arch.entry(idx).clone()))
    }

    fn handle(&self, mut req: tiny_http::Request) {
        let method = req.method().clone();
        let url = req.url().to_string();

        // Route to tzip-mpu-v1 first — its paths live under the
        // reserved `/_entries/` namespace and would otherwise
        // collide with s3-subset's `PUT /<key>` or tzip-v1's
        // `/<archive>/<entry>` read-side handling.
        if self.writes_enabled(ServeProtocol::TzipMpuV1) {
            if let Some(reply_result) =
                self.tzip_mpu_v1_dispatch(&method, &url, &mut req)
            {
                let reply = reply_result.unwrap_or_else(|e| {
                    log!("tzip serve: {} {} tzip-mpu-v1: {:#}", method, url, e);
                    Reply::text(500, &format!("{:#}\n", e))
                });
                if self.verbose {
                    log!(
                        "tzip serve: {} {} -> {} (tzip-mpu-v1)",
                        method,
                        url,
                        reply.status
                    );
                }
                if let Err(e) = reply.send(req) {
                    log!("tzip serve: send {} {} failed: {}", method, url, e);
                }
                return;
            }
        }

        // Route to the s3-subset handler when it's enabled and
        // the request shape matches one of its verbs. The handler
        // returns `None` if the shape isn't ours — then the
        // read-side dispatcher below takes over.
        if self.writes_enabled(ServeProtocol::S3Subset) {
            if let Some(reply_result) = self.s3_subset_dispatch(&method, &url, &mut req) {
                let reply = reply_result.unwrap_or_else(|e| {
                    log!("tzip serve: {} {} s3-subset: {:#}", method, url, e);
                    Reply::text(500, &format!("{:#}\n", e))
                });
                if self.verbose {
                    log!(
                        "tzip serve: {} {} -> {} (s3-subset)",
                        method,
                        url,
                        reply.status
                    );
                }
                if let Err(e) = reply.send(req) {
                    log!("tzip serve: send {} {} failed: {}", method, url, e);
                }
                return;
            }
        }

        let reply = self.build_reply(&req).unwrap_or_else(|e| {
            log!("tzip serve: {} {}: {:#}", method, url, e);
            Reply::text(500, &format!("{:#}\n", e))
        });
        if self.verbose {
            log!("tzip serve: {} {} -> {}", method, url, reply.status);
        }
        if let Err(e) = reply.send(req) {
            if self.verbose {
                log!("tzip serve: {} {}: send failed: {}", method, url, e);
            }
        }
    }

    /// Route an s3-subset request. Returns `Some(reply)` when the
    /// verb+query shape belongs to s3-subset (claim the request);
    /// returns `None` to let the read-side dispatcher handle it.
    ///
    /// Shapes (matching real S3):
    ///
    ///   * `POST  /<key>?uploads`              → CreateMultipartUpload
    ///   * `POST  /<key>?uploadId=U`           → CompleteMultipartUpload
    ///   * `PUT   /<key>?partNumber=N&uploadId=U` → Upload{Part,PartCopy}
    ///   * `PUT   /<key>`                      → PutObject
    ///   * `DELETE /<key>?uploadId=U`          → AbortMultipartUpload
    ///   * `GET   /<key>?uploadId=U`           → ListParts
    fn s3_subset_dispatch(
        &self,
        method: &tiny_http::Method,
        url: &str,
        req: &mut tiny_http::Request,
    ) -> Option<Result<Reply>> {
        use tiny_http::Method;
        let query = parse_query(url);
        let has_upload_id = query.contains_key("uploadId");
        let has_uploads = query.contains_key("uploads");
        let has_part_number = query.contains_key("partNumber");
        match method {
            Method::Post if has_uploads => Some(self.s3_subset_create_mpu(req)),
            Method::Post if has_upload_id => {
                Some(self.s3_subset_complete_mpu(req, &query))
            }
            Method::Put if has_upload_id && has_part_number => {
                Some(self.s3_subset_upload_part(req, &query))
            }
            Method::Put => Some(self.s3_subset_put(req)),
            Method::Delete if has_upload_id => {
                Some(self.s3_subset_abort_mpu(&query))
            }
            Method::Get if has_upload_id => {
                Some(self.s3_subset_list_parts(&query))
            }
            _ => None,
        }
    }

    /// Route a tzip-mpu-v1 request. Returns `Some(reply)` when the
    /// URL path lives under `/<archive>/_entries/` (the tzip-native
    /// entry namespace); returns `None` otherwise so the other
    /// protocols can take a swing.
    ///
    /// Shapes:
    ///
    ///   * `POST   /<archive>/_entries/<name>` → add/replace one entry
    ///   * `DELETE /<archive>/_entries/<name>` → remove one entry
    ///
    /// The bare `/_entries/<name>` form (without the archive prefix)
    /// is also accepted, to match the `/<entry>` convenience in
    /// tzip-v1 for prefix-stripping reverse proxies.
    fn tzip_mpu_v1_dispatch(
        &self,
        method: &tiny_http::Method,
        url: &str,
        req: &mut tiny_http::Request,
    ) -> Option<Result<Reply>> {
        use tiny_http::Method;
        let raw_path = url.split(['?', '#']).next().unwrap_or("").trim_start_matches('/');
        let after = if let Some(rest) = raw_path.strip_prefix(&format!("{}/_entries/", self.basename)) {
            rest
        } else if let Some(rest) = raw_path.strip_prefix("_entries/") {
            rest
        } else {
            return None;
        };
        let name = match percent_decode(after) {
            Some(n) if !n.is_empty() => n,
            _ => {
                return Some(Ok(Reply::text(
                    400,
                    "tzip-mpu-v1: entry name missing or malformed in URL\n",
                )));
            }
        };
        if !is_safe_entry_name(&name) {
            return Some(Ok(Reply::text(
                400,
                "tzip-mpu-v1: entry name must not contain '..' or empty path segments\n",
            )));
        }
        match method {
            Method::Post => Some(self.tzip_mpu_v1_put_entry(req, &name)),
            Method::Delete => Some(self.tzip_mpu_v1_delete_entry(req, &name)),
            _ => None,
        }
    }

    /// `POST /<archive>/_entries/<name>` — add one entry.
    ///
    /// Body: raw entry bytes. The server compresses + (optionally)
    /// encrypts them using the configured defaults (deflate; the
    /// `--password` set at server start, if any).
    ///
    /// Headers:
    /// - `If-Match: <etag>` — reject with 412 if the live archive's
    ///   ETag doesn't match.
    /// - `If-None-Match: *` — reject with 412 if the entry already
    ///   exists in the archive.
    ///
    /// Response: 200 with `ETag: <new-archive-etag>`.
    fn tzip_mpu_v1_put_entry(
        &self,
        req: &mut tiny_http::Request,
        name: &str,
    ) -> Result<Reply> {
        let if_match = header_value(req, "if-match").map(|v| normalize_etag(&v));
        let if_none_match_star = header_value(req, "if-none-match")
            .map(|v| v.trim() == "*")
            .unwrap_or(false);

        // Serialise against other commits (PutObject / Complete / this).
        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());

        let (_f, id) = self.open_current()?;
        let current_etag = normalize_etag(&id.etag());
        if let Some(wanted) = &if_match {
            if wanted != &current_etag {
                return Ok(Reply::text(
                    412,
                    &format!(
                        "tzip-mpu-v1: If-Match {} doesn't match current ETag {}\n",
                        wanted, current_etag,
                    ),
                ));
            }
        }
        if if_none_match_star && entry_exists(&self.path, name)? {
            return Ok(Reply::text(
                412,
                &format!(
                    "tzip-mpu-v1: If-None-Match: * and entry {:?} already exists\n",
                    name,
                ),
            ));
        }

        // Stream the request body into a staging dir under the
        // entry's declared name so the walker picks it up with the
        // right relative path.
        let staging = tempfile::tempdir()
            .context("create tzip-mpu-v1 add staging dir")?;
        let dest = staging.path().join(name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("create staging parent {}", parent.display())
            })?;
        }
        let mut f = File::create(&dest)
            .with_context(|| format!("create staging {}", dest.display()))?;
        std::io::copy(req.as_reader(), &mut f)
            .context("read POST body into staging file")?;
        f.sync_all().context("fsync staging file")?;
        drop(f);

        let opts = self.build_update_opts(
            staging.path().to_path_buf(),
            Vec::new(),
        );
        crate::walker::with_empty_archive_prefix(|| crate::update::run_update(opts))
            .context("run local update for tzip-mpu-v1 add")?;

        // Freshen the snapshot cache so reads see the just-added entry.
        *self.snapshot.lock().unwrap() = None;
        let (_, new_id) = self.open_current()?;
        let new_etag = new_id.etag();
        Ok(Reply::text(200, &format!("added {:?}\n", name)).header("ETag", &new_etag))
    }

    /// `DELETE /<archive>/_entries/<name>` — remove one entry.
    ///
    /// Headers:
    /// - `If-Match: <etag>` — reject with 412 on ETag mismatch.
    ///
    /// Response: 200 with `ETag: <new-archive-etag>` on success;
    /// 404 when the entry doesn't exist.
    fn tzip_mpu_v1_delete_entry(
        &self,
        req: &mut tiny_http::Request,
        name: &str,
    ) -> Result<Reply> {
        let if_match = header_value(req, "if-match").map(|v| normalize_etag(&v));

        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());

        let (_f, id) = self.open_current()?;
        let current_etag = normalize_etag(&id.etag());
        if let Some(wanted) = &if_match {
            if wanted != &current_etag {
                return Ok(Reply::text(
                    412,
                    &format!(
                        "tzip-mpu-v1: If-Match {} doesn't match current ETag {}\n",
                        wanted, current_etag,
                    ),
                ));
            }
        }
        if !entry_exists(&self.path, name)? {
            return Ok(Reply::text(
                404,
                &format!("tzip-mpu-v1: no such entry {:?}\n", name),
            ));
        }

        let staging = tempfile::tempdir()
            .context("create tzip-mpu-v1 delete staging dir")?;
        let opts = self.build_update_opts(
            staging.path().to_path_buf(),
            vec![name.to_string()],
        );
        crate::walker::with_empty_archive_prefix(|| crate::update::run_update(opts))
            .context("run local update for tzip-mpu-v1 delete")?;

        *self.snapshot.lock().unwrap() = None;
        let (_, new_id) = self.open_current()?;
        let new_etag = new_id.etag();
        Ok(Reply::text(200, &format!("deleted {:?}\n", name)).header("ETag", &new_etag))
    }

    /// Build an `Options` struct for an in-server `run_update` call.
    /// Mirrors `mount/vfs.rs::commit_options` — minimal, deflate
    /// level 6, local-atomic, inherits the server's password.
    fn build_update_opts(
        &self,
        staging_dir: PathBuf,
        delete: Vec<String>,
    ) -> crate::options::Options {
        use crate::method::Method;
        use crate::options::{Options, UserSetFlags};
        let cpu_jobs = num_cpus::get_physical().max(1);
        Options {
            archive: self.path.clone(),
            paths: vec![staging_dir],
            method: Method::Deflate,
            level: 6,
            cpu_jobs,
            read_jobs: 2,
            walk_jobs: cpu_jobs.min(4).max(1),
            password: self.password.clone(),
            sort: false,
            exclude: vec![],
            quiet: !self.verbose,
            verbose: self.verbose,
            keep_cache: false,
            streaming: false,
            solid: false,
            tui: false,
            classic_walk: false,
            dispatch_io: false,
            usb_info: false,
            warn_contention: false,
            #[cfg(any(
                all(feature = "raw-apfs", target_os = "macos"),
                target_os = "linux"
            ))]
            raw_block: false,
            #[cfg(all(feature = "raw-apfs", any(target_os = "macos", target_os = "linux")))]
            apfs_device: None,
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            io_uring: false,
            basename_only: true,
            user_flags: UserSetFlags::default(),
            update: true,
            delete,
            resume_upload_id: None,
            verify_resume: false,
            atomic: true,
            write_md5: false,
            write_sha256: false,
            index_names: false,
            index_terms: Vec::new(),
            facet: Vec::new(),
            write_columnar: None,
        }
    }

    fn build_reply(&self, req: &tiny_http::Request) -> Result<Reply> {
        use tiny_http::Method;
        // Allow-list the verbs any enabled protocol uses for reads
        // (GET/HEAD always; PUT only when s3-subset is enabled and
        // writes aren't forced off — but PUT is claimed earlier in
        // `handle()`, so by the time we're here the only thing to
        // allow is GET/HEAD).
        if !matches!(req.method(), Method::Get | Method::Head) {
            let mut verbs: Vec<&str> = vec!["GET", "HEAD"];
            if self.writes_enabled(ServeProtocol::S3Subset) {
                verbs.push("PUT");
            }
            if self.writes_enabled(ServeProtocol::TzipMpuV1) {
                verbs.push("POST");
                verbs.push("DELETE");
            }
            return Ok(Reply::text(405, "method not allowed\n")
                .header("Allow", &verbs.join(", ")));
        }
        let path = match percent_decode(req.url().split(['?', '#']).next().unwrap_or("")) {
            Some(p) => p.trim_start_matches('/').to_string(),
            None => return Ok(Reply::text(400, "malformed percent-encoding in URL\n")),
        };

        let (file, id) = self.open_current()?;
        let snap = self.snapshot_for(&file, &id)?;
        let archive_etag = id.etag();
        let cond = Conditionals::from_request(req);

        match self.resolve(&snap, &path)? {
            Target::NotFound => Ok(Reply::text(404, "no such entry\n")),
            Target::Archive => {
                // Raw archive bytes are served by any read-capable
                // protocol (both tzip-v1 and s3-subset expose them
                // under identical GET/HEAD/Range semantics).
                let plan = match cond.plan(&archive_etag, id.len) {
                    Ok(plan) => plan,
                    Err(early) => return Ok(early),
                };
                serve_file_slice(file, 0, id.len, plan, &archive_etag)
            }
            Target::Entry(re) => {
                // Per-entry decompressed body is a tzip-v1 feature.
                // If tzip-v1 isn't enabled, pretend the endpoint
                // doesn't exist — s3-subset clients should hit the
                // raw archive object, not a sub-path.
                if !self.protocol_enabled(ServeProtocol::TzipV1) {
                    return Ok(Reply::text(404, "no such entry\n"));
                }
                // Entry ETags change whenever the archive does; the
                // local-header offset makes them unique within it
                // (CRC wouldn't: AES AE-2 entries all store 0).
                let etag = format!(
                    "\"{}-{:x}\"",
                    archive_etag.trim_matches('"'),
                    re.lfh_offset
                );
                let plan = match cond.plan(&etag, re.uncomp_size) {
                    Ok(plan) => plan,
                    Err(early) => return Ok(early),
                };
                self.serve_entry(file, re, plan, &etag, req.method() == &Method::Head)
            }
        }
    }

    /// S3-subset `PutObject` handler — Phase 1 scope of #160.
    /// Reads the request body into a staging tempfile under the
    /// commit lock, validates it parses as a ZIP archive, then
    /// atomic-renames over the live archive. Honours `If-Match`:
    /// `POST /<key>?uploads` → open a new multipart upload.
    /// Snapshots the current archive ETag so later UploadPartCopy
    /// calls can enforce a `x-amz-copy-source-if-match`. Returns
    /// a fresh opaque upload id in the standard
    /// `<InitiateMultipartUploadResult>` XML body.
    fn s3_subset_create_mpu(&self, _req: &mut tiny_http::Request) -> Result<Reply> {
        let (_f, id) = self.open_current()?;
        let initial_etag = normalize_etag(&id.etag());
        let upload_id = fresh_upload_id();
        let upload_dir = self.mpu_upload_dir(&upload_id);
        fs::create_dir_all(&upload_dir)
            .with_context(|| format!("create {}", upload_dir.display()))?;

        let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            upload_id.clone(),
            MpuUpload {
                initial_archive_etag: initial_etag,
                created_at: SystemTime::now(),
                parts: BTreeMap::new(),
            },
        );
        drop(map);

        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <InitiateMultipartUploadResult>\
             <Bucket>{}</Bucket>\
             <Key>{}</Key>\
             <UploadId>{}</UploadId>\
             </InitiateMultipartUploadResult>",
            xml_escape(&self.basename),
            xml_escape(&self.basename),
            xml_escape(&upload_id),
        );
        Ok(Reply::bytes(200, body.into_bytes()).header("Content-Type", "application/xml"))
    }

    /// `PUT /<key>?partNumber=N&uploadId=U` — either an inline
    /// `UploadPart` (body carries the part bytes) OR an
    /// `UploadPartCopy` (no body; `x-amz-copy-source*` headers
    /// name a byte range in the current archive to copy).
    fn s3_subset_upload_part(
        &self,
        req: &mut tiny_http::Request,
        query: &HashMap<String, String>,
    ) -> Result<Reply> {
        let upload_id = query
            .get("uploadId")
            .ok_or_else(|| anyhow!("UploadPart missing uploadId"))?
            .clone();
        let part_number: u32 = query
            .get("partNumber")
            .ok_or_else(|| anyhow!("UploadPart missing partNumber"))?
            .parse()
            .context("UploadPart partNumber is not a u32")?;
        if part_number == 0 {
            return Ok(Reply::text(400, "s3-subset: partNumber must be >= 1\n"));
        }

        // Verify the upload exists BEFORE touching disk.
        {
            let map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
            if !map.contains_key(&upload_id) {
                return Ok(Reply::text(
                    404,
                    &format!("s3-subset: no such upload id {}\n", upload_id),
                )
                .header("Content-Type", "text/plain"));
            }
        }

        let copy_source = header_value(req, "x-amz-copy-source");
        if copy_source.is_some() {
            self.s3_subset_upload_part_copy(req, &upload_id, part_number)
        } else {
            self.s3_subset_upload_part_inline(req, &upload_id, part_number)
        }
    }

    /// Body-bearing UploadPart variant.
    fn s3_subset_upload_part_inline(
        &self,
        req: &mut tiny_http::Request,
        upload_id: &str,
        part_number: u32,
    ) -> Result<Reply> {
        let part_path = self.mpu_upload_dir(upload_id).join(format!("{:05}.part", part_number));
        let mut f = File::create(&part_path)
            .with_context(|| format!("create {}", part_path.display()))?;
        let mut hasher = Md5::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        let body = req.as_reader();
        loop {
            let n = body.read(&mut buf).context("read UploadPart body")?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            f.write_all(&buf[..n]).context("write part to staging")?;
            total += n as u64;
        }
        f.sync_all().context("fsync part")?;
        let md5_hex = hex_lower(&hasher.finalize());

        let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
        let upload = map
            .get_mut(upload_id)
            .ok_or_else(|| anyhow!("upload {} vanished mid-request", upload_id))?;
        upload
            .parts
            .insert(part_number, MpuPart { md5_hex: md5_hex.clone(), size: total });
        drop(map);

        Ok(Reply::bytes(200, Vec::new()).header("ETag", &format!("\"{}\"", md5_hex)))
    }

    /// Server-side range-copy from the live archive into a part
    /// file. Honors `x-amz-copy-source-if-match` against the
    /// current archive ETag, falling back to the upload's initial
    /// archive ETag when the client didn't send one.
    fn s3_subset_upload_part_copy(
        &self,
        req: &mut tiny_http::Request,
        upload_id: &str,
        part_number: u32,
    ) -> Result<Reply> {
        let (file, id) = self.open_current()?;
        let current_etag = normalize_etag(&id.etag());

        // CAS guard: the client may pin to a specific ETag; if
        // none sent, we still enforce the upload's initial ETag
        // so a racing writer can't poison our composed archive.
        let pin = header_value(req, "x-amz-copy-source-if-match")
            .map(|v| normalize_etag(&v));
        let expected = pin.or_else(|| {
            let map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
            map.get(upload_id).map(|u| u.initial_archive_etag.clone())
        });
        if let Some(want) = expected {
            if want != current_etag {
                return Ok(Reply::text(
                    412,
                    &format!(
                        "s3-subset: UploadPartCopy source ETag {} \
                         doesn't match current {}\n",
                        want, current_etag,
                    ),
                ));
            }
        }

        let range_hdr = header_value(req, "x-amz-copy-source-range")
            .ok_or_else(|| anyhow!("UploadPartCopy missing x-amz-copy-source-range"))?;
        let (start, end) = parse_copy_source_range(&range_hdr)?;
        if end < start || end >= id.len {
            bail!(
                "UploadPartCopy range {}-{} out of bounds (archive len {})",
                start,
                end,
                id.len
            );
        }
        let len = end - start + 1;

        let part_path = self.mpu_upload_dir(upload_id).join(format!("{:05}.part", part_number));
        let mut src = file;
        src.seek(SeekFrom::Start(start))
            .context("seek archive for copy source")?;
        let mut dst = File::create(&part_path)
            .with_context(|| format!("create {}", part_path.display()))?;
        let mut hasher = Md5::new();
        let mut remaining = len;
        let mut buf = vec![0u8; 256 * 1024];
        while remaining > 0 {
            let want = remaining.min(buf.len() as u64) as usize;
            src.read_exact(&mut buf[..want])
                .context("read archive copy range")?;
            hasher.update(&buf[..want]);
            dst.write_all(&buf[..want]).context("write copied part")?;
            remaining -= want as u64;
        }
        dst.sync_all().context("fsync copied part")?;
        let md5_hex = hex_lower(&hasher.finalize());

        let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
        let upload = map
            .get_mut(upload_id)
            .ok_or_else(|| anyhow!("upload {} vanished mid-request", upload_id))?;
        upload
            .parts
            .insert(part_number, MpuPart { md5_hex: md5_hex.clone(), size: len });
        drop(map);

        // S3's UploadPartCopy returns the ETag inside XML, NOT as
        // a header. Mirror that exactly so our own client works.
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <CopyPartResult><ETag>\"{}\"</ETag></CopyPartResult>",
            xml_escape(&md5_hex),
        );
        Ok(Reply::bytes(200, body.into_bytes()).header("Content-Type", "application/xml"))
    }

    /// `DELETE /<key>?uploadId=U` → forget the upload + clean
    /// its staging directory. Idempotent: deleting an unknown
    /// upload id returns 204 so retries don't error.
    fn s3_subset_abort_mpu(&self, query: &HashMap<String, String>) -> Result<Reply> {
        let upload_id = query
            .get("uploadId")
            .ok_or_else(|| anyhow!("AbortMultipartUpload missing uploadId"))?
            .clone();
        {
            let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&upload_id);
        }
        let dir = self.mpu_upload_dir(&upload_id);
        let _ = fs::remove_dir_all(&dir);
        Ok(Reply::bytes(204, Vec::new()))
    }

    /// `GET /<key>?uploadId=U` → the standard
    /// `<ListPartsResult>` XML listing every part the server
    /// currently knows about for this upload, ordered by
    /// partNumber. 404 when the upload id is unknown.
    fn s3_subset_list_parts(&self, query: &HashMap<String, String>) -> Result<Reply> {
        let upload_id = query
            .get("uploadId")
            .ok_or_else(|| anyhow!("ListParts missing uploadId"))?;
        let map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
        let Some(upload) = map.get(upload_id) else {
            return Ok(Reply::text(404, "s3-subset: no such upload id\n"));
        };
        let mut body = String::new();
        body.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
        body.push_str("<ListPartsResult>");
        body.push_str(&format!("<Bucket>{}</Bucket>", xml_escape(&self.basename)));
        body.push_str(&format!("<Key>{}</Key>", xml_escape(&self.basename)));
        body.push_str(&format!("<UploadId>{}</UploadId>", xml_escape(upload_id)));
        for (num, part) in &upload.parts {
            body.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber>\
                 <ETag>\"{}\"</ETag>\
                 <Size>{}</Size></Part>",
                num,
                xml_escape(&part.md5_hex),
                part.size,
            ));
        }
        body.push_str("</ListPartsResult>");
        Ok(Reply::bytes(200, body.into_bytes()).header("Content-Type", "application/xml"))
    }

    /// `POST /<key>?uploadId=U` with a `<CompleteMultipartUpload>`
    /// XML body listing parts in order with their ETags. Server:
    ///
    /// 1. Parses the XML + validates every listed part exists and
    ///    its ETag matches what UploadPart/Copy stored.
    /// 2. Honors `If-Match` against the current live archive ETag
    ///    — a concurrent writer gets 412.
    /// 3. Concatenates parts in order into a tempfile under the
    ///    archive's parent dir.
    /// 4. Validates it opens as a ZIP.
    /// 5. Atomic rename over the live archive.
    /// 6. Invalidates the snapshot cache + removes staging.
    fn s3_subset_complete_mpu(
        &self,
        req: &mut tiny_http::Request,
        query: &HashMap<String, String>,
    ) -> Result<Reply> {
        let upload_id = query
            .get("uploadId")
            .ok_or_else(|| anyhow!("CompleteMultipartUpload missing uploadId"))?
            .clone();
        let if_match = header_value(req, "if-match").map(|v| normalize_etag(&v));

        // Slurp the request body — Complete XML is tiny (a few
        // dozen bytes per part), so no need to stream.
        let mut xml = String::new();
        req.as_reader()
            .read_to_string(&mut xml)
            .context("read CompleteMultipartUpload body")?;
        let requested = parse_complete_mpu_body(&xml)?;
        if requested.is_empty() {
            return Ok(Reply::text(
                400,
                "s3-subset: CompleteMultipartUpload must list at least one <Part>\n",
            ));
        }

        // Serialise concurrent commits against the live archive.
        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Pop the upload out of the registry — Complete is
        // terminal; releasing early also prevents a concurrent
        // Abort from racing.
        let upload = {
            let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
            match map.remove(&upload_id) {
                Some(u) => u,
                None => {
                    return Ok(Reply::text(
                        404,
                        &format!("s3-subset: no such upload id {}\n", upload_id),
                    ));
                }
            }
        };

        // Validate each requested part exists + ETag matches.
        // Collect the failure case to owned data first so
        // reinstating `upload` doesn't collide with borrows.
        let validation: Result<(), (u16, String)> = (|| {
            for req_part in &requested {
                match upload.parts.get(&req_part.number) {
                    Some(stored) => {
                        if stored.md5_hex != normalize_etag(&req_part.etag) {
                            return Err((
                                400,
                                format!(
                                    "s3-subset: part {} ETag {} doesn't match stored {}\n",
                                    req_part.number, req_part.etag, stored.md5_hex,
                                ),
                            ));
                        }
                    }
                    None => {
                        return Err((
                            400,
                            format!(
                                "s3-subset: part {} listed in Complete but not uploaded\n",
                                req_part.number,
                            ),
                        ));
                    }
                }
            }
            Ok(())
        })();
        if let Err((code, msg)) = validation {
            // Reinstate so a retry with corrected ETags can find
            // the upload + its parts.
            let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(upload_id.clone(), upload);
            return Ok(Reply::text(code, &msg));
        }

        // CAS against the live archive ETag.
        let (_, cur_id) = self.open_current()?;
        let current_etag = normalize_etag(&cur_id.etag());
        if let Some(wanted) = if_match.clone() {
            if wanted != current_etag {
                // Reinstate so the client can list/abort cleanly.
                let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(upload_id.clone(), upload);
                return Ok(Reply::text(
                    412,
                    &format!(
                        "s3-subset: If-Match {} doesn't match current ETag {}\n",
                        wanted, current_etag,
                    ),
                ));
            }
        }

        // Compose: concatenate parts in the requested order into
        // a sibling tempfile.
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow!("archive has no parent dir"))?;
        let mut staging = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("stage composed archive in {}", parent.display())
        })?;
        for req_part in &requested {
            let part_path = self
                .mpu_upload_dir(&upload_id)
                .join(format!("{:05}.part", req_part.number));
            let mut src = File::open(&part_path)
                .with_context(|| format!("open part {}", part_path.display()))?;
            std::io::copy(&mut src, staging.as_file_mut())
                .with_context(|| format!("concat part {}", req_part.number))?;
        }
        staging
            .as_file_mut()
            .sync_all()
            .context("fsync composed archive")?;

        // Validate: it must parse as a ZIP before we swap.
        {
            let f = File::open(staging.path()).context("re-open composed archive")?;
            let _ = Archive::open_source(Box::new(f))
                .context("composed archive doesn't parse as a ZIP")?;
        }

        staging
            .persist(&self.path)
            .map_err(|e| e.error)
            .with_context(|| format!("atomic rename over {}", self.path.display()))?;

        *self.snapshot.lock().unwrap() = None;
        let _ = fs::remove_dir_all(self.mpu_upload_dir(&upload_id));

        let (_, new_id) = self.open_current()?;
        let new_etag = new_id.etag();
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <CompleteMultipartUploadResult>\
             <Bucket>{}</Bucket>\
             <Key>{}</Key>\
             <ETag>{}</ETag>\
             </CompleteMultipartUploadResult>",
            xml_escape(&self.basename),
            xml_escape(&self.basename),
            xml_escape(&new_etag),
        );
        Ok(Reply::bytes(200, body.into_bytes())
            .header("Content-Type", "application/xml")
            .header("ETag", &new_etag))
    }

    /// Non-multipart `PUT /<key>` — atomic whole-archive replace
    /// with `If-Match` CAS. Phase 1 scope of #160.
    fn s3_subset_put(&self, req: &mut tiny_http::Request) -> Result<Reply> {
        let if_match = req
            .headers()
            .iter()
            .find(|h| {
                h.field.as_str().as_str().eq_ignore_ascii_case("if-match")
            })
            .map(|h| normalize_etag(h.value.as_str()));

        // Serialise commits so two concurrent PUTs can't both race
        // on the atomic rename. Held across body read + validate +
        // rename, so a long upload blocks a second one.
        let _guard = self
            .commit_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Current ETag for the CAS check.
        let (_file, id) = self.open_current()?;
        let current_etag = normalize_etag(&id.etag());
        if let Some(wanted) = if_match {
            if wanted != current_etag {
                return Ok(Reply::text(
                    412,
                    &format!(
                        "s3-subset: If-Match {} doesn't match current \
                         ETag {}\n",
                        wanted, current_etag,
                    ),
                ));
            }
        }

        // Stage body to a tempfile in the archive's parent dir so
        // the atomic rename works on any POSIX filesystem.
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow!("archive has no parent dir"))?;
        let mut staging = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| {
                format!("stage body in {}", parent.display())
            })?;
        let mut body = req.as_reader();
        std::io::copy(&mut body, staging.as_file_mut())
            .context("read PUT body into staging file")?;
        staging
            .as_file_mut()
            .sync_all()
            .context("fsync staging file")?;

        // Validate: the uploaded bytes must parse as a ZIP. Rejects
        // a buggy client that uploaded non-ZIP data before we
        // overwrite the live archive.
        {
            let f = File::open(staging.path())
                .context("re-open staging to validate")?;
            let _ = Archive::open_source(Box::new(f))
                .context("validate uploaded bytes as a ZIP archive")?;
        }

        // Atomic swap. `persist` → `rename(2)`.
        staging
            .persist(&self.path)
            .map_err(|e| e.error)
            .with_context(|| {
                format!("atomic rename over {}", self.path.display())
            })?;

        // Invalidate snapshot cache so the next GET re-stats + re-
        // parses from the just-written file.
        *self.snapshot.lock().unwrap() = None;

        let (_, new_id) = self.open_current()?;
        let new_etag = new_id.etag();
        Ok(Reply::text(200, "").header("ETag", &new_etag))
    }

    fn serve_entry(
        &self,
        mut file: File,
        re: ReadEntry,
        plan: Plan,
        etag: &str,
        head_only: bool,
    ) -> Result<Reply> {
        let encrypted = re.encrypted || re.gp_flags & 1 != 0;
        if encrypted && self.password.is_none() {
            return Ok(Reply::text(
                403,
                "entry is encrypted and the server was started without --password\n",
            ));
        }
        let body_offset = re.lfh_offset + re.lfh_total_size as u64;
        if !encrypted && re.method_on_wire == 0 && re.comp_size == re.uncomp_size {
            // Stored: the entry body IS a byte range of the file.
            return serve_file_slice(file, body_offset, re.uncomp_size, plan, etag);
        }
        let (start, len) = plan.window(re.uncomp_size);
        if head_only || len == 0 {
            return Ok(plan.reply(Box::new(io::empty()), re.uncomp_size, etag));
        }

        // Compressed / encrypted: decode on a producer thread, keep the
        // bytes in [start, start+len), and stream them out.
        let total = re.uncomp_size;
        let (tx, rx) = sync_channel::<Chunk>(STREAM_CHANNEL_DEPTH);
        let password = self.password.clone();
        thread::spawn(move || {
            let mut sink = SliceSink { tx: tx.clone(), skip: start, remaining: len };
            let res = stream_entry_source_to(&mut file, &re, password.as_deref(), &mut sink);
            // Stopping early once the window is full surfaces as an
            // error from the decoder — that's success for us.
            if let Err(e) = res {
                if sink.remaining > 0 {
                    let _ = tx.send(Chunk::Err(format!("{:#}", e)));
                }
            }
        });
        // Wait for the first chunk so failures that happen before any
        // byte is produced (wrong password, unsupported method,
        // corrupt header) become a proper 500 instead of a truncated
        // 200/206.
        let first = match rx.recv() {
            Ok(Chunk::Data(d)) => d,
            Ok(Chunk::Err(e)) => bail!("decode entry: {}", e),
            Err(_) => bail!("decoder produced no data"),
        };
        let reader = ChunkReader { rx, buf: first, pos: 0 };
        Ok(plan.reply(Box::new(reader), total, etag))
    }
}

fn serve_file_slice(
    mut file: File,
    base: u64,
    total: u64,
    plan: Plan,
    etag: &str,
) -> Result<Reply> {
    let (start, len) = plan.window(total);
    file.seek(SeekFrom::Start(base + start)).context("seek archive")?;
    Ok(plan.reply(Box::new(file.take(len)), total, etag))
}

// ── Conditional + Range handling ──────────────────────────────────────────

/// Which bytes of a `total`-byte representation to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    Full,
    /// Inclusive byte range, already clamped to the representation.
    Partial { start: u64, end: u64 },
}

impl Plan {
    fn window(self, total: u64) -> (u64, u64) {
        match self {
            Plan::Full => (0, total),
            Plan::Partial { start, end } => (start, end - start + 1),
        }
    }

    fn reply(self, body: Box<dyn Read + Send>, total: u64, etag: &str) -> Reply {
        let (start, len) = self.window(total);
        let r = match self {
            Plan::Full => Reply::new(200, body, len),
            Plan::Partial { end, .. } => Reply::new(206, body, len)
                .header("Content-Range", &format!("bytes {}-{}/{}", start, end, total)),
        };
        r.header("Accept-Ranges", "bytes")
            .header("ETag", etag)
            .header("Content-Type", "application/octet-stream")
    }
}

struct Conditionals {
    range: Option<String>,
    if_match: Option<String>,
    if_none_match: Option<String>,
    if_range: Option<String>,
}

impl Conditionals {
    fn from_request(req: &tiny_http::Request) -> Self {
        let get = |name: &'static str| {
            req.headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map(|h| h.value.as_str().to_string())
        };
        Conditionals {
            range: get("Range"),
            if_match: get("If-Match"),
            if_none_match: get("If-None-Match"),
            if_range: get("If-Range"),
        }
    }

    /// Decide what to send, or short-circuit with 412 / 304 / 416.
    fn plan(&self, etag: &str, total: u64) -> std::result::Result<Plan, Reply> {
        if let Some(im) = &self.if_match {
            if !etag_list_matches(im, etag, true) {
                return Err(Reply::text(412, "archive changed (If-Match failed)\n")
                    .header("ETag", etag));
            }
        }
        if let Some(inm) = &self.if_none_match {
            if etag_list_matches(inm, etag, false) {
                return Err(Reply::empty(304).header("ETag", etag));
            }
        }
        let range_applies = match &self.if_range {
            Some(v) => v.trim() == etag,
            None => true,
        };
        let range = if range_applies { self.range.as_deref() } else { None };
        match parse_range(range, total) {
            RangeParse::Full => Ok(Plan::Full),
            RangeParse::Partial(start, end) => Ok(Plan::Partial { start, end }),
            RangeParse::Unsatisfiable => Err(Reply::text(416, "range not satisfiable\n")
                .header("Content-Range", &format!("bytes */{}", total))
                .header("Accept-Ranges", "bytes")),
        }
    }
}

/// `If-Match` uses strong comparison (a weak tag never matches);
/// `If-None-Match` uses weak comparison.
fn etag_list_matches(header: &str, etag: &str, strong: bool) -> bool {
    header.split(',').map(str::trim).any(|candidate| {
        if candidate == "*" {
            return true;
        }
        match candidate.strip_prefix("W/") {
            Some(weak) => !strong && weak == etag,
            None => candidate == etag,
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
enum RangeParse {
    Full,
    Partial(u64, u64),
    Unsatisfiable,
}

/// Single `bytes=` range per RFC 9110 §14.1.2. Anything we don't
/// understand (other units, multiple ranges, garbage) degrades to a
/// full 200 response, which is always a valid answer to a Range GET.
fn parse_range(header: Option<&str>, total: u64) -> RangeParse {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return RangeParse::Full;
    };
    if spec.contains(',') {
        return RangeParse::Full;
    }
    let Some((a, b)) = spec.trim().split_once('-') else {
        return RangeParse::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        // Suffix range: last N bytes.
        let Ok(n) = b.parse::<u64>() else { return RangeParse::Full };
        if n == 0 || total == 0 {
            return RangeParse::Unsatisfiable;
        }
        return RangeParse::Partial(total.saturating_sub(n), total - 1);
    }
    let Ok(start) = a.parse::<u64>() else { return RangeParse::Full };
    let end = if b.is_empty() {
        u64::MAX
    } else {
        match b.parse::<u64>() {
            Ok(e) if e >= start => e,
            _ => return RangeParse::Full,
        }
    };
    if start >= total {
        return RangeParse::Unsatisfiable;
    }
    RangeParse::Partial(start, end.min(total - 1))
}

// ── Response plumbing ─────────────────────────────────────────────────────

struct Reply {
    status: u16,
    headers: Vec<tiny_http::Header>,
    body: Box<dyn Read + Send>,
    len: u64,
}

impl Reply {
    fn new(status: u16, body: Box<dyn Read + Send>, len: u64) -> Self {
        Reply { status, headers: Vec::new(), body, len }
    }

    fn empty(status: u16) -> Self {
        Reply::new(status, Box::new(io::empty()), 0)
    }

    fn text(status: u16, msg: &str) -> Self {
        let bytes = msg.as_bytes().to_vec();
        let len = bytes.len() as u64;
        Reply::new(status, Box::new(io::Cursor::new(bytes)), len)
            .header("Content-Type", "text/plain; charset=utf-8")
    }

    /// Reply with an owned byte buffer. Caller sets Content-Type
    /// via `.header(...)` when it isn't the default plain text.
    fn bytes(status: u16, bytes: Vec<u8>) -> Self {
        let len = bytes.len() as u64;
        Reply::new(status, Box::new(io::Cursor::new(bytes)), len)
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        if let Ok(h) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            self.headers.push(h);
        }
        self
    }

    fn send(self, req: tiny_http::Request) -> io::Result<()> {
        // tiny_http drops the body itself for HEAD while keeping the
        // Content-Length we pass here.
        let len = usize::try_from(self.len).ok();
        let resp = tiny_http::Response::new(
            tiny_http::StatusCode(self.status),
            self.headers,
            self.body,
            len,
            None,
        )
        // We always know the exact length. Without this tiny_http
        // switches bodies > 32 KiB to chunked encoding and drops
        // Content-Length — including on HEAD, which is where
        // `HttpSource` reads the archive size from.
        .with_chunked_threshold(usize::MAX);
        req.respond(resp)
    }
}

enum Chunk {
    Data(Vec<u8>),
    Err(String),
}

/// Decoder-side writer: drops the first `skip` bytes, forwards the
/// next `remaining`, then fails the write to stop the decoder early.
struct SliceSink {
    tx: SyncSender<Chunk>,
    skip: u64,
    remaining: u64,
}

impl Write for SliceSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::Error::other("range satisfied"));
        }
        let skip = (self.skip.min(buf.len() as u64)) as usize;
        self.skip -= skip as u64;
        let rest = &buf[skip..];
        let take = (self.remaining.min(rest.len() as u64)) as usize;
        if take > 0 {
            self.tx
                .send(Chunk::Data(rest[..take].to_vec()))
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client went away"))?;
            self.remaining -= take as u64;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// HTTP-side reader over the decoder's chunks. A decode error after
/// headers went out becomes an I/O error, which makes tiny_http drop
/// the connection — the client sees a short body against the
/// advertised Content-Length rather than silently wrong bytes.
struct ChunkReader {
    rx: Receiver<Chunk>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChunkReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(Chunk::Data(d)) => {
                    self.buf = d;
                    self.pos = 0;
                }
                Ok(Chunk::Err(e)) => {
                    log!("tzip serve: decode failed mid-stream: {}", e);
                    return Err(io::Error::other(e));
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// ── URL helpers ───────────────────────────────────────────────────────────

/// Decode `%XX` escapes. `None` on a malformed escape or non-UTF-8
/// result. `+` is left alone (it's only a space in query strings).
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Escape everything outside RFC 3986 unreserved + `/` for display.
fn url_path_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// One-liner for the startup banner: a `[protocol1, protocol2]`
/// list, prefixed with "read-only" when `--read-only` forces every
/// write-capable protocol to RO. An all-RO protocol set (e.g. just
/// tzip-v1) prints as "read-only" too.
fn describe_mode(state: &ServeState) -> String {
    let names: Vec<&str> = state
        .serve_protocols
        .iter()
        .map(|p| p.name())
        .collect();
    let any_writes = !state.read_only
        && state.serve_protocols.iter().any(|p| {
            matches!(p, ServeProtocol::S3Subset | ServeProtocol::TzipMpuV1)
        });
    let mode = if any_writes { "read-write" } else { "read-only" };
    format!("{} via [{}]", mode, names.join(", "))
}

/// Normalise an ETag for comparison by stripping outer quotes.
/// Used by the S3-subset PutObject If-Match check.
fn normalize_etag(raw: &str) -> String {
    raw.trim_matches('"').to_string()
}

/// True if `name` is a safe entry name to place under a staging
/// dir — no absolute paths, no `..` components, no empty segments.
/// Guards against a malicious client escaping the per-request
/// tempdir via the URL. Not a ZIP-level security check (ZIP
/// readers handle slips at extract time).
fn is_safe_entry_name(name: &str) -> bool {
    if name.starts_with('/') {
        return false;
    }
    for seg in name.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
    }
    true
}

/// Open `archive_path`, parse CDR, return whether `entry_name`
/// exists. Used by tzip-mpu-v1 for `If-None-Match: *` and
/// pre-delete 404 checks. Not cached against the snapshot cache
/// because this is on the write path — the commit_lock already
/// serialises callers, so a fresh parse is cheap by comparison.
fn entry_exists(archive_path: &std::path::Path, entry_name: &str) -> Result<bool> {
    let f = File::open(archive_path)
        .with_context(|| format!("open {}", archive_path.display()))?;
    let arch = Archive::open_source(Box::new(f))
        .with_context(|| format!("parse {}", archive_path.display()))?;
    Ok(arch.lookup_entry_idx(entry_name).is_some())
}


/// XML-escape a string value we're interpolating into a response
/// body. Covers only the five predefined entities — enough for
/// ETags, UploadIds, and basenames.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Lower-case hex of a digest.
fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Case-insensitive header lookup — tiny_http stores the original
/// casing, callers use the lower-case canonical name.
fn header_value(req: &tiny_http::Request, name: &str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

/// Parse an `x-amz-copy-source-range` header: `bytes=START-END`
/// (inclusive, as in HTTP Range).
fn parse_copy_source_range(raw: &str) -> Result<(u64, u64)> {
    let rest = raw
        .trim()
        .strip_prefix("bytes=")
        .ok_or_else(|| anyhow!("copy-source-range must start with bytes=, got {:?}", raw))?;
    let (s, e) = rest
        .split_once('-')
        .ok_or_else(|| anyhow!("copy-source-range missing '-': {:?}", raw))?;
    let start: u64 = s
        .parse()
        .with_context(|| format!("bad copy-source-range start {:?}", s))?;
    let end: u64 = e
        .parse()
        .with_context(|| format!("bad copy-source-range end {:?}", e))?;
    Ok((start, end))
}

/// One `<Part>` entry a client lists in a CompleteMultipartUpload
/// XML body. The wire format is:
///
///     <CompleteMultipartUpload>
///       <Part><PartNumber>N</PartNumber><ETag>"abc"</ETag></Part>
///       ...
///     </CompleteMultipartUpload>
#[derive(Debug, PartialEq, Eq)]
struct RequestedPart {
    number: u32,
    etag: String,
}

/// Parse a CompleteMultipartUpload XML body into the ordered part
/// list. Rejects out-of-order partNumbers (S3 requires strictly
/// ascending) and duplicate partNumbers.
fn parse_complete_mpu_body(xml: &str) -> Result<Vec<RequestedPart>> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut parts = Vec::<RequestedPart>::new();
    let mut in_part = false;
    let mut in_part_number = false;
    let mut in_etag = false;
    let mut cur_number: Option<u32> = None;
    let mut cur_etag: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"Part" => {
                    in_part = true;
                    cur_number = None;
                    cur_etag = None;
                }
                b"PartNumber" if in_part => in_part_number = true,
                b"ETag" if in_part => in_etag = true,
                _ => {}
            },
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"Part" => {
                    in_part = false;
                    let n = cur_number
                        .ok_or_else(|| anyhow!("<Part> missing <PartNumber>"))?;
                    let et = cur_etag
                        .take()
                        .ok_or_else(|| anyhow!("<Part> missing <ETag>"))?;
                    if let Some(prev) = parts.last() {
                        if n <= prev.number {
                            bail!(
                                "CompleteMultipartUpload parts must be strictly ascending (got {} after {})",
                                n,
                                prev.number,
                            );
                        }
                    }
                    parts.push(RequestedPart { number: n, etag: et });
                }
                b"PartNumber" => in_part_number = false,
                b"ETag" => in_etag = false,
                _ => {}
            },
            Ok(Event::Text(e)) => {
                let s = e.unescape().unwrap_or_default().into_owned();
                if in_part_number {
                    cur_number = Some(s.trim().parse().with_context(|| {
                        format!("CompleteMultipartUpload <PartNumber>{}</>", s)
                    })?);
                } else if in_etag {
                    cur_etag = Some(s);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("CompleteMultipartUpload XML parse: {}", e),
            _ => {}
        }
        buf.clear();
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_forms() {
        assert_eq!(parse_range(None, 10), RangeParse::Full);
        assert_eq!(parse_range(Some("bytes=0-0"), 10), RangeParse::Partial(0, 0));
        assert_eq!(parse_range(Some("bytes=2-"), 10), RangeParse::Partial(2, 9));
        assert_eq!(parse_range(Some("bytes=2-100"), 10), RangeParse::Partial(2, 9));
        assert_eq!(parse_range(Some("bytes=-3"), 10), RangeParse::Partial(7, 9));
        assert_eq!(parse_range(Some("bytes=-30"), 10), RangeParse::Partial(0, 9));
        assert_eq!(parse_range(Some("bytes=10-"), 10), RangeParse::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-0"), 10), RangeParse::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=0-"), 0), RangeParse::Unsatisfiable);
        // Degrade-to-full cases.
        assert_eq!(parse_range(Some("bytes=5-2"), 10), RangeParse::Full);
        assert_eq!(parse_range(Some("bytes=0-1,4-5"), 10), RangeParse::Full);
        assert_eq!(parse_range(Some("items=0-1"), 10), RangeParse::Full);
        assert_eq!(parse_range(Some("bytes=x-1"), 10), RangeParse::Full);
    }

    #[test]
    fn etag_matching() {
        let tag = "\"abc\"";
        assert!(etag_list_matches("\"abc\"", tag, true));
        assert!(etag_list_matches("\"x\", \"abc\"", tag, true));
        assert!(etag_list_matches("*", tag, true));
        assert!(!etag_list_matches("W/\"abc\"", tag, true));
        assert!(etag_list_matches("W/\"abc\"", tag, false));
        assert!(!etag_list_matches("\"nope\"", tag, false));
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b/c%2Fd").as_deref(), Some("a b/c/d"));
        assert_eq!(percent_decode("caf%C3%A9").as_deref(), Some("café"));
        assert_eq!(percent_decode("bad%2"), None);
        assert_eq!(percent_decode("bad%zz"), None);
        assert_eq!(url_path_encode("my archive.zip"), "my%20archive.zip");
    }

    #[test]
    fn is_safe_entry_name_rejects_traversal() {
        // Accepted
        assert!(is_safe_entry_name("file.txt"));
        assert!(is_safe_entry_name("sub/dir/file.txt"));
        assert!(is_safe_entry_name("..foo"));
        assert!(is_safe_entry_name("foo.."));
        // Rejected
        assert!(!is_safe_entry_name(""));
        assert!(!is_safe_entry_name("/absolute"));
        assert!(!is_safe_entry_name("a/../b"));
        assert!(!is_safe_entry_name("a//b"));
        assert!(!is_safe_entry_name(".."));
        assert!(!is_safe_entry_name("./a"));
    }

    #[test]
    fn slice_sink_skips_then_stops() {
        let (tx, rx) = sync_channel(16);
        let mut sink = SliceSink { tx, skip: 3, remaining: 4 };
        assert_eq!(sink.write(b"ab").unwrap(), 2); // all skipped
        assert_eq!(sink.write(b"cdefghij").unwrap(), 8); // skip 1, take 4
        assert!(sink.write(b"k").is_err()); // window full → stop decoder
        drop(sink);
        let got: Vec<u8> = rx
            .iter()
            .flat_map(|c| match c {
                Chunk::Data(d) => d,
                Chunk::Err(_) => panic!("unexpected error chunk"),
            })
            .collect();
        assert_eq!(got, b"defg");
    }
}
