//! `tzip u --rewrap`: body-preserving migration of v1 PQC wraps to
//! v2 (adds per-recipient fingerprints so writable mounts can do
//! per-entry preservation — see #242 / #243 / #250 / #252).
//!
//! Approach: for each entry,
//!   - PQC-wrapped with v1 → decapsulate CEK with `--identity`,
//!     rewrap for the new `--recipient` set using the SAME CEK +
//!     body nonce, write a new LFH with the v2 extra, copy the body
//!     ciphertext bytes verbatim (no decompress, no re-encrypt).
//!   - PQC-wrapped with v2, or not PQC-wrapped → `carry_existing_entry`
//!     (byte-copy of LFH + body — full fidelity preserved).
//!   - `.tzip/*` sentinel entries → dropped. Rewrap changes CDR bytes
//!     (new wrap extras shift everything after the first v1 entry),
//!     so any manifest.v2 / columnar / term indices that fingerprint
//!     the CDR go stale. Operators are warned to re-run their index
//!     commands post-rewrap if they need them.
//!   - `.tzip/sig.v1` signature sentinel → dropped with a louder
//!     stderr warning — the archive's PQC signature is invalidated
//!     by the wrap-extra bytes change; re-sign with `tzip sign` if
//!     needed. No `--keep-signature` escape hatch: a kept-but-stale
//!     signature is strictly worse than an unsigned archive.
//!
//! Output is written to `<archive>.tzip-rewrap-<pid>` then renamed
//! atomically over the input. Crash before the rename leaves the
//! original intact.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::options::Options;
use crate::pqc;
use crate::zipformat::METHOD_TZIP_PQC_AES_GCM;
use crate::zipreader::Archive;
use crate::zipwriter::{EncodedEntry, ZipWriter};

/// Exit code surfaced by main.rs when the archive held zero v1
/// wraps. Not an error — rewrap is a no-op when there's nothing to
/// migrate — but scripts can `if tzip u --rewrap ...; then ...; fi`
/// without this becoming an unconditional success either. Mirrors
/// `tzip verify`'s exit-code convention.
pub const REWRAP_NO_V1_EXIT: i32 = 2;

/// Specialised error carried up through the `Result<()>` return so
/// `main.rs` can translate into `REWRAP_NO_V1_EXIT`. Any other error
/// is a hard failure (exit 1).
pub struct NothingToRewrap;

impl std::fmt::Display for NothingToRewrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "tzip u --rewrap: archive holds no v1-format PQC entries; nothing to do",
        )
    }
}

impl std::fmt::Debug for NothingToRewrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        <Self as std::fmt::Display>::fmt(self, f)
    }
}

impl std::error::Error for NothingToRewrap {}

pub fn run_update_rewrap(opts: Options) -> Result<()> {
    // #254: S3 remains a follow-up (needs an UploadPartCopy chain
    // mirroring `run_update_s3_delete`). HTTP is cheaper — download
    // the whole archive, rewrap locally, PUT back with If-Match —
    // and lands here.
    if crate::update_s3::is_s3_archive(&opts.archive) {
        bail!(
            "tzip u --rewrap on s3://: not yet supported (#254). \
             Workaround: `aws s3 cp` down, `tzip u --rewrap` locally, \
             `aws s3 cp` up. HTTP(S) targets served by `tzip serve \
             --serve-protocol s3-subset` ARE supported."
        );
    }
    if crate::update_http::is_http_archive(&opts.archive) {
        return run_update_rewrap_http(opts);
    }
    run_update_rewrap_local(opts)
}

