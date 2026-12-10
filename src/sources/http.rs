//! HTTP(S) archive source — `Read + Seek` backed by HTTP Range requests.
//!
//! Lets `tzip ls` / `tzip cat` / `tzip x` operate against a ZIP sitting at
//! a URL without downloading the whole thing. The ZIP format cooperates:
//! the EOCD lives at the end of the file and every entry's LFH + body is
//! independent, so three Range GETs suffice for a `cat` of one file out
//! of a 100 GB archive.
//!
//! Caches a single 256 KiB-minimum prefetch window so a CDR scan or an
//! entry body read doesn't issue a fresh GET per 8 KiB `Read::read` call.

use anyhow::{anyhow, bail, Context, Result};
use std::io::{self, Read, Seek, SeekFrom};

use super::retry::{classify_status, parse_retry_after_seconds, RetryDecision, RetryPolicy};

/// Floor on per-fetch window size. The actual window is
/// adaptive: sequential access doubles it up to `PREFETCH_MAX`
/// (see `fetch`), and a non-sequential jump resets it. Mirrors
/// the shape in `src/sources/s3.rs` so both backends have the
/// same cost profile.
const PREFETCH_MIN: u64 = 256 * 1024;

/// Ceiling on the adaptive prefetch window. See the matching
/// constant in `src/sources/s3.rs` for the sizing rationale.
const PREFETCH_MAX: u64 = 16 * 1024 * 1024;

pub struct HttpSource {
    url: String,
    agent: ureq::Agent,
    len: u64,
    pos: u64,
    cache_start: u64,
    cache: Vec<u8>,
    /// ETag (preferred) or `Last-Modified` from the opening probe,
    /// used by the index cache (Phase 6) as a content-change
    /// fingerprint. `None` when the server emits neither.
    fingerprint: Option<String>,
    /// Precondition header to send on every Range GET so a mid-run
    /// replacement of the object surfaces as HTTP 412 instead of
    /// silently mixing bytes from two versions. Derived from
    /// `fingerprint` at open time: ETag → `If-Match`, Last-Modified
    /// → `If-Unmodified-Since` (both honoured by every spec-
    /// compliant server; `If-Match` wins when an ETag is
    /// available because it's byte-content, not a timestamp).
    precondition: Option<Precondition>,
    /// Adaptive prefetch state. See the matching fields in
    /// `src/sources/s3.rs`.
    prefetch_window: u64,
    last_fetch_end: Option<u64>,
    /// #189-4.3: bounded-read hint. When `Some(n)`, the next
    /// fetch's `want` is capped at `n` so a `tzip cat` of a 1 KiB
    /// entry doesn't pull a 256 KiB prefetch window. Decremented
    /// by actual bytes fetched; cleared on `Seek`.
    read_cap: Option<u64>,
    /// Per-request retry policy (shared helper; see
    /// `sources::retry`). Honours `TZIP_RETRY_*` env vars at
    /// open time plus `Retry-After` on 429/503 responses.
    retry: RetryPolicy,
}

#[derive(Clone, Debug)]
pub(crate) enum Precondition {
    IfMatch(String),
    IfUnmodifiedSince(String),
}

impl Precondition {
    fn from_fingerprint(fp: &str) -> Self {
        if fp.starts_with('"') || fp.starts_with("W/") {
            Precondition::IfMatch(fp.to_string())
        } else {
            // Non-quoted, non-weak-prefixed → Last-Modified style.
            Precondition::IfUnmodifiedSince(fp.to_string())
        }
    }
    fn header(&self) -> (&'static str, &str) {
        match self {
            Precondition::IfMatch(v) => ("If-Match", v.as_str()),
            Precondition::IfUnmodifiedSince(v) => ("If-Unmodified-Since", v.as_str()),
        }
    }
}

/// Mirrors `S3Source::SNAPSHOT_CHANGED_MARKER`; see there for the
/// contract. Callers (grep, aggregate, query, jq) scan the error
/// chain for this substring to decide whether to bail with a
/// snapshot-changed message instead of a generic read error.
pub const SNAPSHOT_CHANGED_MARKER: &str = "tzip: remote snapshot changed mid-run";

impl HttpSource {
    /// Open an HTTP(S) archive. Probes the server for `Content-Length` and
    /// `Accept-Ranges: bytes`. Falls back to a `Range: bytes=0-0` probe if
    /// the server doesn't answer HEAD well.
    pub fn open(url: &str) -> Result<Self> {
        let agent = super::shared_agent();
        let (len, supports_ranges, fingerprint) = probe_length_and_ranges(&agent, url)?;
        if !supports_ranges {
            bail!(
                "server at {} does not support Range requests \
                 (no Accept-Ranges: bytes header and the probe returned the \
                 whole body instead of a 206 Partial Content)",
                url
            );
        }
        let precondition = fingerprint.as_deref().map(Precondition::from_fingerprint);
        Ok(Self {
            url: url.to_string(),
            agent,
            len,
            pos: 0,
            cache_start: 0,
            cache: Vec::new(),
            fingerprint,
            precondition,
            prefetch_window: PREFETCH_MIN,
            read_cap: None,
            last_fetch_end: None,
            retry: RetryPolicy::from_env(),
        })
    }

