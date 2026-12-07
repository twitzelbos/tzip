//! Resumable chunked upload — #160 Phase 4b. Lets clients
//! upload one entry in chunks and resume after a mid-stream
//! crash without re-sending committed bytes.
//!
//! Wire protocol (under `tzip-mpu-v1`'s `--serve-protocol`
//! gate):
//!
//! - `POST   /<archive>/_resumable`                  → start a session; returns `X-Tzip-Session-Id`
//! - `PATCH  /<archive>/_resumable/<id>`             → append a chunk; `Content-Range: bytes X-Y/*` must start at the server's current committed offset
//! - `GET    /<archive>/_resumable/<id>`             → query `X-Tzip-Committed-Offset`
//! - `POST   /<archive>/_resumable/<id>/complete`    → finalize: promote the staged body into an archive entry, honoring `X-Tzip-Entry-Name` + optional `If-Match`
//! - `DELETE /<archive>/_resumable/<id>`             → abort; drops the session + staging dir
//!
//! Sessions live on disk under
//! `<archive-parent>/.tzip-serve-resumable/<id>/body`. Server
//! restart drops them (clients see a fresh 404 on their next
//! PATCH/GET and start over); long-running stale cleanup is a
//! follow-up.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use rand::RngCore;

use super::helpers::{entry_exists, header_value, is_safe_entry_name};
use super::{Reply, ServeProtocol, ServeState};

/// One in-flight resumable upload session. Body bytes live on
/// disk; the registry only tracks committed offset + metadata.
#[derive(Debug)]
pub(super) struct ResumableSession {
    /// Bytes successfully committed so far. The next PATCH must
    /// start at exactly this offset or the server rejects it
    /// with 409 (and surfaces the actual offset so the client
    /// can seek forward).
    pub(super) committed_offset: u64,
    /// Wall-clock creation time — recorded for a future stale-
    /// session cleanup pass. Not used yet.
    #[allow(dead_code)]
    pub(super) created_at: SystemTime,
}

/// Mutex-guarded registry keyed by opaque session id.
pub(super) type ResumableRegistry = Mutex<HashMap<String, ResumableSession>>;

/// Default max in-flight session age — 24h, matching the
/// conventional S3 MPU abandonment window.
const DEFAULT_MAX_SESSION_AGE_SECS: u64 = 24 * 3600;

