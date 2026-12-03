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
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::UNIX_EPOCH;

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
/// three-adapter plan — v1 lands `TzipV1` + `S3Subset`; WebDAV
/// tracks as follow-up.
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
}

impl ServeProtocol {
    /// Case-insensitive parse from the CLI `--serve-protocol` flag.
    pub fn parse(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "tzip-v1" | "tzip_v1" | "tzip" | "v1" => Ok(Self::TzipV1),
            "s3-subset" | "s3_subset" | "s3" => Ok(Self::S3Subset),
            other => bail!(
                "unknown --serve-protocol {:?}; known protocols: tzip-v1, s3-subset",
                other
            ),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::TzipV1 => "tzip-v1",
            Self::S3Subset => "s3-subset",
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
    });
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

        // Write-side dispatch, inlined per protocol. Each enabled
        // protocol gets a chance to claim the request before the
        // read-side dispatcher runs (which would reject it as 405).
        if self.writes_enabled(ServeProtocol::S3Subset)
            && req.method() == &tiny_http::Method::Put
        {
            let reply = self.s3_subset_put(&mut req).unwrap_or_else(|e| {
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

    fn build_reply(&self, req: &tiny_http::Request) -> Result<Reply> {
        use tiny_http::Method;
        // Allow-list the verbs any enabled protocol uses for reads
        // (GET/HEAD always; PUT only when s3-subset is enabled and
        // writes aren't forced off — but PUT is claimed earlier in
        // `handle()`, so by the time we're here the only thing to
        // allow is GET/HEAD).
        if !matches!(req.method(), Method::Get | Method::Head) {
            let allow = if self.writes_enabled(ServeProtocol::S3Subset) {
                "GET, HEAD, PUT"
            } else {
                "GET, HEAD"
            };
            return Ok(Reply::text(405, "method not allowed\n").header("Allow", allow));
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
    /// a mismatch returns 412 without touching anything.
    ///
    /// Phase 2 will extend this with multipart verbs (`CreateMPU`,
    /// `UploadPart`, `UploadPartCopy`, `CompleteMPU`, `AbortMPU`,
    /// `ListParts`) so large archives can commit without re-pushing
    /// the whole file each time.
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
        && state
            .serve_protocols
            .iter()
            .any(|p| matches!(p, ServeProtocol::S3Subset));
    let mode = if any_writes { "read-write" } else { "read-only" };
    format!("{} via [{}]", mode, names.join(", "))
}

/// Normalise an ETag for comparison by stripping outer quotes.
/// Used by the S3-subset PutObject If-Match check.
fn normalize_etag(raw: &str) -> String {
    raw.trim_matches('"').to_string()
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