/// #254: HTTP(S) rewrap via download \u2192 local rewrap \u2192 PUT with
/// If-Match for CAS. Mirrors the shape of
/// `crate::update_http::run_update_http_serve_put` since the
/// end-to-end flow is identical — only the local work changes
/// (`run_update_rewrap_local` instead of `crate::update::run_update`).
///
/// If-Match guarantees atomic swap: the server honors the PUT only
/// when its stored ETag still matches the one we captured at GET
/// time, so a concurrent writer surfaces as 412 Precondition Failed
/// with recovery guidance.
///
/// `NothingToRewrap` from the local pass propagates up unchanged:
/// no PUT, server keeps its current bytes, operator sees exit code
/// `REWRAP_NO_V1_EXIT` (2) same as the local path.
fn run_update_rewrap_http(mut opts: Options) -> Result<()> {
    use std::fs;

    let url = opts.archive.to_string_lossy().to_string();
    let agent = ureq::AgentBuilder::new().build();

    // 1. Capture current ETag for the CAS guard.
    let head = agent
        .head(&url)
        .call()
        .with_context(|| format!("HEAD {}", url))?;
    let etag = head
        .header("ETag")
        .map(|s| s.to_string())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "HTTP archive {} returned no ETag on HEAD; cannot do \
                 conditional PUT. tzip serve always sets a strong ETag — \
                 is the server behind a proxy stripping it?",
                url
            )
        })?;

    // 2. Download the whole archive into a sibling tempfile.
    let staging = tempfile::tempdir().context("create http rewrap staging dir")?;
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

    // 3. Run the local rewrap pass against the downloaded copy.
    //    `run_update_rewrap_local` atomic-renames in the staging dir;
    //    the rewrapped bytes live at `local_path` when it returns.
    opts.archive = local_path.clone();
    run_update_rewrap_local(opts)?;

    // 4. PUT the rewrapped bytes back with If-Match for CAS. Error
    //    classification mirrors `run_update_http_serve_put` so
    //    operators see the same guidance across update modes.
    let updated = fs::read(&local_path)
        .with_context(|| format!("read rewrapped local {}", local_path.display()))?;
    let put_resp = agent.put(&url).set("If-Match", &etag).send_bytes(&updated);
    match put_resp {
        Ok(r) if r.status() == 200 => Ok(()),
        Ok(r) => bail!(
            "PUT {} returned status {} — server may not accept \
             S3-subset PUT. Start it with \
             `--serve-protocol s3-subset` (and no `--read-only`).",
            url,
            r.status()
        ),
        Err(ureq::Error::Status(412, _)) => bail!(
            "PUT {} returned 412 Precondition Failed — the archive was \
             replaced between our GET and PUT. Re-run the rewrap; the \
             client will re-download the latest snapshot.",
            url
        ),
        Err(ureq::Error::Status(405, _)) => bail!(
            "PUT {} returned 405 Method Not Allowed — the server isn't \
             accepting writes. Start it with \
             `--serve-protocol s3-subset` (and no `--read-only`).",
            url
        ),
        Err(e) => bail!("PUT {}: {}", url, e),
    }
}