    /// Construct an `HttpSource` with a caller-supplied content length,
    /// skipping the HEAD / Range-0-0 probe. Used by extract / grep inner
    /// workers: the main thread has already opened the archive, so the
    /// length is known and every worker's own probe would be a wasted
    /// round-trip. Range-request support is assumed; if the first body
    /// fetch comes back 200-not-206 we'll fail there with the same
    /// error the probe path would have.
    pub fn open_with_len(url: &str, len: u64) -> Result<Self> {
        Self::open_with_len_and_fingerprint(url, len, None)
    }

    /// Same as `open_with_len`, but also pins the worker to the
    /// ETag / Last-Modified captured by the main-thread open —
    /// every Range GET sends `If-Match` (preferred) or
    /// `If-Unmodified-Since`, so a mid-run replacement surfaces as
    /// HTTP 412 on the first fetch instead of silently serving
    /// bytes from two versions of the resource.
    pub fn open_with_len_and_fingerprint(
        url: &str,
        len: u64,
        fingerprint: Option<String>,
    ) -> Result<Self> {
        let agent = super::shared_agent();
        let precondition = fingerprint.as_deref().map(Precondition::from_fingerprint);
        Ok(Self {
            url: url.to_string(),
            agent,
            len,
            pos: 0,
            cache_start: 0,
            cache: Vec::new(),
            fingerprint,
            precondition,
            prefetch_window: PREFETCH_MIN,
            read_cap: None,
            last_fetch_end: None,
            retry: RetryPolicy::from_env(),
        })
    }

    /// URL this source was opened against. Used by Phase 6 cache
    /// code to derive the archive ID.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// ETag / Last-Modified captured at open time. `None` if the
    /// server didn't emit either (or we came in via
    /// `open_with_len`'s cold path).
    pub fn fingerprint(&self) -> Option<&str> {
        self.fingerprint.as_deref()
    }

    fn fetch(&mut self, start: u64, min_len: u64) -> io::Result<()> {
        if start >= self.len {
            self.cache_start = start;
            self.cache.clear();
            return Ok(());
        }
        // Adaptive prefetch — see `src/sources/s3.rs::fetch` for
        // the rationale. Sequential access doubles the window;
        // non-sequential resets it to the floor.
        if self.last_fetch_end == Some(start) {
            self.prefetch_window = (self.prefetch_window * 2).min(PREFETCH_MAX);
        } else {
            self.prefetch_window = PREFETCH_MIN;
        }
        let mut want = min_len.max(self.prefetch_window);
        // #189-4.3: bounded-read hint caps the fetch so a
        // `tzip cat` of a small entry pulls close to its size, not
        // the 256 KiB prefetch floor.
        if let Some(cap) = self.read_cap {
            want = want.min(cap);
        }
        let end = (start + want).min(self.len);
        self.last_fetch_end = Some(end);
        // Consume the cap by the actual fetched range.
        if let Some(cap) = &mut self.read_cap {
            let consumed = end - start;
            *cap = cap.saturating_sub(consumed);
            if *cap == 0 {
                self.read_cap = None;
            }
        }
        let range = format!("bytes={}-{}", start, end - 1);
        // Shared retry policy — see `sources::retry` for classification,
        // backoff, and Retry-After handling. Same rules as S3Source.
        let max_attempts = self.retry.max_attempts;
        let mut last_err: Option<io::Error> = None;
        for attempt in 0u32..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            if attempt > 0 {
                std::thread::sleep(self.retry.backoff(attempt - 1));
            }
            let mut req = self.agent.get(&self.url).set("Range", &range);
            if let Some(ref p) = self.precondition {
                let (name, value) = p.header();
                req = req.set(name, value);
            }
            match req.call() {
                Ok(resp) => {
                    let status = resp.status();
                    if status == 200 || status == 206 {
                        let mut buf: Vec<u8> = Vec::with_capacity((end - start) as usize);
                        resp.into_reader().read_to_end(&mut buf)?;
                        if buf.is_empty() {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                format!("empty response body for Range {}", range),
                            ));
                        }
                        self.cache_start = start;
                        self.cache = buf;
                        return Ok(());
                    }
                    let retry_after = resp
                        .header("Retry-After")
                        .and_then(parse_retry_after_seconds);
                    match classify_status(
                        status,
                        retry_after,
                        &self.retry,
                        attempt,
                        is_last,
                        &format!("HTTP Range GET {}", range),
                    ) {
                        RetryDecision::Retry(sleep) => {
                            last_err = Some(io::Error::new(
                                io::ErrorKind::Other,
                                format!("unexpected status {} for Range GET", status),
                            ));
                            std::thread::sleep(sleep);
                            continue;
                        }
                        RetryDecision::Terminal(msg) => {
                            return Err(io::Error::new(io::ErrorKind::Other, msg));
                        }
                    }
                }
                Err(ureq::Error::Status(412, _)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        format!(
                            "{} (fingerprint {} no longer matches on {})",
                            SNAPSHOT_CHANGED_MARKER,
                            self.fingerprint.as_deref().unwrap_or("?"),
                            self.url,
                        ),
                    ));
                }
                Err(ureq::Error::Status(status, resp)) => {
                    let retry_after = resp
                        .header("Retry-After")
                        .and_then(parse_retry_after_seconds);
                    match classify_status(
                        status,
                        retry_after,
                        &self.retry,
                        attempt,
                        is_last,
                        &format!("HTTP Range GET {}", range),
                    ) {
                        RetryDecision::Retry(sleep) => {
                            last_err = Some(io::Error::new(
                                io::ErrorKind::Other,
                                format!("unexpected status {} for Range GET", status),
                            ));
                            std::thread::sleep(sleep);
                            continue;
                        }
                        RetryDecision::Terminal(msg) => {
                            return Err(io::Error::new(io::ErrorKind::Other, msg));
                        }
                    }
                }
                Err(e) => {
                    last_err = Some(ureq_to_io(e));
                    if is_last {
                        break;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::Other, "HTTP Range GET failed after retries")
        }))
    }
}

