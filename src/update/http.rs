//! `tzip u` / mount commit for an HTTP(S) archive served by
//! `tzip serve --serve-protocol s3-subset`. The client half of
//! #160 Phase 3.
//!
//! Minimal implementation ("Phase 3a"): download the current
//! archive to a local tempfile, run the standard local update
//! against it, then PUT the result back to the serve endpoint
//! with `If-Match` for atomic CAS. A concurrent writer turns
//! into a clean 412 Precondition Failed.
//!
//! The MPU-optimized path with server-side `UploadPartCopy`
//! (the analogue of what `update/s3.rs` does for `s3://`
//! archives) is tracked as Phase 3b — it keeps the shape of
//! this module's entry point but routes through
//! `src/sources/s3_write.rs` instead of a whole-archive PUT.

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
/// 1. HEAD the URL to snapshot the current ETag.
/// 2. GET the whole archive into a local tempfile.
/// 3. Run the standard local `run_update` against the tempfile.
/// 4. PUT the updated bytes back with `If-Match: <orig-etag>`.
///
/// Transport errors + any non-200 PUT response bail. 412 is the
/// signal that another writer committed between our download
/// and PUT — safe to retry.
pub fn run_update_http_serve(mut opts: Options) -> Result<()> {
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
