// Doc comments in this file use arrow-aligned bullet continuations
// (`→ action` lines under `* condition` items) to describe the part-
// sizing rules; the extra indent is deliberate and reads much better
// than clippy's collapsed 4-space form.
#![allow(clippy::doc_overindented_list_items)]

//! `tzip u` append + delete modes for `s3://` archives — issues #68, #112.
//!
//! The local append path truncates at the old `cd_offset`, writes
//! new LFH+body records and a rebuilt central directory onto the
//! same file descriptor. S3 objects are immutable, so we do the
//! morally-equivalent dance via multipart upload with server-side
//! part-copy: the live object stays byte-identical until a single
//! atomic `CompleteMultipartUpload` swaps it with the new one.
//!
//! ## Atomicity (why no half-written object is ever visible)
//!
//! 1. `CreateMultipartUpload` allocates a *staging* upload. The
//!    live object at `s3://bucket/key.zip` is untouched. Readers
//!    hitting the archive mid-upload still get the old version.
//! 2. `UploadPartCopy` (prefix) + `UploadPart` (new tail) write
//!    into the staging area only.
//! 3. `CompleteMultipartUpload` is atomic server-side: either the
//!    assembled object replaces the live one, or nothing changes.
//!    `If-Match: <original-etag>` turns a lost-update race into a
//!    clean 412.
//! 4. On any error before step 3 we call `AbortMultipartUpload`;
//!    even if that call itself fails, a bucket lifecycle rule
//!    (`AbortIncompleteMultipartUpload`, standard setup) will GC
//!    the orphan.
//! 5. S3 may return HTTP 200 with `<Error>` in the body on
//!    Complete; we check the body, not just the status code (per
//!    issue #68).
//!
//! ## Scope
//!
//! - Add + delete supported (`--delete GLOB`). Delete rewrites the
//!   CDR with kept entries' `lfh_offset`s shifted down by the
//!   total bytes deleted before them; the composed object is
//!   kept-bytes || new-entries || new-CDR, assembled server-side
//!   by UploadPartCopy over large keep-ranges and a client-side
//!   GET+UploadPart fallback for sub-5-MiB kept-ranges.
//! - `--sort` and `--atomic` still error out; `--atomic` is
//!   implicit (Complete is a CAS) and `--sort` would require a
//!   full rebuild over kept bytes.
//! - `s3://` only. Plain HTTP(S) targets stay read-only.
//! - Index flags (`--index-names`, `--index-terms`, `--facet`,
//!   `--write-columnar`) work as in local append — they only add
//!   new `.segN` entries at the tail.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use crate::walker::{self, WalkOpts, WorkItem};
use crate::options::Options;
use crate::progress::Progress;
use crate::sources::http::HttpSource;
use crate::sources::s3::S3Source;
use crate::sources::ReadSeek;
use crate::sources::s3_write::{S3Target, CompletedPart, MAX_COPY_PART_SIZE, MIN_PART_SIZE};
use crate::zipreader::Archive;
use crate::zipwriter::ZipWriter;

/// Which remote backend an MPU-based update targets.
///
/// `run_update_s3`/`run_update_http_serve_mpu` route every `S3Source`
/// and `S3Target` open through this enum, so the orchestration code
/// below stays scheme-agnostic. tzip serve's S3-subset wire protocol
/// is close enough to real S3 that both backends use the same
/// `S3Target` (the tzip-serve variant signs with placeholder
/// credentials — the server ignores Authorization).
pub enum RemoteBackend {
    /// `spec` is the string after `s3://` (e.g. `bucket/key.zip`).
    S3 { spec: String },
    /// `url` is the full `http[s]://host[:port]/path...` URL of
    /// the archive served by `tzip serve --serve-protocol s3-subset`.
    TzipServe { url: String },
}

impl RemoteBackend {
    /// Pick the right backend from an `opts.archive` path. Callers
    /// that know the scheme can construct a variant directly.
    pub fn from_archive_path(path: &Path) -> Result<Self> {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix("s3://") {
            Ok(Self::S3 { spec: rest.to_string() })
        } else if s.starts_with("http://") || s.starts_with("https://") {
            Ok(Self::TzipServe { url: s.to_string() })
        } else {
            bail!(
                "RemoteBackend requires an s3:// or http(s):// archive URL, got {}",
                s
            )
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::S3 { .. } => "s3",
            Self::TzipServe { .. } => "tzip-serve",
        }
    }

    /// Open the source for the initial CDR parse. Returns the
    /// source (as a type-erased Read+Seek), its ETag/fingerprint,
    /// and a URL-form string for logging.
    fn open_source_initial(&self) -> Result<(Box<dyn ReadSeek>, Option<String>, String)> {
        match self {
            Self::S3 { spec } => {
                let s = S3Source::open(spec)?;
                let etag = s.fingerprint().map(|v| v.to_string());
                let url = s.url();
                Ok((Box::new(s), etag, url))
            }
            Self::TzipServe { url } => {
                let s = HttpSource::open(url)?;
                let etag = s.fingerprint().map(|v| v.to_string());
                let u = s.url().to_string();
                Ok((Box::new(s), etag, u))
            }
        }
    }

    /// Re-open the source with a pre-known length — skips the
    /// HEAD probe that `open_source_initial` does.
    fn open_source_with_len(&self, len: u64) -> Result<Box<dyn ReadSeek>> {
        match self {
            Self::S3 { spec } => Ok(Box::new(S3Source::open_with_len(spec, len)?)),
            Self::TzipServe { url } => Ok(Box::new(HttpSource::open_with_len(url, len)?)),
        }
    }

    fn open_target(&self) -> Result<S3Target> {
        match self {
            Self::S3 { spec } => S3Target::open(spec),
            Self::TzipServe { url } => S3Target::open_tzip_serve(url),
        }
    }
}

/// How large an `UploadPart` body we send per round trip. 16 MiB is
/// a middle ground: large enough to keep SigV4 signing amortised
/// over real payload, small enough that memory for one in-flight
/// part stays reasonable. Separate from `MIN_PART_SIZE` (5 MiB)
/// which is S3's floor for non-last parts.
const UPLOAD_PART_SIZE: u64 = 16 * 1024 * 1024;

/// Combined (`prefix + new tail`) object size above which we prefer
/// multipart over single-PUT even when the kept prefix is below
/// `MIN_PART_SIZE`. S3 permits `PutObject` up to 5 GiB, but a
/// single HTTP PUT at several dozen MiB over real-world networks
/// is fragile — TCP timeouts, proxies, VPNs and cellular / Wi-Fi
/// handoffs all produce `broken pipe` well below the 5 GiB
/// ceiling (issue #112). Above this threshold, we reach for the
/// hybrid `multipart_append_small_prefix` path which chunks the
/// tail into 16 MiB parts regardless of how tiny the existing
/// prefix is.
///
/// 32 MiB keeps the small-and-cheap single-PUT path for everyday
/// small-archive appends (CI artifacts, logs, CDR-only grows),
/// while catching any append body large enough to make single
/// requests unreliable.
const SINGLE_PUT_MAX_TOTAL: u64 = 32 * 1024 * 1024;

/// Did `opts.archive` point at an `s3://` URL? If so, update mode
/// takes the S3 append path instead of the local file path.
pub fn is_s3_archive(archive: &Path) -> bool {
    archive.to_string_lossy().starts_with("s3://")
}

/// Append-mode update on an `s3://` archive. Thin public wrapper
/// that builds the `RemoteBackend::S3` variant and delegates to
/// `run_update_remote_mpu`.
pub fn run_update_s3(mut opts: Options) -> Result<()> {
    // #183: content-addressed dedup needs plaintext SHA-256 on
    // every new entry so the main thread can detect duplicates;
    // force write_sha256 regardless of what the user passed.
    // Mirrors the local update path.
    if opts.content_addressed {
        opts.write_sha256 = true;
    }
    let backend = RemoteBackend::from_archive_path(&opts.archive)?;
    run_update_remote_mpu(opts, backend)
}

/// Same orchestration pointed at a `tzip serve --serve-protocol
/// s3-subset` HTTP(S) endpoint instead of real S3. Used by
/// `update_http::run_update_http_serve` when MPU is applicable
/// (no `--atomic`, no `--sort`) to avoid round-tripping the kept
/// prefix bytes.
pub fn run_update_http_serve_mpu(mut opts: Options) -> Result<()> {
    if opts.content_addressed {
        opts.write_sha256 = true;
    }
    let backend = RemoteBackend::from_archive_path(&opts.archive)?;
    if !matches!(backend, RemoteBackend::TzipServe { .. }) {
        bail!(
            "run_update_http_serve_mpu requires an http(s):// archive URL, got {}",
            opts.archive.display()
        );
    }
    run_update_remote_mpu(opts, backend)
}

