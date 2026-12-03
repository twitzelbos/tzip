//! `tzip u` / mount commit for an HTTP(S) archive served by
//! `tzip serve`. The client half of #160.
//!
//! Three dispatch paths, picked in order of preference:
//!
//! - **tzip-mpu-v1 entry verbs** (phase 4a-client) — fastest for
//!   single-file adds. HEAD the URL, if the server advertises
//!   `tzip-mpu-v1` in `X-Tzip-Serve-Protocols` AND opts targets
//!   exactly one file with no deletes, POST
//!   `/<archive>/_entries/<name>` and let the server handle the
//!   CDR work. One round-trip, no MPU dance.
//! - **s3-subset MPU** (phase 3b) — the mid-weight path. Routes
//!   through `update_s3::run_update_http_serve_mpu` which parses
//!   the remote CDR, encodes a new tail locally, then one MPU
//!   with `UploadPartCopy` for the kept prefix. Only new bytes
//!   cross the client. Needs no `--atomic`, no `--sort`.
//! - **whole-archive PUT** (phase 3a) — universal fallback.
//!   Download → local update → PUT with If-Match. Used when the
//!   above paths can't be (e.g. `--atomic` or `--sort`).

use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::Path;

use crate::options::Options;

/// Response header `tzip serve` emits listing the protocols it
/// accepts (same spelling as the `--serve-protocol` CLI flag).
const PROTOCOLS_HEADER: &str = "X-Tzip-Serve-Protocols";

/// True when the archive path is an HTTP(S) URL rather than a
/// local file. Used by the commit dispatcher in
/// `src/mount/vfs.rs` and `src/main.rs`.
pub fn is_http_archive(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with("http://") || s.starts_with("https://")
}

/// Commit `opts` against an HTTP(S) archive served by a
/// `tzip serve` endpoint. Picks the best wire protocol based on
/// what the server advertises and what `opts` describes (see
/// module docs).
pub fn run_update_http_serve(opts: Options) -> Result<()> {
    if opts.atomic || opts.sort {
        // Universal fallback — MPU can't handle these.
        return run_update_http_serve_put(opts);
    }
    // Try tzip-mpu-v1 single-entry POST when applicable; fall
    // through to s3-subset MPU otherwise.
    if let Some(single) = single_file_add(&opts) {
        if server_advertises_tzip_mpu_v1(&opts).unwrap_or(false) {
            return run_update_http_serve_tzip_mpu_v1_post(opts, single);
        }
    }
    crate::update_s3::run_update_http_serve_mpu(opts)
}

/// If `opts` targets exactly one file to add with no deletes,
/// return that file. Used by the dispatcher to pick the
/// single-entry tzip-mpu-v1 fast path. The common case for
/// `tzip u http://.../a.zip some/file.txt`.
fn single_file_add(opts: &Options) -> Option<std::path::PathBuf> {
    if !opts.delete.is_empty() {
        return None;
    }
    if opts.paths.len() != 1 {
        return None;
    }
    let p = &opts.paths[0];
    if p.is_file() {
        Some(p.clone())
    } else {
        None
    }
}

/// HEAD the archive URL and look for `tzip-mpu-v1` in the
/// `X-Tzip-Serve-Protocols` header. Returns `Ok(false)` on
/// servers that don't speak this protocol (header absent or
/// missing the token). Errors are surfaced so a transport
/// problem doesn't silently fall back to a slower path.
fn server_advertises_tzip_mpu_v1(opts: &Options) -> Result<bool> {
    let url = opts.archive.to_string_lossy().to_string();
    let agent = ureq::AgentBuilder::new().build();
    let resp = agent
        .head(&url)
        .call()
        .with_context(|| format!("HEAD {}", url))?;
    let hdr = resp.header(PROTOCOLS_HEADER).unwrap_or_default();
    Ok(hdr.split(',').any(|t| t.trim() == "tzip-mpu-v1"))
}

/// POST the single-file add to `<archive>/_entries/<name>`,
/// honoring `If-Match` from a fresh HEAD so a concurrent writer
/// surfaces as a clean 412. Entry name comes from the file's
/// basename (the tzip-mpu-v1 URL path carries it verbatim).
fn run_update_http_serve_tzip_mpu_v1_post(
    opts: Options,
    file_path: std::path::PathBuf,
) -> Result<()> {
    let url = opts.archive.to_string_lossy().to_string();
    let name = file_path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", file_path.display()))?
        .to_string_lossy()
        .into_owned();
    if name.is_empty() || name.contains('/') {
        bail!("tzip-mpu-v1 single-file add: refusing suspicious entry name {:?}", name);
    }

    let body = fs::read(&file_path)
        .with_context(|| format!("read {} for tzip-mpu-v1 POST", file_path.display()))?;

    let agent = ureq::AgentBuilder::new().build();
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
                 conditional POST. tzip serve always sets a strong ETag — \
                 is the server behind a proxy stripping it?",
                url
            )
        })?;

    // Percent-encode the name per URL path rules. Spaces and
    // other reserved chars must survive the trip.
    let post_url = format!(
        "{}/_entries/{}",
        url.trim_end_matches('/'),
        percent_encode_path_segment(&name),
    );
    let resp = agent
        .post(&post_url)
        .set("If-Match", &etag)
        .send_bytes(&body);
    match resp {
        Ok(r) if r.status() == 200 => Ok(()),
        Ok(r) => bail!(
            "POST {} returned status {} — server may not accept \
             tzip-mpu-v1. Falling back to s3-subset would require \
             re-running the commit.",
            post_url,
            r.status(),
        ),
        Err(ureq::Error::Status(412, _)) => bail!(
            "POST {} returned 412 Precondition Failed — the archive \
             was replaced between our HEAD and POST. Re-run the commit.",
            post_url
        ),
        Err(ureq::Error::Status(405, _)) => bail!(
            "POST {} returned 405 Method Not Allowed — server stopped \
             accepting tzip-mpu-v1 writes between HEAD and POST \
             (perhaps `--read-only` was toggled on).",
            post_url
        ),
        Err(e) => bail!("POST {}: {}", post_url, e),
    }
}

/// Percent-encode a single URL path segment: keep unreserved
/// chars + `.`/`_`/`-`/`~` as-is, escape everything else.
fn percent_encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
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