/// Env-var `TZIP_SERVE_GC_MAX_AGE_SECS` lets operators (and
/// integration tests) override the default. Tests set it to `0`
/// to force immediate reap of every in-flight session.
pub(super) fn max_session_age() -> Duration {
    let secs = std::env::var("TZIP_SERVE_GC_MAX_AGE_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_SESSION_AGE_SECS);
    Duration::from_secs(secs)
}

/// Generate a 32-char hex session id. Same shape as the
/// s3-subset upload ids so logging looks consistent.
fn fresh_session_id() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in &bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

impl ServeState {
    /// Dispatch under the `/_resumable[/…]` sub-namespace. `rest`
    /// is everything after the `_resumable` literal (`""` for the
    /// base URL, `/<id>` for a session, `/<id>/complete` for the
    /// terminal verb). Called by `tzip_mpu_v1_dispatch` in mod.rs.
    pub(super) fn tzip_mpu_v1_resumable_dispatch(
        &self,
        method: &tiny_http::Method,
        rest: &str,
        req: &mut tiny_http::Request,
    ) -> Result<Reply> {
        use tiny_http::Method;
        let rest = rest.trim_start_matches('/').trim_end_matches('/');
        if rest.is_empty() {
            return match method {
                Method::Post => self.resumable_start(req),
                _ => Ok(Reply::text(405, "resumable base supports POST only\n")
                    .header("Allow", "POST")),
            };
        }
        let (id, suffix) = match rest.split_once('/') {
            Some((i, s)) => (i, s),
            None => (rest, ""),
        };
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(Reply::text(400, "resumable: session id must be hex\n"));
        }
        match (method, suffix) {
            (Method::NonStandard(s), "") if s.as_str().eq_ignore_ascii_case("PATCH") => {
                self.resumable_patch(req, id)
            }
            (Method::Patch, "") => self.resumable_patch(req, id),
            (Method::Get, "") => self.resumable_query(id),
            (Method::Delete, "") => self.resumable_abort(id),
            (Method::Post, "complete") => self.resumable_complete(req, id),
            _ => Ok(Reply::text(
                405,
                "resumable: supported verbs are GET, PATCH, DELETE, and POST /complete\n",
            )
            .header("Allow", "GET, PATCH, DELETE")),
        }
    }

    /// Base staging dir for resumable upload bodies. Sibling to
    /// the archive so Complete's rename stays on one FS.
    pub(super) fn resumable_dir(&self) -> PathBuf {
        let parent = self
            .path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        parent.join(".tzip-serve-resumable")
    }

    pub(super) fn resumable_session_dir(&self, id: &str) -> PathBuf {
        self.resumable_dir().join(id)
    }

    fn resumable_body_path(&self, id: &str) -> PathBuf {
        self.resumable_session_dir(id).join("body")
    }

    /// Reap s3-subset MPUs whose `created_at` is older than
    /// `max_session_age()` — shared threshold with resumable
    /// sessions. Called opportunistically on every
    /// CreateMultipartUpload.
    pub(super) fn gc_stale_mpu_uploads(&self) {
        let cutoff = match SystemTime::now().checked_sub(max_session_age()) {
            Some(t) => t,
            None => return,
        };
        let stale_ids: Vec<String> = {
            let map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|(_, u)| u.created_at < cutoff)
                .map(|(id, _)| id.clone())
                .collect()
        };
        if stale_ids.is_empty() {
            return;
        }
        let mut map = self.mpu.lock().unwrap_or_else(|e| e.into_inner());
        for id in &stale_ids {
            map.remove(id);
        }
        drop(map);
        for id in &stale_ids {
            let _ = fs::remove_dir_all(self.mpu_upload_dir(id));
        }
    }

    /// Walk the in-flight session registry + drop any whose
    /// `created_at` is older than `max_session_age()`. Called
    /// opportunistically on every `resumable_start`; a long-
    /// running server that accrues abandoned uploads would
    /// otherwise leak staging dirs forever.
    pub(super) fn gc_stale_resumable_sessions(&self) {
        let cutoff = match SystemTime::now().checked_sub(max_session_age()) {
            Some(t) => t,
            None => return,
        };
        let stale_ids: Vec<String> = {
            let reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
            reg.iter()
                .filter(|(_, s)| s.created_at < cutoff)
                .map(|(id, _)| id.clone())
                .collect()
        };
        if stale_ids.is_empty() {
            return;
        }
        let mut reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
        for id in &stale_ids {
            reg.remove(id);
        }
        drop(reg);
        for id in &stale_ids {
            let _ = fs::remove_dir_all(self.resumable_session_dir(id));
        }
    }

    /// `POST /<archive>/_resumable` — start a new session.
    ///
    /// Also opportunistically GCs resumable sessions older than
    /// `max_session_age()`. A long-running server that accrues
    /// abandoned uploads otherwise would leak staging dirs
    /// forever; this keeps disk usage bounded.
    pub(super) fn resumable_start(
        &self,
        _req: &mut tiny_http::Request,
    ) -> Result<Reply> {
        if !self.writes_enabled(ServeProtocol::TzipMpuV1) {
            return Ok(Reply::text(405, "tzip serve: tzip-mpu-v1 is read-only\n"));
        }
        self.gc_stale_resumable_sessions();

        let id = fresh_session_id();
        let dir = self.resumable_session_dir(&id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
        // Touch the body file so later PATCH opens for append.
        let _ = File::create(dir.join("body"))
            .with_context(|| format!("create body in {}", dir.display()))?;

        let mut reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
        reg.insert(
            id.clone(),
            ResumableSession {
                committed_offset: 0,
                created_at: SystemTime::now(),
            },
        );
        drop(reg);

        Ok(Reply::text(201, &format!("session {}\n", id))
            .header("X-Tzip-Session-Id", &id)
            .header("X-Tzip-Committed-Offset", "0"))
    }

    /// `PATCH /<archive>/_resumable/<id>` — append a chunk at the
    /// current committed offset.
    pub(super) fn resumable_patch(
        &self,
        req: &mut tiny_http::Request,
        id: &str,
    ) -> Result<Reply> {
        if !self.writes_enabled(ServeProtocol::TzipMpuV1) {
            return Ok(Reply::text(405, "tzip serve: tzip-mpu-v1 is read-only\n"));
        }
        let (want_start, _want_end) = match header_value(req, "content-range") {
            Some(cr) => match parse_content_range(&cr) {
                Ok(pair) => pair,
                Err(e) => return Ok(Reply::text(400, &format!("{}\n", e))),
            },
            None => {
                return Ok(Reply::text(
                    400,
                    "resumable PATCH requires a Content-Range: bytes X-Y/* header\n",
                ));
            }
        };

        // Snapshot committed offset under the lock, but don't
        // hold the lock across the body write.
        let current = {
            let reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
            match reg.get(id) {
                Some(s) => s.committed_offset,
                None => {
                    return Ok(Reply::text(
                        404,
                        &format!("resumable: no such session {}\n", id),
                    ));
                }
            }
        };
        if want_start != current {
            return Ok(Reply::text(
                409,
                &format!(
                    "resumable: Content-Range starts at {}, server committed up to {}\n",
                    want_start, current,
                ),
            )
            .header("X-Tzip-Committed-Offset", &current.to_string()));
        }

        // Open body file for append (seek to current, write, flush).
        let body_path = self.resumable_body_path(id);
        let mut f = OpenOptions::new()
            .write(true)
            .open(&body_path)
            .with_context(|| format!("open {}", body_path.display()))?;
        f.seek(SeekFrom::Start(current))
            .with_context(|| format!("seek {} to {}", body_path.display(), current))?;
        let written = std::io::copy(req.as_reader(), &mut f)
            .with_context(|| format!("stream body to {}", body_path.display()))?;
        f.sync_all().context("fsync resumable body")?;
        drop(f);

        let new_offset = current + written;
        // Re-acquire lock to publish the new offset.
        {
            let mut reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = reg.get_mut(id) {
                s.committed_offset = new_offset;
            } else {
                // Session was aborted between our read + write;
                // surface that to the client as 404.
                return Ok(Reply::text(
                    404,
                    &format!("resumable: session {} was aborted\n", id),
                ));
            }
        }

        Ok(Reply::text(200, &format!("committed {}\n", new_offset))
            .header("X-Tzip-Session-Id", id)
            .header("X-Tzip-Committed-Offset", &new_offset.to_string()))
    }

    /// `GET /<archive>/_resumable/<id>` — query the current
    /// committed offset. Used by clients to resume after a
    /// client-side crash (where the last PATCH response was lost).
    pub(super) fn resumable_query(&self, id: &str) -> Result<Reply> {
        let reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
        match reg.get(id) {
            Some(s) => Ok(Reply::text(200, &format!("committed {}\n", s.committed_offset))
                .header("X-Tzip-Session-Id", id)
                .header(
                    "X-Tzip-Committed-Offset",
                    &s.committed_offset.to_string(),
                )),
            None => Ok(Reply::text(
                404,
                &format!("resumable: no such session {}\n", id),
            )),
        }
    }

    /// `POST /<archive>/_resumable/<id>/complete` — finalize:
    /// promote the staged body into an archive entry named by
    /// `X-Tzip-Entry-Name`. Honors `If-Match`.
    pub(super) fn resumable_complete(
        &self,
        req: &mut tiny_http::Request,
        id: &str,
    ) -> Result<Reply> {
        if !self.writes_enabled(ServeProtocol::TzipMpuV1) {
            return Ok(Reply::text(405, "tzip serve: tzip-mpu-v1 is read-only\n"));
        }
        let entry_name = match header_value(req, "x-tzip-entry-name") {
            Some(n) if !n.trim().is_empty() => n.trim().to_string(),
            _ => {
                return Ok(Reply::text(
                    400,
                    "resumable complete: X-Tzip-Entry-Name header is required\n",
                ));
            }
        };
        if !is_safe_entry_name(&entry_name) {
            return Ok(Reply::text(
                400,
                "resumable complete: X-Tzip-Entry-Name must not contain '..' or empty segments\n",
            ));
        }
        let if_match = header_value(req, "if-match").map(|v| v.trim_matches('"').to_string());

        // Serialise against other commits.
        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());

        let (_f, id_fid) = self.open_current()?;
        let current_etag = id_fid.etag();
        let current_etag_norm = current_etag.trim_matches('"').to_string();
        if let Some(wanted) = &if_match {
            if wanted != &current_etag_norm {
                return Ok(Reply::text(
                    412,
                    &format!(
                        "resumable complete: If-Match {} doesn't match current ETag {}\n",
                        wanted, current_etag_norm,
                    ),
                ));
            }
        }

        // Pop the session out; Complete is terminal.
        let _session = {
            let mut reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
            match reg.remove(id) {
                Some(s) => s,
                None => {
                    return Ok(Reply::text(
                        404,
                        &format!("resumable: no such session {}\n", id),
                    ));
                }
            }
        };

        let body_path = self.resumable_body_path(id);
        if !body_path.exists() {
            bail!("resumable complete: body file missing for session {}", id);
        }

        // If-None-Match: * style would need an exists() probe —
        // not supported in v1 for resumable.
        let _ = entry_exists; // keep the import warning quiet for symmetry

        // Build a one-file staging dir where the body file is
        // placed at the entry name, so run_update picks it up at
        // the right archive-relative path.
        let staging = tempfile::tempdir()
            .context("create resumable complete staging dir")?;
        let dest = staging.path().join(&entry_name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("create staging parent {}", parent.display())
            })?;
        }
        // Rename (same FS) if possible; fall back to copy.
        if fs::rename(&body_path, &dest).is_err() {
            fs::copy(&body_path, &dest)
                .with_context(|| {
                    format!(
                        "copy {} -> {}",
                        body_path.display(),
                        dest.display()
                    )
                })?;
        }

        let opts = self.build_update_opts(
            staging.path().to_path_buf(),
            Vec::new(),
        );
        crate::walker::with_empty_archive_prefix(|| crate::update::run_update(opts))
            .context("run local update for resumable complete")?;

        // Invalidate snapshot + clean up on-disk session dir.
        *self.snapshot.lock().unwrap() = None;
        let _ = fs::remove_dir_all(self.resumable_session_dir(id));

        let (_, new_id) = self.open_current()?;
        let new_etag = new_id.etag();
        Ok(Reply::text(
            200,
            &format!("completed {:?} as entry {:?}\n", id, entry_name),
        )
        .header("ETag", &new_etag))
    }

    /// `DELETE /<archive>/_resumable/<id>` — abort. Idempotent;
    /// deleting an unknown session returns 204 too.
    pub(super) fn resumable_abort(&self, id: &str) -> Result<Reply> {
        {
            let mut reg = self.resumable.lock().unwrap_or_else(|e| e.into_inner());
            reg.remove(id);
        }
        let _ = fs::remove_dir_all(self.resumable_session_dir(id));
        Ok(Reply::empty(204))
    }
}