/// MPU-based append update on a remote archive. Mirrors the shape
/// of `update::run_update_append` for the local case — the
/// atomicity story differs but the ZIP-level invariants are the
/// same: everything before the old CDR stays byte-identical, the
/// new CDR lists both old and new entries with their original
/// `lfh_offset`s, and AES envelopes on kept entries are server-
/// side copied without touching plaintext.
///
/// Backend-agnostic between `s3://` (real S3) and `http(s)://`
/// (tzip serve S3-subset) — see [`RemoteBackend`].
fn run_update_remote_mpu(opts: Options, backend: RemoteBackend) -> Result<()> {
    let archive_url = opts.archive.to_string_lossy().to_string();

    // ── Scope enforcement ─────────────────────────────────────
    // --delete is supported. --atomic / --sort are not — see
    // module-level docs.
    if opts.atomic {
        bail!(
            "tzip u on remote archives ({}): --atomic is implicit \
             (CompleteMultipartUpload is an atomic CAS) — drop the flag",
            backend.label()
        );
    }
    if opts.sort {
        bail!(
            "tzip u on remote archives ({}): --sort is not supported in v1 \
             (would require rebuilding over the kept bytes)",
            backend.label()
        );
    }

    // ── 1. Open archive; capture ETag + cd_offset + tail ─────
    let (source, maybe_etag, object_url) = backend
        .open_source_initial()
        .with_context(|| format!("open remote archive {}", archive_url))?;
    let source_etag = maybe_etag.ok_or_else(|| {
        anyhow!(
            "remote object {} returned no ETag; If-Match conditional writes \
             won't work. MinIO / LocalStack with ETag stripped are not \
             supported; a proxy stripping ETag is also incompatible.",
            archive_url
        )
    })?;

    // `Archive::open_source` consumes the source, so we reopen for
    // the tail snapshot. Alternative: open once, snapshot while we
    // still own it. Do the single-open form.
    let mut arch = Archive::open_source(source)
        .with_context(|| format!("parse CDR of {}", archive_url))?;

    let cd_offset = arch.cd_offset();
    let orig_file_size = arch.file_size();

    // ── Compute delete matches (names that match --delete globs) ──
    let delete_matches: HashSet<String> = arch
        .iter_entries()
        .filter(|e| walker::is_excluded(&e.name, &opts.delete))
        .map(|e| e.name.clone())
        .collect();

    // Safety rail: refuse to delete *every* entry — the resulting
    // zip would be an empty-container-with-EOCD edge case we don't
    // exercise in tests. Users who want this can `aws s3 rm` the
    // object and start fresh.
    if !delete_matches.is_empty() && delete_matches.len() == arch.len() {
        bail!(
            "tzip u on s3:// archives: --delete would remove every entry \
             ({} matched). Delete the object directly with `aws s3 rm` \
             instead of running `tzip u --delete` on all of them.",
            delete_matches.len()
        );
    }

    // Collision check against KEPT entries only — a new item
    // replacing a deleted one is a valid delete-then-add pattern,
    // just two independent ops.
    let kept_names: HashSet<String> = arch
        .iter_entries()
        .filter(|e| !delete_matches.contains(&e.name))
        .map(|e| e.name.clone())
        .collect();

    // Walk new input paths.
    let mut new_items: Vec<WorkItem> = if opts.paths.is_empty() {
        Vec::new()
    } else {
        walker::walk(WalkOpts {
            roots: &opts.paths,
            exclude: &opts.exclude,
            sort: false,
            walk_threads: opts.walk_jobs.max(1),
            basename_only: opts.basename_only,
        })?
    };
    // Deduplicate within new_items (first wins) to match
    // create-mode behaviour.
    {
        let mut seen: HashSet<String> = HashSet::new();
        new_items.retain(|it| seen.insert(it.name_in_archive.clone()));
    }
    for it in &new_items {
        if kept_names.contains(&it.name_in_archive) {
            bail!(
                "tzip u on s3:// archives: {} already exists in the archive \
                 (and isn't in --delete). Pure-add + delete; in-place replace \
                 is not supported in v1. Either `--delete {}` alongside, or \
                 rename the new entry.",
                it.name_in_archive,
                it.name_in_archive,
            );
        }
    }

    if new_items.is_empty() && delete_matches.is_empty() && !opts.content_addressed {
        if !opts.quiet {
            eprintln!("tzip: nothing to do");
        }
        return Ok(());
    }

    // NB: unlike the local *rebuild* path (which needs
    // `lfh_total_size` to byte-copy LFH + body of each kept
    // entry), the S3 append path does NOT rewrite any kept
    // entry. It ships `[0, cd_offset)` through server-side
    // `UploadPartCopy` as a single opaque region, so the kept
    // LFHs never need to be enumerated client-side. We
    // deliberately skip the per-entry LFH probe loop that the
    // local rebuild uses — on a 100 K-entry archive that was
    // 100 K signed Range GETs of 30 bytes each (P1 audit).
    // `record_existing` below reads only CDR-sourced fields
    // (name, method, crc32, sizes, lfh_offset, mtime,
    // external_attr, stored digests) — none of which require
    // the LFH probe.

    // Snapshot existing entries so we can drop `arch` (freeing the
    // S3Source) before we start the upload. The tail bytes stay
    // referenced by their `lfh_offset`s — the upload will copy
    // them server-side from the live object.
    let existing: Vec<crate::zipreader::ReadEntry> = (0..arch.len())
        .map(|i| arch.entry(i).clone())
        .collect();
    // Phase 5b: resolve columnar schema before dropping arch.
    let columnar_schema = resolve_columnar_schema_for_s3(&opts, &mut arch)?;
    // #201: snapshot parent generation. Only the delete path (which
    // rewrites the CDR layout) uses it — append mode intentionally
    // leaves the parent's manifests in place. See the rationale on
    // the local append path in `update/local.rs` (#201 regression).
    let parent_gen = crate::update::parent_generation(&mut arch);

    // #283: when we're about to dispatch to the dedup rebuild
    // path, pre-compute SHA-256 for any `existing` entry whose
    // CDR doesn't carry a stored digest. Archives built without
    // `--write-sha256` land here. Stream each body via
    // `arch.stream_entry_to` (Range-GET on s3://) through a
    // Sha256 sink; attach the result back to the snapshot used
    // by `run_update_s3_dedup` below.
    let dedup_mode =
        opts.content_addressed && new_items.is_empty() && delete_matches.is_empty();
    let mut existing = existing;
    if dedup_mode {
        use sha2::{Digest as _, Sha256};
        struct Sha256Sink(Sha256);
        impl std::io::Write for Sha256Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.update(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let pw_ref = opts.password.as_deref();
        let missing_count = existing
            .iter()
            .filter(|e| e.sha256_digest.is_none() && !(e.encrypted && pw_ref.is_none()))
            .count();
        if missing_count > 0 && !opts.quiet {
            eprintln!(
                "tzip u --content-addressed: hashing {} entries from {} \
                 (no --write-sha256 digest in CDR) …",
                missing_count, archive_url,
            );
        }
        let mut hashed = 0usize;
        for (idx, re) in existing.iter_mut().enumerate() {
            if re.sha256_digest.is_some() {
                continue;
            }
            if re.encrypted && pw_ref.is_none() {
                continue;
            }
            let mut sink = Sha256Sink(Sha256::new());
            arch.stream_entry_to(idx, pw_ref, &mut sink)
                .with_context(|| {
                    format!(
                        "s3 content-addressed hash pass: stream-hash entry {:?}",
                        re.name,
                    )
                })?;
            let digest = sink.0.finalize();
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&digest);
            re.sha256_digest = Some(arr);
            hashed += 1;
            if !opts.quiet && hashed.is_multiple_of(500) {
                eprintln!("  hashed {}/{}", hashed, missing_count);
            }
        }
    }
    drop(arch);

    // ── #283: content-addressed rebuild path ──────────────────
    // `tzip u s3://... --content-addressed` with no new entries
    // (and no --delete) rebuilds the object in place with
    // same-SHA256 bodies collapsed. Hybrid UploadPartCopy +
    // UploadPart via `multipart_rebuild_with_deletes` — the same
    // machinery the delete path uses.
    if opts.content_addressed && new_items.is_empty() && delete_matches.is_empty() {
        let target = backend
            .open_target()
            .with_context(|| format!("open remote target for {}", archive_url))?;
        return run_update_s3_dedup(
            &opts,
            &target,
            &object_url,
            &source_etag,
            &backend,
            orig_file_size,
            cd_offset,
            &existing,
            parent_gen,
        );
    }

    // ── Delete path — takes over whenever at least one entry matched ──
    if !delete_matches.is_empty() {
        let target = backend
            .open_target()
            .with_context(|| format!("open remote target for {}", archive_url))?;
        return run_update_s3_delete(
            &opts,
            &target,
            &object_url,
            &source_etag,
            &backend,
            orig_file_size,
            cd_offset,
            &existing,
            &delete_matches,
            new_items,
            columnar_schema,
            parent_gen,
        );
    }

    if !opts.quiet {
        eprintln!(
            "tzip: s3 append — object {} ({} bytes, etag {}), adding {} entries",
            archive_url,
            orig_file_size,
            source_etag,
            new_items.len()
        );
    }

    // ── 2. Encode new entries + rebuilt CDR to a temp file ───
    //
    // ZipWriter::new_at(temp, cd_offset) treats the temp file's
    // position 0 as *logical offset cd_offset*. Every new LFH and
    // the CDR we write carries absolute offsets that will be
    // correct once this temp file is appended after the kept
    // prefix in the final composed object.
    let mut temp = tempfile::NamedTempFile::new()
        .context("allocate temp file for s3 append tail")?;
    // #201: append-mode S3 update keeps the parent manifests (same
    // rationale as the local append path).
    let _ = parent_gen;
    let tail_len = encode_new_tail(
        &opts,
        temp.as_file_mut(),
        &existing,
        cd_offset,
        new_items,
        columnar_schema,
    )?;
    temp.as_file_mut()
        .sync_all()
        .context("fsync temp append tail")?;

    // ── 3. Decide dispatch: multipart, small-prefix multipart, or single-PUT ─
    //
    // Three paths:
    //   * `cd_offset + tail_len <= SINGLE_PUT_MAX_TOTAL`
    //     → single-PUT fallback: one atomic `PutObject`. Simple,
    //       fine for everyday small-archive growth.
    //   * `cd_offset < MIN_PART_SIZE` but combined size is big
    //     → `multipart_append_small_prefix` (issue #112): fetch
    //       the tiny prefix client-side, merge it with the first
    //       16 MiB of tail to form part 1, then stream the rest
    //       as normal 16 MiB parts. Avoids the broken-pipe risk
    //       of a huge single-PUT.
    //   * `cd_offset >= MIN_PART_SIZE`
    //     → standard multipart with server-side `UploadPartCopy`
    //       for the kept prefix (zero bytes cross the client).
    let target = backend
        .open_target()
        .with_context(|| format!("open remote target for {}", archive_url))?;

    let est_total = cd_offset + tail_len;

    // --resume-upload-id is only honoured when the dispatch picks
    // the canonical `multipart_append` path. The other two paths
    // (single-PUT fallback, small-prefix multipart) are v2
    // territory — their part structure is different enough that
    // resume would require its own planning.
    if opts.resume_upload_id.is_some() && (est_total <= SINGLE_PUT_MAX_TOTAL || cd_offset < MIN_PART_SIZE) {
        bail!(
            "--resume-upload-id is v1 scope-limited to the canonical multipart \
             append path (cd_offset ≥ 5 MiB AND combined body > 32 MiB). \
             The current inputs would dispatch through the single-PUT fallback \
             or the small-prefix multipart path instead — those are v2."
        );
    }

    if est_total <= SINGLE_PUT_MAX_TOTAL {
        single_put_fallback(
            &target,
            &object_url,
            &source_etag,
            cd_offset,
            &backend,
            orig_file_size,
            temp.path(),
            tail_len,
            opts.quiet,
        )
    } else if cd_offset < MIN_PART_SIZE {
        multipart_append_small_prefix(
            &target,
            &object_url,
            &source_etag,
            cd_offset,
            &backend,
            orig_file_size,
            temp.as_file_mut(),
            tail_len,
            opts.quiet,
        )
    } else {
        multipart_append(
            &target,
            &object_url,
            &source_etag,
            cd_offset,
            temp.as_file_mut(),
            tail_len,
            opts.quiet,
            opts.resume_upload_id.as_deref(),
            opts.verify_resume,
        )
    }
}

