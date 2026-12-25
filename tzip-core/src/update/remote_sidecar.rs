//! `tzip chunk/embed/graphrag ingest --with-manifest` sidecar
//! injection, scheme-aware. Closes #265.
//!
//! All three RAG subcommands have the same story: stage one or more
//! files under `<tempdir>/.tzip/<sidecar-name>`, then route through
//! the update pipeline so the sidecar(s) land as real entries in the
//! archive — local rebuild, S3 multipart with CAS, or
//! download-update-PUT for `tzip serve` HTTP(S).
//!
//! Before #265, the three commands each hard-coded the local
//! `update::run_update` path and bailed on `s3://` / `http(s)://`. The
//! machinery was already there (`update_s3::run_update_s3`,
//! `update_http::run_update_http_serve` — both exercised by PQC and
//! content-addressed workflows); this module wires them up and forces
//! a `--delete <sidecar_name>` so re-runs replace prior sidecars
//! rather than failing the collision check.
//!
//! Local path intentionally goes through `update::run_update` with an
//! empty `delete` list, so the #273 `is_rebuild_safe_rag_sidecar`
//! whitelist still carries prior-run chunks + vectors + graphrag
//! sidecars across the rebuild. Remote paths pass the single sidecar
//! name in `delete` so the server-side rewrite drops just that one
//! entry and the rest are preserved by the `encode_delete_tail`
//! kept-span loop.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::method::Method;
use crate::options::{Options, UserSetFlags};

/// Dispatch a `--with-manifest` injection to the right update
/// backend based on the archive's URL scheme.
///
/// - `archive_spec` — the exact string the user passed on argv
///   (`path/to.zip`, `s3://bucket/key.zip`, `https://host/key.zip`).
///   Any leading/trailing whitespace is the caller's problem.
/// - `staging_dir` — a directory containing the sidecar(s) under
///   `.tzip/…` as they should appear in the archive. `with_empty_
///   archive_prefix` strips the staging basename so `<stage>/.tzip/
///   chunks.v1.jsonl` lands as `.tzip/chunks.v1.jsonl`.
/// - `sidecar_names` — one or more `.tzip/…` entry names the caller
///   is injecting. Passed to remote update paths as the `--delete`
///   glob set so re-runs replace prior sidecars instead of tripping
///   the s3 "already exists" collision check. Local update infers
///   replacement via its own collision detection and ignores this
///   argument (`delete` stays empty — the #273
///   `is_rebuild_safe_rag_sidecar` whitelist already carries RAG
///   sidecars across the rebuild).
pub fn inject_sidecar_via_update(
    archive_spec: &str,
    staging_dir: &Path,
    sidecar_names: &[&str],
    quiet: bool,
) -> Result<()> {
    let is_s3 = archive_spec.starts_with("s3://");
    let is_http =
        archive_spec.starts_with("http://") || archive_spec.starts_with("https://");

    // Keep the exact argv spelling for s3:// / http:// so the update
    // module's `is_s3_archive` / `is_http_archive` probes match the
    // scheme prefix. Local paths get canonicalised for consistency
    // with the rest of the sidecar-injection sites.
    let archive_path: PathBuf = if is_s3 || is_http {
        PathBuf::from(archive_spec)
    } else {
        std::fs::canonicalize(archive_spec).unwrap_or_else(|_| PathBuf::from(archive_spec))
    };

    // Remote paths need the sidecar name in `delete` so the s3 /
    // http(s) MPU rewrite doesn't reject the add as a kept-entry
    // collision. Local update detects collisions itself and triggers
    // rebuild mode; its own #273 whitelist preserves RAG sidecars
    // across the rebuild, so we leave `delete` empty there.
    let delete: Vec<String> = if is_s3 || is_http {
        sidecar_names.iter().map(|n| (*n).to_string()).collect()
    } else {
        Vec::new()
    };

    let opts = update_options_for_sidecar(archive_path, staging_dir.to_path_buf(), delete, quiet);

    crate::walker::with_empty_archive_prefix(|| {
        if is_s3 {
            crate::update_s3::run_update_s3(opts)
                .context("inject sidecar via s3 multipart update")
        } else if is_http {
            crate::update_http::run_update_http_serve(opts)
                .context("inject sidecar via http(s) update")
        } else {
            crate::update::run_update(opts)
                .context("inject sidecar via local update")
        }
    })
}

/// Build the minimal `Options` the sidecar-injection path needs.
/// Keeps every unrelated knob at a safe default so this helper never
/// drifts from what the chunk / embed / graphrag commit sites used
/// before #265. See each caller's inline rationale (quiet,
/// basename_only, etc.) — same values here.
fn update_options_for_sidecar(
    archive: PathBuf,
    staging: PathBuf,
    delete: Vec<String>,
    quiet: bool,
) -> Options {
    let cpu_jobs = num_cpus::get_physical().max(1);
    // `atomic` is scheme-dependent: the S3 MPU path rejects it
    // (CompleteMultipartUpload is already a CAS), the HTTP serve
    // dispatcher routes atomic+sort through the PUT fallback which
    // does accept it, local update uses it to force rebuild mode so
    // the temp+rename atomicity story holds. Match vfs.rs's
    // s3-aware branching here.
    let atomic = !crate::update_s3::is_s3_archive(&archive);
    Options {
        archive,
        paths: vec![staging],
        method: Method::Deflate,
        level: 6,
        cpu_jobs,
        read_jobs: 2,
        walk_jobs: cpu_jobs.clamp(1, 4),
        password: None,
        sort: false,
        exclude: vec![],
        quiet,
        verbose: false,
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
        atomic,
        write_md5: false,
        write_sha256: false,
        index_names: false,
        index_terms: vec![],
        facet: vec![],
        write_columnar: None,
        strict_columnar: false,
        pdf_recompress: false,
        pdf_allow_truncated: false,
        pdf_metadata: false,
        content_addressed: false,
        dedup_dry_run: false,
        pdf_fulltext: false,
        recipients: vec![],
        pqc_recipient_overrides: HashMap::new(),
        rewrap: false,
        pqc_rewrap_identities: vec![],
    }
}