/// Parse an HTTP `Content-Range: bytes START-END/*` header.
/// Returns (start, end) inclusive. We tolerate `/<total>` or
/// `/*` for the trailing total.
fn parse_content_range(raw: &str) -> Result<(u64, u64)> {
    let rest = raw
        .trim()
        .strip_prefix("bytes ")
        .ok_or_else(|| anyhow!("Content-Range must start with 'bytes ', got {:?}", raw))?;
    let (range, _total) = rest
        .split_once('/')
        .ok_or_else(|| anyhow!("Content-Range missing '/': {:?}", raw))?;
    let (s, e) = range
        .split_once('-')
        .ok_or_else(|| anyhow!("Content-Range missing '-' between start and end: {:?}", raw))?;
    let start: u64 = s
        .parse()
        .with_context(|| format!("bad Content-Range start {:?}", s))?;
    let end: u64 = e
        .parse()
        .with_context(|| format!("bad Content-Range end {:?}", e))?;
    Ok((start, end))
}

/// Pub reply constructor since we use it via `Reply::empty(204)`.
/// Nothing to add here — kept for doc symmetry with helpers.
#[cfg(test)]
mod tests {
    use super::parse_content_range;

    #[test]
    fn parse_content_range_basic() {
        assert_eq!(parse_content_range("bytes 0-99/*").unwrap(), (0, 99));
        assert_eq!(parse_content_range("bytes 100-199/200").unwrap(), (100, 199));
        assert!(parse_content_range("items 0-99/*").is_err());
        assert!(parse_content_range("bytes 0-99").is_err());
        assert!(parse_content_range("bytes 0/*").is_err());
    }
}
