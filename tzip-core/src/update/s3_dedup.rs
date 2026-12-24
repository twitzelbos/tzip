//! `tzip u s3://... --content-addressed` (and the http(s):// MPU
//! variant): in-place content-addressed dedup rebuild for remote
//! archives. Issue #283.
//!
//! Split out of `update/s3.rs` because that file hit the 2000-line
//! long-file deslop budget. The s3 module still owns the dispatch
//! (`run_update_remote_mpu` detects the dedup conditions and calls
//! into this module), plus the pre-hash pass that stream-hashes
//! kept entries missing `sha256_digest`, plus the shared
//! `multipart_rebuild_with_deletes` mover and the `KeptSpan` type —
//! this file is just the decide-kept-vs-duplicate loop and the
//! fresh-CDR encoder.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

use crate::options::Options;
use crate::sources::s3_write::S3Target;
use crate::update_s3::{multipart_rebuild_with_deletes, KeptSpan, RemoteBackend};
use crate::zipwriter::ZipWriter;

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
pub(crate) fn run_update_s3_dedup(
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
