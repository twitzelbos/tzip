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
    // #283: in-place CAS rebuild on http(s):// isn't wired yet —
    // same shape as the s3:// bail. Document the workaround so an
    // operator can still accomplish the dedup via a local hop.
    if opts.content_addressed && opts.paths.is_empty() && opts.delete.is_empty() {
        anyhow::bail!(
            "tzip u --content-addressed on http(s)://: in-place CAS rebuild not yet \
             supported (#283). Workaround: download the archive locally, run \
             `tzip u /local/archive.zip --content-addressed`, upload it back."
        );
    }
    if opts.atomic || opts.sort {
        // Universal fallback — MPU can't handle these.
        return run_update_http_serve_put(opts);
    }
    // Try tzip-mpu-v1 single-entry fast paths when applicable; fall
    // through to s3-subset MPU otherwise.
    if let Some(single) = single_file_add(&opts) {
        if server_advertises_tzip_mpu_v1(&opts).unwrap_or(false) {
            // Large single-file add → resumable chunked upload
            // (less memory for the client + crash-resumable on
            // the server). Below the threshold, the one-POST
            // path is lower-overhead.
            let size = std::fs::metadata(&single.abs_path).map(|m| m.len()).unwrap_or(0);
            if size >= resumable_min_file_size() {
                return run_update_http_serve_tzip_mpu_v1_resumable(opts, single);
            }
            return run_update_http_serve_tzip_mpu_v1_post(opts, single);
        }
    }
    crate::update_s3::run_update_http_serve_mpu(opts)
}

/// Single-file size at or above which the client prefers the
/// resumable chunked-upload path over a one-shot POST. 16 MiB
/// is small enough that short-network losses matter but big
/// enough that the per-POST overhead dominates below it.
/// Overridable via `TZIP_CLIENT_RESUMABLE_MIN_BYTES` so tests
/// can force the chunked path on tiny files.
fn resumable_min_file_size() -> u64 {
    std::env::var("TZIP_CLIENT_RESUMABLE_MIN_BYTES")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(16 * 1024 * 1024)
}

/// Chunk size the resumable client PATCHes per round-trip. 4 MiB
/// amortises request overhead while keeping lost-chunk retries
/// cheap.
const RESUMABLE_CHUNK_SIZE: u64 = 4 * 1024 * 1024;

/// One staged file to add via the tzip-mpu-v1 POST fast path.
/// `abs_path` is the file on disk; `entry_name` is its name
/// inside the archive (its path relative to `opts.paths[0]` for
/// a mount commit, or its basename for `tzip u URL file`).
struct SingleFileAdd {
    abs_path: std::path::PathBuf,
    entry_name: String,
}

