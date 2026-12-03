//! `tzip u` / mount commit for an HTTP(S) archive served by
//! `tzip serve --serve-protocol s3-subset`. The client half of
//! #160.
//!
//! Two paths:
//!
//! - **MPU (phase 3b)** — the fast path. Routes through
//!   `update_s3::run_update_http_serve_mpu`, which is the same
//!   orchestration that drives real `s3://` archives: parse the
//!   remote CDR, encode a new tail locally, then one multipart
//!   upload that `UploadPartCopy`s the kept prefix server-side
//!   and `UploadPart`s the new tail. Only the new bytes cross
//!   the client. Requires: no `--atomic`, no `--sort`, append
//!   or delete only. If the server-side MPU happens to reject
//!   the request anyway, we fall back to the PUT path with a
//!   clear warning.
//! - **PUT (phase 3a fallback)** — the slow but universal path.
//!   Download → run the standard local update → PUT the whole
//!   result back with `If-Match`. Takes over when MPU can't be
//!   used (e.g. `--atomic`, `--sort`).

use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::Path;

use crate::options::Options;

/// True when the archive path is an HTTP(S) URL rather than a
/// local file. Used by the commit dispatcher in
/// `src/mount/vfs.rs` and `src/main.rs`.
pub fn is_http_archive(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with("http://") || s.starts_with("https://")
}

/// Commit `opts` against an HTTP(S) archive served by
/// `tzip serve --serve-protocol s3-subset`.
///
/// Dispatches to the fast MPU path (`update_s3::
/// run_update_http_serve_mpu`) when `opts` are compatible with
/// it (no `--atomic`, no `--sort`), falling back to the
/// whole-archive PUT path otherwise.
pub fn run_update_http_serve(opts: Options) -> Result<()> {
    if !opts.atomic && !opts.sort {
        return crate::update_s3::run_update_http_serve_mpu(opts);
    }
    run_update_http_serve_put(opts)
}

/// Whole-archive PUT fallback. Download → local update → PUT
/// with `If-Match`. Used when MPU can't be: `--atomic` or
/// `--sort` on the CLI.
fn run_update_http_serve_put(mut opts: Options) -> Result<()> {
    let url = opts.archive.to_string_lossy().to_string();
    if !is_http_archive(&opts.archive) {
        bail!("not an http(s) URL: {}", url);
    }

    let agent = ureq::AgentBuilder::new().build();

    // 1. Capture current ETag for the CAS.
    let head = agent
        .head(&url)
        .call()
        .with_context(|| format!("HEAD {}", url))?;
    let etag = head
        .header("ETag")
        .map(|s| s.to_string())
        .ok_or_else(|| {
            anyhow!(
                "HTTP archive {} returned no ETag on HEAD; cannot do \
                 conditional PUT. tzip serve always sets a strong ETag — \
                 is the server behind a proxy stripping it?",
                url
            )
        })?;

    // 2. Download the whole archive into a sibling tempfile.
    let staging = tempfile::tempdir().context("create http update staging dir")?;
    let local_path = staging.path().join("archive.zip");
    {
        let resp = agent
            .get(&url)
            .call()
            .with_context(|| format!("GET {}", url))?;
        let mut out = fs::File::create(&local_path)
            .with_context(|| format!("create {}", local_path.display()))?;
        std::io::copy(&mut resp.into_reader(), &mut out)
            .with_context(|| format!("download {} to local staging", url))?;
    }

    // 3. Run the local update path against the downloaded copy.
    //    `run_update` rewrites in place (atomic rename inside the
    //    tempdir); the result lives at `local_path` when it
    //    returns.
    opts.archive = local_path.clone();
    crate::update::run_update(opts)
        .context("run local update on downloaded HTTP archive")?;

    // 4. PUT the rewritten bytes back with If-Match for CAS.
    let updated = fs::read(&local_path)
        .with_context(|| format!("read updated local {}", local_path.display()))?;
    let put_resp = agent.put(&url).set("If-Match", &etag).send_bytes(&updated);
    match put_resp {
        Ok(r) if r.status() == 200 => Ok(()),
        Ok(r) => bail!(
            "PUT {} returned status {} — server may not accept S3-subset PUT. \
             Start it with `--serve-protocol s3-subset` (and no `--read-only`).",
            url,
            r.status()
        ),
        Err(ureq::Error::Status(412, _)) => bail!(
            "PUT {} returned 412 Precondition Failed — the archive was \
             replaced between our GET and PUT. Re-run the commit; the \
             client will re-download the latest snapshot.",
            url
        ),
        Err(ureq::Error::Status(405, _)) => bail!(
            "PUT {} returned 405 Method Not Allowed — the server isn't \
             accepting writes. Start it with `--serve-protocol s3-subset` \
             (and without `--read-only`).",
            url
        ),
        Err(e) => bail!("PUT {}: {}", url, e),
    }
}