/// Write the new LFH+body records and the rebuilt CDR for the
/// append into `temp`. Returns the length of what we wrote.
///
/// Mirrors the shape of `update::run_update_append`'s steps 3-4b,
/// but writes to a fresh temp file instead of truncating-and-
/// seeking the archive's own fd.
fn encode_new_tail(
    opts: &Options,
    temp: &mut File,
    existing: &[crate::zipreader::ReadEntry],
    cd_offset: u64,
    new_items: Vec<WorkItem>,
    columnar_schema: Option<crate::columnar::ColumnarSchema>,
) -> Result<u64> {
    use std::io::BufWriter;
    temp.seek(SeekFrom::Start(0))?;
    // `BufWriter` capacity: 1 MiB is plenty for the tail. We're
    // not optimising for bulk throughput here — the body work
    // happens in the parallel encode downstream.
    let writer = BufWriter::with_capacity(1024 * 1024, temp.try_clone()?);
    let mut zw = ZipWriter::new_at(writer, cd_offset);

    for re in existing {
        zw.record_existing(re, re.lfh_offset);
    }

    let total_new_bytes: u64 = new_items.iter().map(|i| i.size).sum();
    let total_new_files = new_items.len() as u64;
    let progress = Arc::new(Progress::new(
        total_new_bytes,
        total_new_files,
        opts.quiet || opts.tui,
    ));

    // Set up an IndexSegment just like local append so new
    // entries' names / terms / facets land in `.segN` sentinels.
    let base_idx = existing.len() as u32;
    let want_any_segment = opts.index_names
        || !opts.index_terms.is_empty()
        || !opts.facet.is_empty()
        || columnar_schema.is_some();
    let mut seg = if want_any_segment {
        Some(crate::update::IndexSegment::new(opts, base_idx, columnar_schema)?)
    } else {
        None
    };
    // #183: S3 append-mode dedup. Seed the map from existing
    // entries that carry a plaintext SHA-256 in their TZIP_HASH
    // extra; new entries then dedup against both the existing set
    // and each other. The key includes method_on_wire + encrypted
    // so cross-method sharing never produces corrupt extraction
    // (same rule as local append).
    let mut seen: std::collections::HashMap<
        ([u8; 32], u16, bool),
        (u64, u64),
    > = std::collections::HashMap::new();
    let mut dedup_savings_bytes: u64 = 0;
    if opts.content_addressed {
        for re in existing {
            if let Some(hash) = re.sha256_digest {
                let key = (hash, re.method_on_wire, re.encrypted);
                seen.entry(key).or_insert((re.lfh_offset, re.comp_size));
            }
        }
    }
    let dedup_arg = if opts.content_addressed {
        Some((&mut seen, &mut dedup_savings_bytes))
    } else {
        None
    };
    crate::update::encode_items_into_writer(
        opts,
        new_items,
        &mut zw,
        &progress,
        seg.as_mut(),
        dedup_arg,
    )?;
    if opts.content_addressed && dedup_savings_bytes > 0 && !opts.quiet {
        eprintln!(
            "tzip u (s3): content-addressed dedup saved {} bytes in append mode",
            dedup_savings_bytes,
        );
    }

    // Emit .segN sentinels for the newly added entries.
    if let Some(mut s) = seg.take() {
        let (name_seg_n, term_seg_n, facet_seg_ns, columnar_seg_n, pdf_pages_seg_n) =
            crate::update::next_segment_numbers(existing, &opts.facet);
        crate::update::write_index_segment_entries(
            &mut zw,
            &mut s,
            opts,
            name_seg_n,
            term_seg_n,
            &facet_seg_ns,
            columnar_seg_n,
            pdf_pages_seg_n,
        )?;
    }

    let mut inner = zw.finish()?;
    inner.flush()?;
    // `ZipWriter::new_at(..., cd_offset)` stamps absolute offsets
    // on LFH / CDR records assuming the first byte it writes
    // lands at the *logical* offset `cd_offset` in the final
    // composed object. On disk we're still writing into a temp
    // file that starts at position 0, so the tail's length is
    // whatever the *inner* BufWriter position is now — not the
    // logical ZipWriter position.
    let tail_len = inner.get_mut().stream_position()?;
    drop(inner);
    progress.finish("tail encoded");
    Ok(tail_len)
}

/// Phase 5b columnar-schema resolver shared with local update —
/// pull the schema off the existing base sidecar when the user
/// passed `--write-columnar` (bare) so new entries' columns
/// align with what's already stored.
fn resolve_columnar_schema_for_s3(
    opts: &Options,
    arch: &mut Archive,
) -> Result<Option<crate::columnar::ColumnarSchema>> {
    crate::update::resolve_columnar_schema_for_update(opts, arch)
}

/// Common error-reporting path for a failed multipart upload.
/// Attempts `AbortMultipartUpload` and — regardless of whether
/// that call itself succeeds — prints the upload id + object url
/// so an operator can clean up by hand if we left anything behind.
///
/// Without this, a failed `AbortMultipartUpload` silently left an
/// orphaned in-progress upload in S3, billable until the bucket's
/// `AbortIncompleteMultipartUpload` lifecycle rule GCs it (if one
/// is configured at all).
fn report_failed_multipart(
    target: &S3Target,
    object_url: &str,
    upload_id: &str,
    quiet: bool,
) {
    if !quiet {
        eprintln!(
            "tzip: upload failed, aborting multipart upload (upload_id={})",
            upload_id
        );
    }
    match target.abort_multipart_upload(upload_id) {
        Ok(()) => {
            if !quiet {
                eprintln!(
                    "tzip: AbortMultipartUpload succeeded — no orphan left on {}",
                    object_url
                );
            }
        }
        Err(abort_err) => {
            // Always surface this — even in --quiet — because
            // silent orphan storage is exactly the thing we're
            // trying to avoid.
            eprintln!(
                "tzip: WARNING — AbortMultipartUpload ALSO failed: {}",
                abort_err
            );
            eprintln!(
                "tzip: orphaned multipart upload on {} (upload_id={})",
                object_url, upload_id
            );
            eprintln!(
                "tzip: S3 will bill for the orphan's part storage until you \
                 manually abort it; e.g.\n\
                 tzip:   aws s3api abort-multipart-upload \\\n\
                 tzip:     --bucket <BUCKET> --key <KEY> --upload-id {}\n\
                 tzip: (or let the bucket's AbortIncompleteMultipartUpload \
                 lifecycle rule GC it)",
                upload_id
            );
        }
    }
}

