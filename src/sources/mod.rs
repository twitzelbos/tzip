//! Backing-storage sources for `tzip ls` / `cat` / `x`. The archive parser
//! and per-entry byte range reader both work against a single `ReadSeek`
//! trait, so a local `File`, an HTTP(S) URL, or an S3 object can all be
//! swapped in without changing the parsing or decryption pipeline.
//!
//! - `http` — HTTPS/HTTP source via `ureq` and `Range` headers.
//! - `s3`   — S3 source via hand-rolled SigV4 + `ureq`.
//! - `sigv4` — AWS SigV4 request signer (shared with any future AWS backend).
//!
//! All HTTP(S) / S3 sources share a single process-wide `ureq::Agent`
//! via `shared_agent()`. ureq's Agent is internally reference-counted
//! and owns the keep-alive pool, so cloning it (what `shared_agent()`
//! returns on every call) hands every worker thread the same pool.
//! A multi-worker remote extract or grep now pays the TLS handshake
//! once, not once-per-worker. That's what the Phase 6 design doc
//! meant by "HTTP/2 persistent connection pool so cold-fetches don't
//! pay TLS handshake per request" — ureq is HTTP/1.1, but its
//! keep-alive pool covers the same practical ground when it's
//! actually shared.

use std::sync::OnceLock;
use std::time::Duration;

pub mod http;
pub mod multidisk;
pub(crate) mod retry;
pub mod s3;
pub mod s3_list;
pub mod s3_write;
pub mod sigv4;

/// Lazily-initialised process-global HTTP agent. ureq's `Agent` is an
/// `Arc`-wrapped pool handle internally, so `clone()` hands out the
/// same underlying connection pool to every caller — exactly the
/// "share TLS sessions across workers" property we want.
///
/// 60-second timeout matches what every source used to set
/// individually.
pub fn shared_agent() -> ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(60))
                .user_agent(&format!("tzip/{}", env!("CARGO_PKG_VERSION")))
                .build()
        })
        .clone()
}

/// The combined `Read + Seek + Send` trait our archive sources expose. All
/// three (local file, HTTP range source, S3 range source) implement this.
/// `Send` so the source can be used from worker threads in Phase H1 fan-out.
pub trait ReadSeek: std::io::Read + std::io::Seek + Send {
    /// #189-4.3: hint that the next `len` bytes starting at the
    /// current position are a bounded read — the caller intends to
    /// consume exactly `len` bytes and then seek elsewhere (or
    /// close). Remote sources use this to cap their adaptive
    /// prefetch window so a `tzip cat` of a 1 KiB entry doesn't
    /// pull the default 256 KiB. Local file sources default to a
    /// no-op since seeks on them are free.
    ///
    /// The hint is cleared on the next `Seek` (whether the caller
    /// read the full `len` or not). Calling with `len == 0` clears
    /// the hint explicitly.
    fn hint_bounded_read(&mut self, _len: u64) {}
}

// Local file: no-op default. Seeks on an open fd are free; there's
// no prefetch window to cap.
impl ReadSeek for std::fs::File {}

// Multi-disk source: same no-op default. Reads fan out across
// multiple file handles; no in-process prefetch.
impl ReadSeek for crate::sources::multidisk::MultiDiskSource {}

// In-memory Cursor (test fixtures). Read/Seek is already O(1) on
// a byte buffer; nothing to hint.
impl<T: AsRef<[u8]> + Send> ReadSeek for std::io::Cursor<T> {}