/// If `opts` targets exactly one file to add with no deletes,
/// describe it. Picks up both shapes:
///
/// - `tzip u URL file.txt` — `opts.paths = [file.txt]` as a
///   plain file; entry name is the file's basename.
/// - mount commit — `opts.paths = [staging_dir]` where the
///   staging dir has one file anywhere in its tree; entry name
///   is the file's path relative to that staging dir.
///
/// Anything else (multiple top-level paths, non-empty
/// `opts.delete`, a dir with zero or two-plus files) returns
/// None and the dispatcher falls through to s3-subset MPU.
fn single_file_add(opts: &Options) -> Option<SingleFileAdd> {
    if !opts.delete.is_empty() {
        return None;
    }
    if opts.paths.len() != 1 {
        return None;
    }
    let root = &opts.paths[0];
    if root.is_file() {
        let name = root.file_name()?.to_string_lossy().into_owned();
        if name.is_empty() {
            return None;
        }
        return Some(SingleFileAdd {
            abs_path: root.clone(),
            entry_name: name,
        });
    }
    if !root.is_dir() {
        return None;
    }
    // Walk the staging dir looking for exactly one file. Bail
    // as soon as a second file turns up — no need to enumerate
    // the whole tree.
    let mut found: Option<SingleFileAdd> = None;
    let mut stack: Vec<std::path::PathBuf> = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let read = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => return None,
        };
        for entry in read.flatten() {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(_) => return None,
            };
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                if found.is_some() {
                    return None; // second file — fall through
                }
                let rel = path.strip_prefix(root).ok()?;
                let entry_name = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if entry_name.is_empty() {
                    return None;
                }
                found = Some(SingleFileAdd {
                    abs_path: path,
                    entry_name,
                });
            }
            // Symlinks + other file types: skip the shortcut and
            // let the generic MPU path handle them.
        }
    }
    found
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
/// surfaces as a clean 412.
fn run_update_http_serve_tzip_mpu_v1_post(
    opts: Options,
    single: SingleFileAdd,
) -> Result<()> {
    let url = opts.archive.to_string_lossy().to_string();
    let name = single.entry_name;
    if name.is_empty() || name.starts_with('/') {
        bail!("tzip-mpu-v1 single-file add: refusing suspicious entry name {:?}", name);
    }

    let body = fs::read(&single.abs_path)
        .with_context(|| format!("read {} for tzip-mpu-v1 POST", single.abs_path.display()))?;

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

    // Percent-encode each path segment, keeping `/` as the
    // separator. Entry names like `corpus/a.txt` must land in the
    // URL as `/corpus/a.txt`, not `%2Fcorpus%2Fa.txt`.
    let encoded = name
        .split('/')
        .map(percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let post_url = format!(
        "{}/_entries/{}",
        url.trim_end_matches('/'),
        encoded,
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

/// Resumable chunked upload — picked for single-file adds whose
/// size is at or above `resumable_min_file_size()`. Sequence:
///
/// 1. HEAD to snapshot the current archive ETag.
/// 2. POST `_resumable` to start a session (returns session id).
/// 3. Loop: read next CHUNK bytes from the file, PATCH with
///    `Content-Range: bytes OFFSET-END/*`. If the server ever
///    reports back a different offset (crash resume), seek the
///    local file to that offset and continue.
/// 4. POST `.../<id>/complete` with `X-Tzip-Entry-Name` + the
///    original `If-Match`. On 412, bail with resume guidance.
/// 5. On any mid-stream error, attempt to DELETE the session so
///    the server doesn't leak the staging dir (the server's own
///    GC will catch it eventually anyway).
fn run_update_http_serve_tzip_mpu_v1_resumable(
    opts: Options,
    single: SingleFileAdd,
) -> Result<()> {
    let url = opts.archive.to_string_lossy().to_string();
    let name = single.entry_name;
    if name.is_empty() || name.starts_with('/') {
        bail!("tzip-mpu-v1 resumable upload: refusing suspicious entry name {:?}", name);
    }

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
                 conditional resumable upload.",
                url
            )
        })?;

    let base = format!("{}/_resumable", url.trim_end_matches('/'));
    let start_resp = agent
        .post(&base)
        .send_bytes(&[])
        .with_context(|| format!("POST {} (start resumable)", base))?;
    if start_resp.status() != 201 {
        bail!("start resumable: unexpected status {}", start_resp.status());
    }
    let session_id = start_resp
        .header("X-Tzip-Session-Id")
        .ok_or_else(|| anyhow!("start resumable: no X-Tzip-Session-Id in response"))?
        .to_string();
    let session_url = format!("{}/{}", base, session_id);

    // PATCH chunks with cleanup-on-error. The cleanup block
    // triggers whenever the main loop returns Err.
    let upload = (|| -> Result<()> {
        let mut file = std::fs::File::open(&single.abs_path).with_context(|| {
            format!("open {} for resumable upload", single.abs_path.display())
        })?;
        let total = std::fs::metadata(&single.abs_path).map(|m| m.len()).unwrap_or(0);
        let mut offset: u64 = 0;
        let mut buf = vec![0u8; RESUMABLE_CHUNK_SIZE as usize];
        while offset < total {
            let want = (total - offset).min(RESUMABLE_CHUNK_SIZE) as usize;
            use std::io::{Read, Seek, SeekFrom};
            file.seek(SeekFrom::Start(offset))
                .with_context(|| format!("seek {} to {}", single.abs_path.display(), offset))?;
            file.read_exact(&mut buf[..want])
                .with_context(|| format!("read {} bytes at offset {}", want, offset))?;
            let end = offset + want as u64 - 1;
            let range_hdr = format!("bytes {}-{}/*", offset, end);
            let patch_resp = agent
                .request("PATCH", &session_url)
                .set("Content-Range", &range_hdr)
                .send_bytes(&buf[..want]);
            match patch_resp {
                Ok(r) if r.status() == 200 => {
                    let committed = r
                        .header("X-Tzip-Committed-Offset")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(end + 1);
                    offset = committed;
                }
                Ok(r) => bail!(
                    "PATCH {} returned status {}",
                    session_url,
                    r.status()
                ),
                Err(ureq::Error::Status(409, resp)) => {
                    // Server rejected — out-of-order chunk.
                    // Re-sync from its advertised committed offset.
                    let actual = resp
                        .header("X-Tzip-Committed-Offset")
                        .and_then(|s| s.parse::<u64>().ok())
                        .ok_or_else(|| {
                            anyhow!(
                                "PATCH {} 409 with no X-Tzip-Committed-Offset header",
                                session_url
                            )
                        })?;
                    offset = actual;
                }
                Err(e) => bail!("PATCH {}: {}", session_url, e),
            }
        }
        Ok(())
    })();

    if let Err(e) = upload {
        // Best-effort cleanup of the server-side staging dir.
        let _ = agent.delete(&session_url).call();
        return Err(e);
    }

    // Complete. The entry-name header is verbatim, not URL-encoded:
    // the server's resumable_complete reads it as a plain string.
    let complete_url = format!("{}/complete", session_url);
    let complete_resp = agent
        .post(&complete_url)
        .set("X-Tzip-Entry-Name", &name)
        .set("If-Match", &etag)
        .send_bytes(&[]);
    match complete_resp {
        Ok(r) if r.status() == 200 => Ok(()),
        Ok(r) => bail!(
            "POST {} returned status {}",
            complete_url,
            r.status(),
        ),
        Err(ureq::Error::Status(412, _)) => {
            let _ = agent.delete(&session_url).call();
            bail!(
                "POST {} returned 412 — archive replaced between our HEAD and Complete. \
                 Re-run the commit.",
                complete_url
            )
        }
        Err(e) => {
            let _ = agent.delete(&session_url).call();
            bail!("POST {}: {}", complete_url, e)
        }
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