/// Multipart append: server-side copy for `[0, cd_offset)` + new
/// upload for the tail + atomic Complete.
///
/// When `resume_upload_id` is Some, tzip skips `CreateMultipartUpload`
/// and instead calls `ListParts` against the supplied UploadId to
/// discover which parts are already uploaded. The part sequence is
/// deterministic given `(cd_offset, tail_len)`, so we walk the
/// same plan as a fresh run — but for any part-number already in
/// the ListParts result, we reuse its ETag instead of re-executing
/// the operation. Zero re-upload cost for every part that landed
/// before the interruption.
#[allow(clippy::too_many_arguments)]
fn multipart_append(
    target: &S3Target,
    object_url: &str,
    source_etag: &str,
    cd_offset: u64,
    temp: &mut File,
    tail_len: u64,
    quiet: bool,
    resume_upload_id: Option<&str>,
    verify_resume: bool,
) -> Result<()> {
    // Resume: adopt the caller's UploadId + the parts S3 already
    // has for it. Fresh run: create a new MPU.
    let upload_id;
    let existing: std::collections::BTreeMap<u32, String>;
    if let Some(id) = resume_upload_id {
        upload_id = id.to_string();
        let listed = target.list_parts(&upload_id).with_context(|| {
            format!(
                "ListParts for resume (upload_id={}, object={})",
                upload_id, object_url
            )
        })?;
        if !quiet {
            eprintln!(
                "tzip: resuming multipart upload {} — {} parts already uploaded",
                upload_id,
                listed.len()
            );
        }
        existing = listed.into_iter().map(|p| (p.part_number, p.etag)).collect();
    } else {
        upload_id = target.create_multipart_upload()?;
        if !quiet {
            eprintln!("tzip: multipart upload {} started", upload_id);
        }
        existing = std::collections::BTreeMap::new();
    }

    // Guard the whole upload so any `?` bail propagates through
    // abort-on-error.
    let result = (|| -> Result<Vec<CompletedPart>> {
        let mut parts: Vec<CompletedPart> = Vec::new();
        let mut part_number: u32 = 1;

        // ── Phase A: UploadPartCopy over the kept prefix. ──
        //
        // Split `[0, cd_offset)` into ≤ MAX_COPY_PART_SIZE
        // chunks, each ≥ MIN_PART_SIZE (except possibly the
        // last, but here the last copy chunk always precedes
        // the Phase-B upload parts, so it is NOT the final
        // part and must still clear 5 MiB).
        //
        // For cd_offset < MIN_PART_SIZE the caller should have
        // dispatched to the single-PUT fallback already — we
        // assert that here.
        if cd_offset < MIN_PART_SIZE {
            bail!(
                "multipart_append called with cd_offset {} < MIN_PART_SIZE; \
                 use single_put_fallback",
                cd_offset
            );
        }
        let mut start: u64 = 0;
        while start < cd_offset {
            let remaining = cd_offset - start;
            let this_part = if remaining > MAX_COPY_PART_SIZE + MIN_PART_SIZE {
                MAX_COPY_PART_SIZE
            } else if remaining > MAX_COPY_PART_SIZE {
                // Would leave < MIN_PART_SIZE for the next
                // copy part, which S3 rejects. Split
                // evenly: half now, half next.
                remaining / 2
            } else {
                remaining
            };
            let end_inclusive = start + this_part - 1;
            if let Some(etag) = existing.get(&part_number) {
                // Part already uploaded on a prior interrupted run.
                // Trust S3's record (it's a hash of what landed);
                // skip the UploadPartCopy call.
                if !quiet {
                    eprintln!(
                        "tzip: part #{} already uploaded (resume) — skipping copy of \
                         bytes {}-{}",
                        part_number, start, end_inclusive
                    );
                }
                parts.push(CompletedPart {
                    part_number,
                    etag: etag.clone(),
                });
            } else {
                if !quiet {
                    eprintln!(
                        "tzip: upload-part-copy #{}  bytes {}-{} ({} MiB)",
                        part_number,
                        start,
                        end_inclusive,
                        this_part / (1024 * 1024)
                    );
                }
                let etag = target.upload_part_copy(
                    &upload_id,
                    part_number,
                    start,
                    end_inclusive,
                    source_etag,
                )?;
                parts.push(CompletedPart { part_number, etag });
            }
            part_number += 1;
            start += this_part;
        }

        // ── Phase B: UploadPart over the new tail ──
        //
        // Split the tail into UPLOAD_PART_SIZE chunks. Every
        // non-last chunk must be ≥ MIN_PART_SIZE (S3 limit).
        // If the tail is smaller than MIN_PART_SIZE, we send
        // it as a single final part — the last part is exempt
        // from the 5 MiB floor.
        if tail_len == 0 {
            bail!("S3 append tail length is zero; no new entries encoded?");
        }
        let mut uploaded: u64 = 0;
        while uploaded < tail_len {
            let remaining = tail_len - uploaded;
            // If > 2 * UPLOAD_PART_SIZE left, send one chunk.
            // Otherwise send the rest as the final (possibly
            // small) part.
            let this_part = if remaining > 2 * UPLOAD_PART_SIZE {
                UPLOAD_PART_SIZE
            } else {
                remaining
            };
            if let Some(etag) = existing.get(&part_number) {
                if verify_resume {
                    verify_tail_part_md5(temp, uploaded, this_part, part_number, etag)
                        .with_context(|| {
                            format!(
                                "verify-resume: tail part #{} (upload_id={}, object={})",
                                part_number, upload_id, object_url
                            )
                        })?;
                    if !quiet {
                        eprintln!(
                            "tzip: part #{} already uploaded (resume) — verified {} MiB tail",
                            part_number,
                            this_part.div_ceil(1024 * 1024)
                        );
                    }
                } else if !quiet {
                    eprintln!(
                        "tzip: part #{} already uploaded (resume) — skipping {} MiB tail",
                        part_number,
                        this_part.div_ceil(1024 * 1024)
                    );
                }
                parts.push(CompletedPart {
                    part_number,
                    etag: etag.clone(),
                });
            } else {
                if !quiet {
                    eprintln!(
                        "tzip: upload-part     #{}  {} MiB (new tail)",
                        part_number,
                        this_part.div_ceil(1024 * 1024)
                    );
                }
                let etag = target.upload_part_from_file(
                    &upload_id,
                    part_number,
                    temp,
                    uploaded,
                    this_part,
                )?;
                parts.push(CompletedPart { part_number, etag });
            }
            part_number += 1;
            uploaded += this_part;
        }

        // Sanity-check on resume: S3 reporting a part beyond our
        // plan means the inputs don't match the original run
        // (composed object would be corrupt). Fail before Complete.
        if let Some(&max_existing) = existing.keys().max() {
            if max_existing >= part_number {
                bail!(
                    "resume: S3 reports part #{} exists under this UploadId, but \
                     our plan only has {} parts. The inputs likely changed between \
                     the original run and this --resume-upload-id — aborting before \
                     Complete to avoid writing a corrupt object.",
                    max_existing,
                    part_number - 1
                );
            }
        }

        Ok(parts)
    })();

    let parts = match result {
        Ok(p) => p,
        Err(e) => {
            report_failed_multipart(target, object_url, &upload_id, quiet);
            return Err(e.context("s3 multipart upload"));
        }
    };

    // ── Phase C: atomic CompleteMultipartUpload ──
    //
    // Pass If-Match: <original-etag> so a concurrent writer that
    // replaced the object between our open and this call fails
    // this with 412 (no partial writes land, no data lost).
    // Custom endpoints (MinIO / LocalStack) may ignore If-Match;
    // callers who need the CAS must run against real S3 or a
    // backend that honours it.
    let if_match = if target.uses_custom_endpoint() {
        None
    } else {
        Some(source_etag)
    };
    let new_etag = match target
        .complete_multipart_upload(&upload_id, &parts, if_match)
    {
        Ok(etag) => etag,
        Err(e) => {
            // Complete itself failed. The live object is unchanged
            // (CAS held), but S3 keeps the staged parts billable
            // until either an Abort succeeds or the bucket's
            // `AbortIncompleteMultipartUpload` lifecycle rule GCs
            // them — not every bucket has one. Try the Abort now
            // and surface the UploadId either way so an operator
            // can clean up by hand if needed.
            report_failed_multipart(target, object_url, &upload_id, quiet);
            return Err(e.context("CompleteMultipartUpload"));
        }
    };

    if !quiet {
        eprintln!(
            "tzip: s3 append complete — new etag {} for {}",
            new_etag, object_url
        );
    }
    Ok(())
}

/// `--verify-resume` spot-check for a Phase-B tail part.
///
/// Re-reads `len` bytes from `temp` at `offset`, computes MD5, and
/// compares to the server-reported ETag. S3's ETag for an individual
/// UploadPart (simple-body, no SSE-C / no SSE-KMS) is quoted MD5
/// hex, so a mismatch means the resume's tail bytes don't match
/// what the original run uploaded — nearly always because the
/// new-entry inputs or compression flags changed between runs.
///
/// Returns Ok on match; Err with the regenerated + server-reported
/// MD5 on mismatch so the operator can see both.
///
/// Caveats (documented in the CLI help):
///   * SSE-C / SSE-KMS encryption changes ETag semantics — MD5
///     doesn't apply. v1 of `--verify-resume` doesn't detect that
///     and may report a spurious mismatch. Future work: use the
///     Nov-2026 `GetPart` API to compare raw bytes instead.
///   * Phase-A UploadPartCopy parts are already covered by the
///     source-ETag If-Match guard that runs before this helper.
fn verify_tail_part_md5(
    temp: &mut File,
    offset: u64,
    len: u64,
    part_number: u32,
    server_etag: &str,
) -> Result<()> {
    use md5::{Digest, Md5};
    temp.seek(SeekFrom::Start(offset))
        .with_context(|| format!("seek temp to {} for verify", offset))?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let want = std::cmp::min(buf.len() as u64, remaining) as usize;
        temp.read_exact(&mut buf[..want])
            .with_context(|| format!("read {} bytes from temp for verify", want))?;
        hasher.update(&buf[..want]);
        remaining -= want as u64;
    }
    let local_hex = format!("{:x}", hasher.finalize());
    let server_hex = server_etag.trim_matches('"').to_ascii_lowercase();
    if local_hex != server_hex {
        bail!(
            "verify-resume: part #{} MD5 mismatch — server {} vs regenerated {}. \
             The resume inputs don't match the original run; refusing to Complete \
             (would produce a corrupt object). If the object uses SSE-C / SSE-KMS, \
             ETag isn't MD5 and --verify-resume can't check content in v1.",
            part_number,
            server_hex,
            local_hex,
        );
    }
    Ok(())
}

