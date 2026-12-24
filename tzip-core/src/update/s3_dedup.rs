//! `tzip u s3://... --content-addressed` (and the http(s):// MPU
//! variant): in-place content-addressed dedup rebuild for remote
//! archives. Issue #283.
//!
//! Split out of `update/s3.rs` because that file hit the 2000-line
//! long-file deslop budget. To stay free of the import cycle this
//! module decides what to keep and encodes the new tail; the caller
//! (s3.rs) passes a closure that runs the hybrid
//! `UploadPartCopy` + `UploadPart` rebuild once we've computed
//! `keep_ranges` and the tail bytes.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

use crate::options::Options;
use crate::zipwriter::ZipWriter;

/// Local span type — mirrors `s3::KeptSpan` but holds only the
/// byte-offset triple we need for coalescing into `keep_ranges`.
/// Keeping it local means `s3_dedup` has no import edge into
/// `update_s3` (which would close a cycle — `update_s3` dispatches
/// into here).
struct DedupSpan {
    source_start: u64,
    source_end: u64,
}

/// #283: `tzip u s3://... --content-addressed` with no new entries
/// and no `--delete`. Collapses bodies that share
/// (sha256, method_on_wire, encrypted). The caller supplies the
/// actual multipart rebuild via `rebuild` — this module stays pure
/// planning + CDR encoding.
///
/// Layout of the composed object:
///   `[kept_bodies in CDR order, no gaps][manifest LFH+bodies][new CDR]`
///
/// First occurrence of each (sha, method, encrypted) wins the body
/// slot; later occurrences get a CDR record pointing at the winner's
/// shifted `lfh_offset`. Manifest sentinels drop out; fresh ones at
/// `parent_gen + 1` are appended to the tail.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_update_s3_dedup<F>(
    opts: &Options,
    object_url: &str,
    source_etag: &str,
    orig_file_size: u64,
    cd_offset: u64,
    existing: &[crate::zipreader::ReadEntry],
    parent_gen: u64,
    rebuild: F,
) -> Result<()>
where
    F: FnOnce(&[(u64, u64)], &mut File, u64) -> Result<()>,
{
    use std::collections::HashMap;

    // ── 0. Refuse to run on an already-deduped archive ─────────
    //
    // The kept-span algorithm below computes `source_end` as the
    // next CDR entry's `lfh_offset` — which is only correct when
    // the CDR is strictly increasing in `lfh_offset` (bodies
    // contiguous in CDR order, each entry owning one). A prior
    // content-addressed rebuild leaves multiple CDR records
    // pointing at one shared body offset; re-running against that
    // shape produced underflowed `source_end - lfh_offset`
    // subtractions and corrupted the archive on a real run
    // against 10 GB / 3500 PDFs (data-loss incident). We now
    // detect either shape — equal-or-backward adjacent offsets
    // among non-sentinel entries — and no-op.
    let mut prev_off: Option<u64> = None;
    for (i, entry) in existing.iter().enumerate() {
        if entry.name == crate::manifest::MANIFEST_ENTRY_NAME
            || entry.name == crate::manifest::MANIFEST_V2_ENTRY_NAME
        {
            continue;
        }
        if let Some(prev) = prev_off {
            if entry.lfh_offset <= prev {
                if !opts.quiet {
                    eprintln!(
                        "tzip u s3 --content-addressed: archive CDR is not strictly \
                         increasing in LFH offsets (entry {:?} at index {} has offset {} \
                         ≤ previous {}). This is the signature of a prior \
                         content-addressed rebuild — further collapse would be a no-op \
                         AND the keep-range algorithm cannot represent the layout safely. \
                         Object {} left unchanged.",
                        entry.name, i, entry.lfh_offset, prev, object_url,
                    );
                }
                return Ok(());
            }
        }
        prev_off = Some(entry.lfh_offset);
    }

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
    let mut kept_spans: Vec<DedupSpan> = Vec::with_capacity(existing.len());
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
        kept_spans.push(DedupSpan {
            source_start: entry.lfh_offset,
            source_end,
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
        let prefix = if opts.dedup_dry_run { "would " } else { "" };
        eprintln!(
            "tzip: s3 dedup — object {} ({} bytes, etag {}): {}keep {}, \
             {}collapse {} duplicate bodies ({} bytes), {}drop {} stale manifest(s); \
             keep-ranges={}",
            object_url,
            orig_file_size,
            source_etag,
            prefix,
            kept_spans.len(),
            prefix,
            dup_count,
            dup_bytes,
            prefix,
            dropped_sentinels,
            keep_ranges.len(),
        );
    }

    // ── 3.5. Dry-run short-circuit: plan + report only ────────
    //
    // `--dedup-dry-run` lets an operator see the planned savings
    // without committing to an MPU — meant for cost planning and
    // for confirming idempotence on archives suspected of being
    // already deduped.
    if opts.dedup_dry_run {
        if !opts.quiet {
            eprintln!(
                "tzip: s3 dedup --dedup-dry-run — no rebuild performed. \
                 Re-run without the flag to apply.",
            );
        }
        return Ok(());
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

    // ── 5. Hand off to the caller-provided rebuild (s3.rs's
    //       `multipart_rebuild_with_deletes`) — this keeps the
    //       `UploadPartCopy` + `UploadPart` machinery in one place
    //       and avoids importing `S3Target` / `RemoteBackend` here.
    rebuild(&keep_ranges, temp.as_file_mut(), tail_len)
}

/// Encode the dedup tail: a fresh CDR that lists every non-sentinel
/// source entry at its shifted `new_lfh_offset` (duplicates point at
/// the winner's offset), followed by fresh v1 + v2 manifest sentinels
/// at `parent_gen + 1`.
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