impl Read for HttpSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        // Cache hit?
        if self.pos >= self.cache_start {
            let rel = (self.pos - self.cache_start) as usize;
            if rel < self.cache.len() {
                let avail = &self.cache[rel..];
                let n = avail.len().min(out.len());
                out[..n].copy_from_slice(&avail[..n]);
                self.pos += n as u64;
                return Ok(n);
            }
        }
        // Miss: fetch a window starting at pos, then retry from the cache.
        self.fetch(self.pos, out.len() as u64)?;
        if self.cache.is_empty() {
            return Ok(0);
        }
        let rel = (self.pos - self.cache_start) as usize;
        let avail = &self.cache[rel..];
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos: i64 = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(n) => self.len as i64 + n,
            SeekFrom::Current(n) => self.pos as i64 + n,
        };
        if new_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to negative offset",
            ));
        }
        self.pos = new_pos as u64;
        // #189-4.3: any Seek invalidates the bounded-read hint.
        // Callers re-hint before the next bounded read.
        self.read_cap = None;
        Ok(self.pos)
    }
}

impl crate::sources::ReadSeek for HttpSource {
    fn hint_bounded_read(&mut self, len: u64) {
        // `0` clears the hint; anything positive sets a cap the
        // next fetch (and following fetches until exhausted or a
        // Seek) will respect. See `fetch`.
        self.read_cap = if len == 0 { None } else { Some(len) };
    }
}

// ── helpers ───────────────────────────────────────────────────────────────

fn probe_length_and_ranges(
    agent: &ureq::Agent,
    url: &str,
) -> Result<(u64, bool, Option<String>)> {
    // HEAD first.
    match agent.head(url).call() {
        Ok(resp) => {
            let len = resp
                .header("Content-Length")
                .and_then(|s| s.parse::<u64>().ok());
            let accepts = resp
                .header("Accept-Ranges")
                .map(|s| s.to_ascii_lowercase());
            let supports_ranges = accepts.as_deref().map(|s| s.contains("bytes")).unwrap_or(false);
            let fingerprint = pick_fingerprint(&resp);
            if let Some(len) = len {
                return Ok((len, supports_ranges, fingerprint));
            }
        }
        Err(e) => {
            // Some servers refuse HEAD. Fall through to Range probe.
            if let ureq::Error::Status(405, _) | ureq::Error::Status(501, _) = e {
                // fine, try range probe
            } else {
                return Err(anyhow!(e)).with_context(|| format!("HEAD {}", url));
            }
        }
    }

    // Range probe: fetch first byte and read Content-Range: bytes 0-0/LEN.
    let resp = agent
        .get(url)
        .set("Range", "bytes=0-0")
        .call()
        .map_err(|e| anyhow!(e))
        .with_context(|| format!("Range probe GET {}", url))?;
    let status = resp.status();
    if status == 200 {
        // Server ignored our Range header and returned the whole body.
        // That's a "no Range support" signal.
        return Ok((0, false, None));
    }
    if status != 206 {
        bail!("unexpected status {} on Range probe for {}", status, url);
    }
    let fingerprint = pick_fingerprint(&resp);
    let content_range = resp
        .header("Content-Range")
        .ok_or_else(|| anyhow!("206 without Content-Range from {}", url))?
        .to_string();
    // Format: "bytes 0-0/12345" (or "bytes 0-0/*")
    let total = content_range
        .split('/')
        .nth(1)
        .and_then(|t| t.parse::<u64>().ok())
        .ok_or_else(|| anyhow!("could not parse Content-Range {:?}", content_range))?;
    Ok((total, true, fingerprint))
}

/// Pick the strongest "did the archive change" fingerprint the
/// server exposed. ETag is byte-content, `Last-Modified` is a
/// coarser timestamp — either works as a cache-invalidation key,
/// since any change we care about moves both.
fn pick_fingerprint(resp: &ureq::Response) -> Option<String> {
    if let Some(e) = resp.header("ETag") {
        return Some(e.to_string());
    }
    if let Some(m) = resp.header("Last-Modified") {
        return Some(m.to_string());
    }
    None
}

fn ureq_to_io(e: ureq::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, e)
}