/// Multipart append when the kept prefix is below `MIN_PART_SIZE`
/// but the resulting object is too large for a single-PUT to be
/// reliable (issue #112).
///
/// `UploadPartCopy` can't carry a sub-5-MiB region alone — S3
/// rejects every non-last part < `MIN_PART_SIZE`. So we fetch the
/// small prefix client-side (one Range GET), concatenate it with
/// the first 16 MiB of our locally-encoded tail in memory, and
/// send that as part #1 via `UploadPart`. Every subsequent part
/// streams directly from the temp file via `upload_part_from_file`
/// — no extra memory.
///
/// Peak memory for this path: `cd_offset + UPLOAD_PART_SIZE`
/// (prefix + part-1 tail slice), bounded above by `MIN_PART_SIZE +
/// UPLOAD_PART_SIZE = 21 MiB`.
///
/// The CAS story is identical to `multipart_append`: `If-Match` on
/// `CompleteMultipartUpload` guarantees the live object only
/// swaps if its ETag still matches what we opened.
#[allow(clippy::too_many_arguments)] // S3 append path: each arg is a distinct piece of CAS context (target, url, etag, offset, backend, size, temp, tail, quiet).
fn multipart_append_small_prefix(
    target: &S3Target,
    object_url: &str,
    source_etag: &str,
    cd_offset: u64,
    backend: &RemoteBackend,
    orig_file_size: u64,
    temp: &mut File,
    tail_len: u64,
    quiet: bool,
) -> Result<()> {
    if !quiet {
        eprintln!(
            "tzip: cd_offset {} < 5 MiB with {}-byte tail — using small-prefix multipart (issue #112 path)",
            cd_offset, tail_len
        );
    }

    // Phase A: fetch the small prefix client-side. Same open-pattern
    // as `single_put_fallback`; capped at `cd_offset < MIN_PART_SIZE`
    // so the buffer is at most ~5 MiB.
    let mut src = backend
        .open_source_with_len(orig_file_size)
        .with_context(|| format!("re-open remote source for prefix fetch of {}", object_url))?;
    let mut prefix = vec![0u8; cd_offset as usize];
    src.seek(SeekFrom::Start(0))
        .context("seek remote source to 0")?;
    src.read_exact(&mut prefix)
        .context("read prefix bytes from s3 source")?;

    let upload_id = target.create_multipart_upload()?;
    if !quiet {
        eprintln!("tzip: multipart upload {} started", upload_id);
    }

    let result = (|| -> Result<Vec<CompletedPart>> {
        let mut parts: Vec<CompletedPart> = Vec::new();
        let mut part_number: u32 = 1;

        // Phase B: part #1 = prefix + first slice of tail. Sized to
        // reach UPLOAD_PART_SIZE (16 MiB) so this is a healthy
        // non-last part — well above S3's 5 MiB floor.
        //
        // If the entire tail is smaller than
        // `UPLOAD_PART_SIZE - cd_offset`, we send prefix + all tail
        // as a single (final) part — multipart with exactly one
        // part. S3 permits that: last part is exempt from 5 MiB.
        // But in practice we only reach this function when
        // cd_offset + tail_len > SINGLE_PUT_MAX_TOTAL (32 MiB), so
        // part #1 always clears MIN_PART_SIZE.
        let tail_for_part1 = (UPLOAD_PART_SIZE.saturating_sub(cd_offset)).min(tail_len);
        let mut part1 = prefix;
        part1.reserve(tail_for_part1 as usize);
        let before = part1.len();
        part1.resize(before + tail_for_part1 as usize, 0);
        temp.seek(SeekFrom::Start(0))?;
        temp.read_exact(&mut part1[before..])
            .context("read tail slice for part 1")?;
        if !quiet {
            eprintln!(
                "tzip: upload-part     #{}  {} MiB (prefix {} + tail {} bytes)",
                part_number,
                (part1.len() as u64).div_ceil(1024 * 1024),
                cd_offset,
                tail_for_part1,
            );
        }
        let etag = target.upload_part(&upload_id, part_number, &part1)?;
        parts.push(CompletedPart { part_number, etag });
        part_number += 1;
        drop(part1);

        // Phase C: remaining tail. Each chunk is UPLOAD_PART_SIZE
        // (16 MiB) except the last, which takes everything left
        // and is exempt from MIN_PART_SIZE.
        let mut uploaded: u64 = tail_for_part1;
        while uploaded < tail_len {
            let remaining = tail_len - uploaded;
            let this_part = if remaining > 2 * UPLOAD_PART_SIZE {
                UPLOAD_PART_SIZE
            } else {
                remaining
            };
            if !quiet {
                eprintln!(
                    "tzip: upload-part     #{}  {} MiB (new tail)",
                    part_number,
                    this_part.div_ceil(1024 * 1024)
                );
            }
            let etag = target.upload_part_from_file(
                &upload_id,
                part_number,
                temp,
                uploaded,
                this_part,
            )?;
            parts.push(CompletedPart { part_number, etag });
            part_number += 1;
            uploaded += this_part;
        }

        Ok(parts)
    })();

    let parts = match result {
        Ok(p) => p,
        Err(e) => {
            report_failed_multipart(target, object_url, &upload_id, quiet);
            return Err(e.context("s3 multipart upload (small prefix)"));
        }
    };

    // Phase D: atomic Complete, same CAS semantics as `multipart_append`.
    let if_match = if target.uses_custom_endpoint() {
        None
    } else {
        Some(source_etag)
    };
    let new_etag = match target
        .complete_multipart_upload(&upload_id, &parts, if_match)
    {
        Ok(etag) => etag,
        Err(e) => {
            report_failed_multipart(target, object_url, &upload_id, quiet);
            return Err(e.context("CompleteMultipartUpload"));
        }
    };

    if !quiet {
        eprintln!(
            "tzip: s3 append complete — new etag {} for {}",
            new_etag, object_url
        );
    }
    Ok(())
}