fn run_update_rewrap_local(opts: Options) -> Result<()> {
    let identity_paths = &opts.pqc_rewrap_identities;
    if identity_paths.is_empty() {
        bail!("tzip u --rewrap: at least one --identity required to decapsulate v1 wraps");
    }
    if opts.recipients.is_empty() {
        bail!("tzip u --rewrap: at least one --recipient required for the new v2 wrap set");
    }
    if !opts.paths.is_empty() {
        bail!(
            "tzip u --rewrap: positional paths not accepted (rewrap operates in-place on existing \
             entries only; drop the paths or use `tzip u` without --rewrap to add files)"
        );
    }
    if !opts.delete.is_empty() {
        bail!(
            "tzip u --rewrap: --delete not supported in the same invocation. Run --rewrap first, \
             then a separate `tzip u ... --delete` pass"
        );
    }

    // Validate key paths up front so we fail fast on missing / corrupt
    // keys before touching the archive. The facade re-loads per entry
    // (see `rewrap_v1_entry_from_paths` doc comment for why); per-run
    // loads are a one-shot KEM parse each, negligible for the entry
    // counts rewrap ever sees.
    for p in identity_paths {
        pqc::read_hybrid_priv_file(p)
            .with_context(|| format!("load --identity {}", p.display()))?;
    }
    for p in &opts.recipients {
        pqc::read_hybrid_pub_file(p)
            .with_context(|| format!("load --recipient {}", p.display()))?;
    }

    let mut arch = Archive::open(&opts.archive)
        .with_context(|| format!("open {}", opts.archive.display()))?;
    let mut src_file = File::open(&opts.archive)
        .with_context(|| format!("open body-reader on {}", opts.archive.display()))?;

    // CDR-order snapshot of entries. We clone up front because `arch`
    // needs to stay mutable-borrowed by lfh_total_size_of calls while
    // we iterate.
    let entry_count = arch.len();

    // Sign-off: does the archive carry a .tzip/sig.v1 signature we'll
    // be invalidating? Looking it up before iteration so the warning
    // fires once, up front.
    let had_signature = arch
        .iter_entries()
        .any(|e| e.name == crate::sign::SIG_SENTINEL_NAME);
    let had_other_sentinel = arch
        .iter_entries()
        .any(|e| e.name.starts_with(".tzip/") && e.name != crate::sign::SIG_SENTINEL_NAME);

    // Scan for v1 wraps up front so we can bail fast when there's
    // nothing to do.
    let any_v1 = arch
        .iter_entries()
        .any(|e| e.pq_wrap.as_deref().is_some_and(pqc::is_v1_wrap));
    if !any_v1 {
        return Err(anyhow::Error::new(NothingToRewrap));
    }

    if !opts.quiet {
        if had_signature {
            eprintln!(
                "tzip u --rewrap: WARNING — archive carried a PQC signature (.tzip/sig.v1); \
                 rewrap invalidates it. Re-sign with `tzip sign --algo mldsa-65` if needed."
            );
        }
        if had_other_sentinel {
            eprintln!(
                "tzip u --rewrap: dropped stale .tzip/* sidecars (manifest, index segments, \
                 columnar). Re-run `tzip create --index-terms / --facet / --write-columnar` \
                 against the rewrapped archive to regenerate them."
            );
        }
    }

    let pid = std::process::id();
    let tmp_name = format!(
        "{}.tzip-rewrap-{}",
        opts.archive
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archive.zip"),
        pid,
    );
    let tmp_path: PathBuf = opts
        .archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(&tmp_name));

    let result = (|| -> Result<(u64, u64, u64)> {
        let out_file = File::create(&tmp_path)
            .with_context(|| format!("create temp archive {}", tmp_path.display()))?;
        let writer = BufWriter::with_capacity(1024 * 1024, out_file);
        let mut zw = ZipWriter::new_at(writer, 0);

        let mut rewrapped: u64 = 0;
        let mut carried: u64 = 0;
        let mut dropped: u64 = 0;

        for idx in 0..entry_count {
            let name = arch.iter_entries().nth(idx).map(|e| e.name.clone()).unwrap();

            // Drop any .tzip/* sentinel — see module docs for the
            // rationale. The sig sentinel got its louder warning
            // above; other sentinels got the aggregate warning.
            if name.starts_with(".tzip/") {
                dropped += 1;
                continue;
            }

            let _lfh_total = arch.lfh_total_size_of(idx)?;
            let re = arch.iter_entries().nth(idx).unwrap().clone();

            let is_v1 = re.pq_wrap.as_deref().is_some_and(pqc::is_v1_wrap);
            if is_v1 {
                let v1_wrap = re
                    .pq_wrap
                    .as_ref()
                    .expect("is_v1 implies pq_wrap present");
                let v2_wrap = pqc::rewrap_v1_entry_from_paths(
                    v1_wrap, identity_paths, &opts.recipients,
                )
                .with_context(|| format!("rewrap v1 -> v2 for entry {:?}", re.name))?;
                debug_assert!(!pqc::is_v1_wrap(&v2_wrap));

                // Read the body ciphertext from the source archive at
                // `[lfh_offset + lfh_total_size, +comp_size]`. The
                // ciphertext is reused under the same CEK + same body
                // nonce (now preserved inside the v2 wrap), so no
                // decrypt / recompress / re-encrypt happens.
                let body_off = re.lfh_offset + re.lfh_total_size as u64;
                src_file
                    .seek(SeekFrom::Start(body_off))
                    .with_context(|| format!("seek body of {}", re.name))?;
                let mut body = vec![0u8; re.comp_size as usize];
                src_file
                    .read_exact(&mut body)
                    .with_context(|| format!("read body of {}", re.name))?;

                let encoded = EncodedEntry {
                    index: idx as u64,
                    name: re.name.clone(),
                    body,
                    uncompressed_size: re.uncomp_size,
                    crc32: re.crc32,
                    method_on_wire: METHOD_TZIP_PQC_AES_GCM,
                    inner_method: re.inner_method,
                    // Preserve the source entry's encrypted-bit state
                    // and gp bit 1. PQC entries can legitimately be
                    // written with or without the WinZIP encrypted-
                    // flag — both forms decrypt via the PQC path (the
                    // reader checks `pq_wrap.is_some()` first).
                    encrypted: re.encrypted,
                    gp_bit1: re.gp_flags & (1 << 1) != 0,
                    version_needed: re.version_needed.max(20),
                    mtime: re.mtime,
                    external_attr: re.external_attr,
                    md5_digest: re.md5_digest,
                    sha256_digest: re.sha256_digest,
                    index_terms: None,
                    facet_body: None,
                    pdf_pages: None,
                    pq_wrap: Some(v2_wrap),
                };
                zw.write_entry(encoded)
                    .with_context(|| format!("rewrite v1->v2 LFH for {}", re.name))?;
                rewrapped += 1;
            } else {
                zw.carry_existing_entry(&mut src_file, &re)
                    .with_context(|| format!("carry entry {}", re.name))?;
                carried += 1;
            }
        }

        let mut inner = zw.finish()?;
        inner.flush()?;
        inner.get_mut().sync_all().context("sync_all on temp archive")?;
        let actual_len = inner.get_mut().stream_position().unwrap_or(0);
        if actual_len > 0 {
            let _ = inner.get_mut().set_len(actual_len);
        }
        drop(inner);
        Ok((rewrapped, carried, dropped))
    })();

    match result {
        Ok((rewrapped, carried, dropped)) => {
            std::fs::rename(&tmp_path, &opts.archive).with_context(|| {
                format!(
                    "atomic rename {} -> {}",
                    tmp_path.display(),
                    opts.archive.display()
                )
            })?;
            if !opts.quiet {
                eprintln!(
                    "tzip u --rewrap: migrated {} v1→v2, carried {}, dropped {} \
                     .tzip/* sentinel(s)",
                    rewrapped, carried, dropped,
                );
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}