/// Small-archive fallback: when the kept prefix is below
/// `MIN_PART_SIZE` **AND** the combined result fits in
/// `SINGLE_PUT_MAX_TOTAL`, fetch the prefix, concat with the new
/// tail, send one `PutObject` with `If-Match` for the same CAS
/// semantics. For larger combined bodies see
/// `multipart_append_small_prefix` (issue #112).
#[allow(clippy::too_many_arguments)] // Mirrors `multipart_append_small_prefix` but writes via `PutObject`; keep the signature parallel for comparison.
fn single_put_fallback(
    target: &S3Target,
    object_url: &str,
    source_etag: &str,
    cd_offset: u64,
    backend: &RemoteBackend,
    orig_file_size: u64,
    temp_path: &Path,
    tail_len: u64,
    quiet: bool,
) -> Result<()> {
    if !quiet {
        eprintln!(
            "tzip: cd_offset {} < 5 MiB, total ≤ {} MiB — using single-PUT fallback",
            cd_offset,
            SINGLE_PUT_MAX_TOTAL / (1024 * 1024)
        );
    }
    // Re-open the source for a single Range GET; cheaper than
    // threading the original source through every function.
    let mut src = backend
        .open_source_with_len(orig_file_size)
        .with_context(|| format!("re-open remote source for prefix fetch of {}", object_url))?;
    let mut prefix = vec![0u8; cd_offset as usize];
    src.seek(SeekFrom::Start(0))
        .context("seek remote source to 0")?;
    src.read_exact(&mut prefix)
        .context("read prefix bytes from remote source")?;
    // Concatenate prefix + temp tail into a single buffer. The
    // caller ensures `cd_offset + tail_len <= SINGLE_PUT_MAX_TOTAL`
    // (32 MiB) so this request body stays well under the point
    // where single PUT reliability degrades. Beyond that cap, the
    // dispatcher routes through `multipart_append_small_prefix`
    // instead (issue #112).
    let mut buf = prefix;
    buf.reserve(tail_len as usize);
    let mut temp_file = File::open(temp_path).context("reopen temp tail for PUT")?;
    let mut tail = Vec::with_capacity(tail_len as usize);
    temp_file
        .read_to_end(&mut tail)
        .context("read temp tail bytes")?;
    buf.extend_from_slice(&tail);

    let if_match = if target.uses_custom_endpoint() {
        None
    } else {
        Some(source_etag)
    };
    let new_etag = target.put_object_if_match(&buf, if_match)?;
    if !quiet {
        eprintln!(
            "tzip: s3 append complete — new etag {} for {} ({} bytes)",
            new_etag,
            object_url,
            buf.len()
        );
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────
// Delete path (`tzip u --delete GLOB s3://...`)
// ─────────────────────────────────────────────────────────────────

/// One kept entry's view: its byte span in the source object and
/// its new `lfh_offset` in the composed-after-delete object.
///
/// `source_start` is the entry's original `lfh_offset`. `source_end`
/// is the next entry's `lfh_offset` (or the archive's `cd_offset`
/// for the last entry) — the entry's LFH+body occupies exactly
/// `[source_start, source_end)` in the source object.
///
/// `new_lfh_offset = source_start - (cumulative deleted bytes
/// before this entry)`. The rewritten CDR reports this new offset,
/// so a reader of the composed object can locate the LFH+body at
/// the shifted position.
struct KeptSpan {
    source_start: u64,
    source_end: u64,
    new_lfh_offset: u64,
    entry: crate::zipreader::ReadEntry,
}

/// Minimum bytes a keep-range needs for direct server-side
/// `UploadPartCopy`. Below this we fall back to a client-side
/// Range GET and bundle with other small bytes into a single
/// `UploadPart`. Anything above goes straight to
/// `UploadPartCopy` (zero bytes cross our wire).
///
/// Keeping this equal to `MIN_PART_SIZE` means a single keep-range
/// at exactly 5 MiB qualifies for direct copy — anything less and
/// S3 would reject the part anyway for being under the non-last-
/// part floor.
const COPY_THRESHOLD: u64 = MIN_PART_SIZE;

/// Append + delete entrypoint. `delete_matches` must be non-empty;
/// callers who have nothing to delete should take the pure-add
/// path. Composed object layout is `[keep_bytes][new_entries][new CDR]`,
/// assembled into one multipart upload.
#[allow(clippy::too_many_arguments)]
fn run_update_s3_delete(
    opts: &Options,
    target: &S3Target,
    object_url: &str,
    source_etag: &str,
    backend: &RemoteBackend,
    orig_file_size: u64,
    cd_offset: u64,
    existing: &[crate::zipreader::ReadEntry],
    delete_matches: &HashSet<String>,
    new_items: Vec<WorkItem>,
    columnar_schema: Option<crate::columnar::ColumnarSchema>,
    parent_gen: u64,
) -> Result<()> {
    // ── 1. Compute kept spans and shifted offsets ──────────────
    let mut kept_spans: Vec<KeptSpan> = Vec::with_capacity(existing.len());
    let mut deleted_bytes_so_far: u64 = 0;
    for (i, entry) in existing.iter().enumerate() {
        let source_end = if i + 1 < existing.len() {
            existing[i + 1].lfh_offset
        } else {
            cd_offset
        };
        if delete_matches.contains(&entry.name) {
            deleted_bytes_so_far += source_end - entry.lfh_offset;
        } else {
            let new_lfh_offset = entry.lfh_offset - deleted_bytes_so_far;
            kept_spans.push(KeptSpan {
                source_start: entry.lfh_offset,
                source_end,
                new_lfh_offset,
                entry: entry.clone(),
            });
        }
    }

    let total_kept_bytes: u64 = kept_spans
        .iter()
        .map(|s| s.source_end - s.source_start)
        .sum();

    // ── 2. Coalesce adjacent kept-entry spans into byte ranges ─
    //
    // Two kept entries are adjacent when the first's `source_end`
    // equals the second's `source_start`. That's the common case
    // when the user deletes a stretch of consecutive entries (CDR
    // order) and leaves everything on either side untouched. The
    // fewer / longer the ranges, the more we can offload to
    // `UploadPartCopy`.
    let mut keep_ranges: Vec<(u64, u64)> = Vec::new();
    for span in &kept_spans {
        match keep_ranges.last_mut() {
            Some(last) if last.1 == span.source_start => {
                last.1 = span.source_end;
            }
            _ => keep_ranges.push((span.source_start, span.source_end)),
        }
    }

    if !opts.quiet {
        eprintln!(
            "tzip: s3 delete+add — object {} ({} bytes, etag {}): keep {}, delete {}, add {}; \
             keep-ranges={}, deleted bytes={}",
            object_url,
            orig_file_size,
            source_etag,
            kept_spans.len(),
            delete_matches.len(),
            new_items.len(),
            keep_ranges.len(),
            deleted_bytes_so_far,
        );
    }

    // ── 3. Encode new entries + rebuilt CDR to temp ────────────
    //
    // The CDR carries shifted `lfh_offset`s for kept entries. New
    // entries' LFHs start at logical offset `total_kept_bytes` in
    // the composed object, so `ZipWriter::new_at(temp,
    // total_kept_bytes)` treats temp position 0 as that logical
    // offset.
    let mut temp = tempfile::NamedTempFile::new()
        .context("allocate temp file for s3 delete tail")?;
    let tail_len = encode_delete_tail(
        opts,
        temp.as_file_mut(),
        &kept_spans,
        total_kept_bytes,
        new_items,
        columnar_schema,
        parent_gen,
    )?;
    temp.as_file_mut()
        .sync_all()
        .context("fsync temp delete tail")?;

    // ── 4. Multipart upload: UploadPartCopy over big keep-ranges, ─
    // ─    UploadPart for small keep-ranges and the tail ────────
    multipart_rebuild_with_deletes(
        target,
        object_url,
        source_etag,
        backend,
        orig_file_size,
        &keep_ranges,
        temp.as_file_mut(),
        tail_len,
        opts.quiet,
    )
}

/// Encode the new tail for the delete path: a CDR listing kept
/// entries at their shifted `new_lfh_offset`s, followed by any
/// new entries (bodies + fresh CDR records), finished off with a
/// proper EOCD.
///
/// Mirrors `encode_new_tail`, but
/// (a) starts `ZipWriter::new_at` at `total_kept_bytes` (so new
///     entries' LFH offsets in the composed object are correct)
/// (b) records kept entries with `span.new_lfh_offset` rather
///     than `entry.lfh_offset` (so the CDR entries point to the
///     right place after the shift).
fn encode_delete_tail(
    opts: &Options,
    temp: &mut File,
    kept_spans: &[KeptSpan],
    total_kept_bytes: u64,
    new_items: Vec<WorkItem>,
    columnar_schema: Option<crate::columnar::ColumnarSchema>,
    parent_gen: u64,
) -> Result<u64> {
    use std::io::BufWriter;
    temp.seek(SeekFrom::Start(0))?;
    let writer = BufWriter::with_capacity(1024 * 1024, temp.try_clone()?);
    let mut zw = ZipWriter::new_at(writer, total_kept_bytes);

    // Record kept entries in the new CDR with their SHIFTED offsets.
    // #201: drop stale manifest sentinels; the fresh ones we emit at
    // the end supersede them in the new CDR.
    for span in kept_spans {
        if span.entry.name == crate::manifest::MANIFEST_ENTRY_NAME
            || span.entry.name == crate::manifest::MANIFEST_V2_ENTRY_NAME
        {
            continue;
        }
        zw.record_existing(&span.entry, span.new_lfh_offset);
    }

    let total_new_bytes: u64 = new_items.iter().map(|i| i.size).sum();
    let total_new_files = new_items.len() as u64;
    let progress = Arc::new(Progress::new(
        total_new_bytes,
        total_new_files,
        opts.quiet || opts.tui,
    ));

    let base_idx = kept_spans.len() as u32;
    let want_any_segment = opts.index_names
        || !opts.index_terms.is_empty()
        || !opts.facet.is_empty()
        || columnar_schema.is_some();
    let mut seg = if want_any_segment {
        Some(crate::update::IndexSegment::new(opts, base_idx, columnar_schema)?)
    } else {
        None
    };
    // #183: S3 delete-path dedup. Mirror the append path: seed from
    // the kept entries' (hash, method, encrypted) triples, dedup new
    // encoded entries against that set.
    let mut seen: std::collections::HashMap<
        ([u8; 32], u16, bool),
        (u64, u64),
    > = std::collections::HashMap::new();
    let mut dedup_savings_bytes: u64 = 0;
    if opts.content_addressed {
        for span in kept_spans {
            if let Some(hash) = span.entry.sha256_digest {
                let key = (hash, span.entry.method_on_wire, span.entry.encrypted);
                seen.entry(key)
                    .or_insert((span.new_lfh_offset, span.entry.comp_size));
            }
        }
    }
    let dedup_arg = if opts.content_addressed {
        Some((&mut seen, &mut dedup_savings_bytes))
    } else {
        None
    };
    crate::update::encode_items_into_writer(
        opts,
        new_items,
        &mut zw,
        &progress,
        seg.as_mut(),
        dedup_arg,
    )?;
    if opts.content_addressed && dedup_savings_bytes > 0 && !opts.quiet {
        eprintln!(
            "tzip u (s3): content-addressed dedup saved {} bytes (delete rebuild)",
            dedup_savings_bytes,
        );
    }

    // `.segN` sentinel numbering needs the kept entries' existing
    // segment numbers. Build a `ReadEntry` slice from kept_spans.
    if let Some(mut s) = seg.take() {
        let existing_for_seg: Vec<crate::zipreader::ReadEntry> =
            kept_spans.iter().map(|k| k.entry.clone()).collect();
        let (name_seg_n, term_seg_n, facet_seg_ns, columnar_seg_n, pdf_pages_seg_n) =
            crate::update::next_segment_numbers(&existing_for_seg, &opts.facet);
        crate::update::write_index_segment_entries(
            &mut zw,
            &mut s,
            opts,
            name_seg_n,
            term_seg_n,
            &facet_seg_ns,
            columnar_seg_n,
            pdf_pages_seg_n,
        )?;
    }

    // #201: fresh v1 + v2 manifest sentinels at parent_gen + 1.
    crate::update::emit_update_manifests(&mut zw, opts, parent_gen + 1)?;

    let mut inner = zw.finish()?;
    inner.flush()?;
    let tail_len = inner.get_mut().stream_position()?;
    drop(inner);
    progress.finish("tail encoded");
    Ok(tail_len)
}

/// #283: `tzip u s3://... --content-addressed` with no new entries
/// and no `--delete`. Collapses bodies that share
/// (sha256, method_on_wire, encrypted) via the same hybrid
/// `UploadPartCopy` + `UploadPart` machinery the delete path uses.
///
/// Layout of the composed object:
///   `[kept_bodies in CDR order, no gaps][manifest LFH+bodies][new CDR]`
///
/// First occurrence of each (sha, method, encrypted) wins the body
/// slot; later occurrences get a CDR record pointing at the winner's
/// shifted `lfh_offset`. Manifest sentinels drop out; fresh ones at
/// `parent_gen + 1` are appended to the tail.
#[allow(clippy::too_many_arguments)]
fn run_update_s3_dedup(
    opts: &Options,
    target: &S3Target,
    object_url: &str,
    source_etag: &str,
    backend: &RemoteBackend,
    orig_file_size: u64,
    cd_offset: u64,
    existing: &[crate::zipreader::ReadEntry],
    parent_gen: u64,
) -> Result<()> {
    use std::collections::HashMap;

    // ── 1. Decide kept vs duplicate, in CDR order ──────────────
    //
    // Walk `existing`. For each entry compute `source_end` (next
    // entry's `lfh_offset` or `cd_offset` for the last one). Drop
    // manifest sentinels unconditionally — fresh ones get stamped
    // at `parent_gen + 1`. For the rest, dedup on
    // (sha256, method_on_wire, encrypted) — matching
    // `write_entry_maybe_dedup_keyed` so extracted bytes stay
    // correct. An entry without `sha256_digest` (AE-2 encrypted
    // without the password) always survives.
    let mut kept_spans: Vec<KeptSpan> = Vec::with_capacity(existing.len());
    // Parallel to `existing`: for every input entry, the
    // `new_lfh_offset` its CDR record should point at. For kept
    // entries that's its own shifted offset; for duplicates, the
    // winner's shifted offset. Sentinel entries get `0` (unused —
    // their CDR records are skipped in `encode_dedup_tail`).
    let mut per_entry_new_lfh: Vec<u64> = Vec::with_capacity(existing.len());
    let mut seen: HashMap<([u8; 32], u16, bool), u64> = HashMap::new();
    let mut deduped_bytes_so_far: u64 = 0;
    let mut dup_count: u64 = 0;
    let mut dup_bytes: u64 = 0;
    let mut dropped_sentinels: u64 = 0;

    for (i, entry) in existing.iter().enumerate() {
        let source_end = if i + 1 < existing.len() {
            existing[i + 1].lfh_offset
        } else {
            cd_offset
        };
        let body_bytes = source_end - entry.lfh_offset;

        if entry.name == crate::manifest::MANIFEST_ENTRY_NAME
            || entry.name == crate::manifest::MANIFEST_V2_ENTRY_NAME
        {
            deduped_bytes_so_far += body_bytes;
            per_entry_new_lfh.push(0);
            dropped_sentinels += 1;
            continue;
        }

        let dedup_key = entry
            .sha256_digest
            .map(|hash| (hash, entry.method_on_wire, entry.encrypted));

        if let Some(key) = dedup_key {
            if let Some(&prior_lfh) = seen.get(&key) {
                deduped_bytes_so_far += body_bytes;
                per_entry_new_lfh.push(prior_lfh);
                dup_count += 1;
                dup_bytes += body_bytes;
                continue;
            }
        }

        let new_lfh_offset = entry.lfh_offset - deduped_bytes_so_far;
        if let Some(key) = dedup_key {
            seen.insert(key, new_lfh_offset);
        }
        kept_spans.push(KeptSpan {
            source_start: entry.lfh_offset,
            source_end,
            new_lfh_offset,
            entry: entry.clone(),
        });
        per_entry_new_lfh.push(new_lfh_offset);
    }

    let total_kept_bytes: u64 = kept_spans
        .iter()
        .map(|s| s.source_end - s.source_start)
        .sum();

    // ── 2. Coalesce adjacent kept-entry spans into byte ranges ─
    //
    // Adjacency: previous span's `source_end` equals this span's
    // `source_start`. Longer merged ranges mean more work offloads
    // to `UploadPartCopy`; fragmented runs fall back to client-
    // buffered `UploadPart`.
    let mut keep_ranges: Vec<(u64, u64)> = Vec::new();
    for span in &kept_spans {
        match keep_ranges.last_mut() {
            Some(last) if last.1 == span.source_start => {
                last.1 = span.source_end;
            }
            _ => keep_ranges.push((span.source_start, span.source_end)),
        }
    }

    // ── 3. Short-circuit when there's genuinely nothing to do ──
    //
    // No duplicates AND no stale manifests → rebuilding would just
    // byte-for-byte reupload the object with a fresh manifest.
    // That's wasted egress + MPU complete; skip.
    if dup_count == 0 && dropped_sentinels == 0 {
        if !opts.quiet {
            eprintln!(
                "tzip u s3 --content-addressed: nothing to collapse \
                 ({} entries scanned, 0 duplicates, 0 manifests to re-stamp). \
                 Object {} left unchanged.",
                existing.len(),
                object_url,
            );
        }
        return Ok(());
    }

    if !opts.quiet {
        eprintln!(
            "tzip: s3 dedup — object {} ({} bytes, etag {}): keep {}, \
             collapse {} duplicate bodies ({} bytes), drop {} stale manifest(s); \
             keep-ranges={}",
            object_url,
            orig_file_size,
            source_etag,
            kept_spans.len(),
            dup_count,
            dup_bytes,
            dropped_sentinels,
            keep_ranges.len(),
        );
    }

    // ── 4. Encode the new tail: fresh CDR + fresh manifests ───
    let mut temp = tempfile::NamedTempFile::new()
        .context("allocate temp file for s3 dedup tail")?;
    let tail_len = encode_dedup_tail(
        opts,
        temp.as_file_mut(),
        existing,
        &per_entry_new_lfh,
        total_kept_bytes,
        parent_gen,
    )?;
    temp.as_file_mut()
        .sync_all()
        .context("fsync temp dedup tail")?;

    // ── 5. Hybrid multipart rebuild (reuses the delete-path mover) ─
    multipart_rebuild_with_deletes(
        target,
        object_url,
        source_etag,
        backend,
        orig_file_size,
        &keep_ranges,
        temp.as_file_mut(),
        tail_len,
        opts.quiet,
    )
}

/// Encode the dedup tail: a fresh CDR that lists every non-sentinel
/// source entry at its shifted `new_lfh_offset` (duplicates point at
/// the winner's offset), followed by fresh v1 + v2 manifest sentinels
/// at `parent_gen + 1`.
///
/// Unlike `encode_delete_tail`, there are no new-entry bodies to
/// splice — just CDR records + manifests.
fn encode_dedup_tail(
    opts: &Options,
    temp: &mut File,
    existing: &[crate::zipreader::ReadEntry],
    per_entry_new_lfh: &[u64],
    total_kept_bytes: u64,
    parent_gen: u64,
) -> Result<u64> {
    use std::io::BufWriter;
    temp.seek(SeekFrom::Start(0))?;
    let writer = BufWriter::with_capacity(1024 * 1024, temp.try_clone()?);
    let mut zw = ZipWriter::new_at(writer, total_kept_bytes);

    for (i, entry) in existing.iter().enumerate() {
        if entry.name == crate::manifest::MANIFEST_ENTRY_NAME
            || entry.name == crate::manifest::MANIFEST_V2_ENTRY_NAME
        {
            continue;
        }
        zw.record_existing(entry, per_entry_new_lfh[i]);
    }

    // #201: fresh v1 + v2 manifest sentinels at `parent_gen + 1`.
    // These land AFTER `total_kept_bytes` in the composed object,
    // which is exactly where `new_at` places the write cursor.
    crate::update::emit_update_manifests(&mut zw, opts, parent_gen + 1)?;

    let mut inner = zw.finish()?;
    inner.flush()?;
    let tail_len = inner.get_mut().stream_position()?;
    drop(inner);
    Ok(tail_len)
}

/// Multipart upload over `keep_ranges` (server-side copied when
/// big enough) + the locally-encoded tail (streamed via
/// `UploadPart`). Produces one composed object atomically via
/// `CompleteMultipartUpload`.
///
/// Part-sizing rules for each keep-range (`size` ≥ `COPY_THRESHOLD`
/// means "eligible for server-side copy"; `MIN_PART_SIZE` is S3's
/// 5-MiB non-last-part floor):
///
///   * `size ≥ COPY_THRESHOLD` AND client buffer empty
///     → direct `UploadPartCopy`. Zero bytes cross the client.
///   * `size ≥ COPY_THRESHOLD` AND buffer has ≥ `MIN_PART_SIZE`
///     → flush the buffer as a valid non-last part, then
///       `UploadPartCopy`.
///   * `size ≥ COPY_THRESHOLD` AND buffer has 0 < len <
///     `MIN_PART_SIZE` AND `size - (MIN_PART_SIZE - buffer.len())
///     ≥ MIN_PART_SIZE`
///     → *steal-pad*: GET the first few bytes of the keep-range
///       into the buffer to pad it up to `MIN_PART_SIZE`, flush,
///       then `UploadPartCopy` the remainder. Keeps the copy
///       optimization alive even when a small keep-range or
///       Phase-B tail precedes a big one.
///   * Otherwise (small range, or steal would leave < MIN_PART_SIZE
///     remainder): GET the whole range client-side, accumulate in
///     `client_buffer`, emit 16-MiB `UploadPart`s when the buffer
///     exceeds `2 × UPLOAD_PART_SIZE`.
///
/// After Phase A, Phase B splices in the temp bytes (new entries +
/// CDR) with the same accumulator discipline. Final flush drains
/// whatever's left as the last part (exempt from `MIN_PART_SIZE`).
#[allow(clippy::too_many_arguments)]
fn multipart_rebuild_with_deletes(
    target: &S3Target,
    object_url: &str,
    source_etag: &str,
    backend: &RemoteBackend,
    orig_file_size: u64,
    keep_ranges: &[(u64, u64)],
    temp: &mut File,
    tail_len: u64,
    quiet: bool,
) -> Result<()> {
    let upload_id = target.create_multipart_upload()?;
    if !quiet {
        eprintln!("tzip: multipart upload {} started", upload_id);
    }

    let result = (|| -> Result<Vec<CompletedPart>> {
        let mut parts: Vec<CompletedPart> = Vec::new();
        let mut part_number: u32 = 1;
        let mut client_buffer: Vec<u8> = Vec::new();

        // Source for client-side GETs of small keep-ranges.
        // Open eagerly — `open_with_len` takes a precomputed length
        // so it doesn't do a HEAD; just initializes the HTTP client.
        // In pure-UploadPartCopy flows the first read_exact never
        // fires, so this costs essentially nothing.
        let mut client_src = backend
            .open_source_with_len(orig_file_size)
            .with_context(|| {
                format!("re-open remote source for keep-range fetch of {}", object_url)
            })?;

        // Helper closure to emit a part from the client buffer,
        // draining bytes we send. Returns part_number++.
        let flush_chunk = |parts: &mut Vec<CompletedPart>,
                           part_number: &mut u32,
                           client_buffer: &mut Vec<u8>,
                           n: usize,
                           label: &str|
         -> Result<()> {
            if !quiet {
                eprintln!(
                    "tzip: upload-part     #{}  {} MiB ({})",
                    *part_number,
                    (n as u64).div_ceil(1024 * 1024),
                    label,
                );
            }
            let slice = &client_buffer[..n];
            let etag = target.upload_part(&upload_id, *part_number, slice)?;
            parts.push(CompletedPart {
                part_number: *part_number,
                etag,
            });
            *part_number += 1;
            client_buffer.drain(..n);
            Ok(())
        };

        // Inline helper: emit `[start, end)` as one or more
        // `UploadPartCopy` parts, chunking at `MAX_COPY_PART_SIZE`
        // if the range is bigger than that. Each chunk ≥ `MIN_PART_SIZE`.
        //
        // Callers must ensure `client_buffer` is empty before
        // invoking — this writes parts whose numbers must land
        // in strict order between whatever flush preceded and
        // whatever follows.
        let emit_upload_part_copy =
            |parts: &mut Vec<CompletedPart>,
             part_number: &mut u32,
             start: u64,
             end: u64|
             -> Result<()> {
                let mut cursor = start;
                while cursor < end {
                    let remaining = end - cursor;
                    let this_part = if remaining > MAX_COPY_PART_SIZE + MIN_PART_SIZE {
                        MAX_COPY_PART_SIZE
                    } else if remaining > MAX_COPY_PART_SIZE {
                        remaining / 2
                    } else {
                        remaining
                    };
                    let end_inclusive = cursor + this_part - 1;
                    if !quiet {
                        eprintln!(
                            "tzip: upload-part-copy #{}  bytes {}-{} ({} MiB)",
                            *part_number,
                            cursor,
                            end_inclusive,
                            this_part / (1024 * 1024)
                        );
                    }
                    let etag = target.upload_part_copy(
                        &upload_id,
                        *part_number,
                        cursor,
                        end_inclusive,
                        source_etag,
                    )?;
                    parts.push(CompletedPart {
                        part_number: *part_number,
                        etag,
                    });
                    *part_number += 1;
                    cursor += this_part;
                }
                Ok(())
            };

        // ── Phase A: keep-ranges in source order ──
        for &(start, end) in keep_ranges {
            let size = end - start;

            // Case 1 — big-enough keep-range, buffer empty:
            //   direct `UploadPartCopy`. Cheapest path; zero
            //   bytes cross the client.
            if size >= COPY_THRESHOLD && client_buffer.is_empty() {
                emit_upload_part_copy(&mut parts, &mut part_number, start, end)?;
                continue;
            }

            // Case 2 — big-enough keep-range, buffer has
            //   ≥ MIN_PART_SIZE: flush the buffer as a valid
            //   non-last part, then `UploadPartCopy` the range.
            if size >= COPY_THRESHOLD && client_buffer.len() >= MIN_PART_SIZE as usize {
                let n = client_buffer.len();
                flush_chunk(
                    &mut parts,
                    &mut part_number,
                    &mut client_buffer,
                    n,
                    "kept bytes (flush before copy)",
                )?;
                emit_upload_part_copy(&mut parts, &mut part_number, start, end)?;
                continue;
            }

            // Case 3 — big-enough keep-range, buffer has
            //   0 < len < MIN_PART_SIZE: steal the first
            //   `(MIN_PART_SIZE - buffer.len())` bytes from the
            //   range's front, flush the padded buffer as a
            //   valid part, then copy the REMAINDER server-side
            //   — but only if the remainder itself is still
            //   ≥ MIN_PART_SIZE. Otherwise fall through to the
            //   simple "GET everything client-side" case.
            if size >= COPY_THRESHOLD
                && !client_buffer.is_empty()
                && client_buffer.len() < MIN_PART_SIZE as usize
            {
                let steal = MIN_PART_SIZE - client_buffer.len() as u64;
                if size - steal >= MIN_PART_SIZE {
                    // GET the first `steal` bytes of the keep-range
                    // into the client buffer and flush the now-
                    // ≥ MIN_PART_SIZE padded part.
                    let before = client_buffer.len();
                    client_buffer.resize(before + steal as usize, 0);
                    client_src
                        .seek(SeekFrom::Start(start))
                        .context("seek s3 source for steal-pad")?;
                    client_src
                        .read_exact(&mut client_buffer[before..])
                        .context("read steal-pad bytes from s3 source")?;
                    let n = client_buffer.len();
                    flush_chunk(
                        &mut parts,
                        &mut part_number,
                        &mut client_buffer,
                        n,
                        "kept bytes (steal-padded)",
                    )?;
                    emit_upload_part_copy(
                        &mut parts,
                        &mut part_number,
                        start + steal,
                        end,
                    )?;
                    continue;
                }
                // Remainder would be < MIN_PART_SIZE — stealing
                // would strand a sub-5-MiB chunk we can't flush
                // except as the final part. Fall through to GET
                // the whole range.
            }

            // Case 4 — client-side fallback. Covers:
            //   * small keep-ranges (< COPY_THRESHOLD)
            //   * Case 3's "remainder too small" fall-through
            //   * post-tail small chunks (doesn't apply here;
            //     Phase B handles them)
            let before = client_buffer.len();
            client_buffer.resize(before + size as usize, 0);
            client_src
                .seek(SeekFrom::Start(start))
                .context("seek s3 source to keep-range start")?;
            client_src
                .read_exact(&mut client_buffer[before..])
                .context("read keep-range bytes from s3 source")?;

            // Flush in 16 MiB chunks, keeping ≥ MIN_PART_SIZE
            // reserve so the eventual last emit is still valid.
            while client_buffer.len() >= (UPLOAD_PART_SIZE + MIN_PART_SIZE) as usize {
                flush_chunk(
                    &mut parts,
                    &mut part_number,
                    &mut client_buffer,
                    UPLOAD_PART_SIZE as usize,
                    "kept bytes",
                )?;
            }
        }

        // ── Phase B: splice in the temp tail (new entries + CDR) ──
        if tail_len > 0 {
            temp.seek(SeekFrom::Start(0))?;
            // Stream temp bytes in 16 MiB blocks into client_buffer;
            // emit parts as we go.
            let mut block = vec![0u8; UPLOAD_PART_SIZE as usize];
            let mut read_so_far: u64 = 0;
            while read_so_far < tail_len {
                let want = std::cmp::min(
                    UPLOAD_PART_SIZE,
                    tail_len - read_so_far,
                ) as usize;
                block.resize(want, 0);
                temp.read_exact(&mut block)
                    .context("read temp tail block")?;
                client_buffer.extend_from_slice(&block);
                read_so_far += want as u64;

                while client_buffer.len() >= (UPLOAD_PART_SIZE + MIN_PART_SIZE) as usize {
                    flush_chunk(
                        &mut parts,
                        &mut part_number,
                        &mut client_buffer,
                        UPLOAD_PART_SIZE as usize,
                        "tail",
                    )?;
                }
            }
        }

        // ── Final flush: whatever's left is the last part ──
        if !client_buffer.is_empty() {
            let n = client_buffer.len();
            flush_chunk(
                &mut parts,
                &mut part_number,
                &mut client_buffer,
                n,
                "final",
            )?;
        }

        if parts.is_empty() {
            bail!("s3 delete upload produced no parts — refusing to Complete");
        }

        Ok(parts)
    })();

    let parts = match result {
        Ok(p) => p,
        Err(e) => {
            report_failed_multipart(target, object_url, &upload_id, quiet);
            return Err(e.context("s3 multipart upload (delete)"));
        }
    };

    let if_match = if target.uses_custom_endpoint() {
        None
    } else {
        Some(source_etag)
    };
    let new_etag = target
        .complete_multipart_upload(&upload_id, &parts, if_match)
        .map_err(|e| e.context("CompleteMultipartUpload"))?;

    if !quiet {
        eprintln!(
            "tzip: s3 delete+add complete — new etag {} for {}",
            new_etag, object_url
        );
    }
    Ok(())
}

#[cfg(test)]
mod verify_tail_part_md5_tests {
    use super::*;
    use std::io::Write;

    fn temp_with(content: &[u8]) -> File {
        let mut f = tempfile::tempfile().expect("tempfile");
        f.write_all(content).unwrap();
        f
    }

    #[test]
    fn matches_when_md5_agrees_with_quoted_etag() {
        // "hello world" -> MD5 = 5eb63bbbe01eeed093cb22bb8f5acdc3
        let mut f = temp_with(b"hello world");
        let etag = "\"5eb63bbbe01eeed093cb22bb8f5acdc3\"";
        verify_tail_part_md5(&mut f, 0, 11, 1, etag).expect("matching MD5 should pass");
    }

    #[test]
    fn matches_when_etag_is_unquoted_and_mixed_case() {
        let mut f = temp_with(b"hello world");
        let etag = "5EB63BBBE01EEED093CB22BB8F5ACDC3";
        verify_tail_part_md5(&mut f, 0, 11, 1, etag)
            .expect("unquoted mixed-case MD5 should pass");
    }

    #[test]
    fn verifies_slice_at_offset_not_whole_file() {
        // temp contains [prefix][payload]. Verify only payload.
        let mut f = temp_with(b"AAAAAAAAAAhello world");
        // MD5 of "hello world"
        let etag = "\"5eb63bbbe01eeed093cb22bb8f5acdc3\"";
        verify_tail_part_md5(&mut f, 10, 11, 7, etag)
            .expect("slice starting at offset should hash just that slice");
    }

    #[test]
    fn rejects_drifted_bytes_with_informative_error() {
        let mut f = temp_with(b"DIFFERENT CONTENT");
        let etag = "\"5eb63bbbe01eeed093cb22bb8f5acdc3\"";
        let err = verify_tail_part_md5(&mut f, 0, 17, 3, etag)
            .expect_err("mismatch should surface as Err");
        let msg = format!("{}", err);
        assert!(
            msg.contains("MD5 mismatch"),
            "error should name MD5 mismatch: {}",
            msg
        );
        assert!(msg.contains("part #3"), "error should surface part number: {}", msg);
    }
}
