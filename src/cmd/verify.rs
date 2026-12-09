//! `tzip verify ARCHIVE` — check the archive's v2 manifest
//! against the real CDR state (#188).
//!
//! The manifest-v2 sentinel claims a set of `(name, cdr_index,
//! lfh_offset, comp_size, uncomp_size)` tuples. This command walks
//! the real CDR and reports:
//!
//! - **missing**: the manifest claims a sentinel entry the archive
//!   doesn't contain. The manifest is stale — probably written
//!   before an in-place update that didn't rewrite it.
//! - **extra**: the archive has a `.tzip/*` sentinel the manifest
//!   doesn't mention. The manifest is older than the sentinel.
//! - **moved**: both the manifest and the archive carry an entry
//!   with the claimed name, but the LFH offset or compressed size
//!   differs. The segment was rewritten; the manifest wasn't
//!   updated.
//!
//! Exit status: 0 = manifest and CDR agree, 1 = disagreement
//! reported, 2 = error (unreadable archive / missing v2 sentinel
//! on an archive that should carry one).
//!
//! Non-goals for this first slice: no content-hash verification
//! (segments' bodies aren't SHA-256'd — see #188 follow-ups), no
//! auto-repair, no `--strict` mode distinguishing warnings from
//! errors.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};

use crate::cli::VerifyOptions;
use crate::manifest::{Manifest, SegmentKind, MANIFEST_V2_ENTRY_NAME};
use crate::reader::open_archive;

/// Top-level entry. Returns an exit code: 0 OK, 1 disagreement.
pub fn run(opts: VerifyOptions) -> Result<i32> {
    let spec = opts.archive.to_string_lossy().into_owned();
    let mut arch = open_archive(&spec)
        .with_context(|| format!("open archive {}", spec))?;
    if let Some(pw) = opts.password.as_deref() {
        arch.attach_password(pw.to_string());
    }

    // Find the v2 manifest entry. Absent → nothing to verify; print
    // a short message and exit 0 (not an error on archives that
    // predate v2).
    let v2_idx = match arch.lookup_entry_idx(MANIFEST_V2_ENTRY_NAME) {
        Some(i) => i,
        None => {
            println!(
                "tzip verify: archive carries no {} — nothing to check.",
                MANIFEST_V2_ENTRY_NAME,
            );
            return Ok(0);
        }
    };

    // Stream the manifest's body out and decode.
    let mut buf: Vec<u8> = Vec::new();
    arch.stream_entry_to(v2_idx, opts.password.as_deref(), &mut buf)
        .context("read v2 manifest body")?;
    let manifest = Manifest::decode_v2(&buf)
        .context("decode v2 manifest payload")?;

    // Build (name → actual CDR record) for every tzip-owned sentinel
    // in the archive.
    let mut actual: BTreeMap<String, ActualSegment> = BTreeMap::new();
    for (idx, e) in arch.iter_entries().enumerate() {
        if Manifest::classify_sentinel_name(&e.name).is_some() {
            // Skip the manifest sentinels themselves — they're
            // self-referential and not recorded in the v2 segment
            // table by design.
            if e.name == MANIFEST_V2_ENTRY_NAME
                || e.name == crate::manifest::MANIFEST_ENTRY_NAME
            {
                continue;
            }
            actual.insert(
                e.name.clone(),
                ActualSegment {
                    cdr_index: idx as u32,
                    lfh_offset: e.lfh_offset,
                    comp_size: e.comp_size,
                    uncomp_size: e.uncomp_size,
                },
            );
        }
    }

    let claimed: BTreeMap<String, ClaimedSegment> = manifest
        .segments()
        .iter()
        .filter(|s| !matches!(s.kind, SegmentKind::Manifest))
        .map(|s| {
            (
                s.name.clone(),
                ClaimedSegment {
                    cdr_index: s.cdr_index,
                    lfh_offset: s.lfh_offset,
                    comp_size: s.comp_size,
                    uncomp_size: s.uncomp_size,
                },
            )
        })
        .collect();

    let mut findings = 0u32;

    // Missing: in manifest, not in archive.
    let claimed_names: BTreeSet<&str> = claimed.keys().map(|s| s.as_str()).collect();
    let actual_names: BTreeSet<&str> = actual.keys().map(|s| s.as_str()).collect();
    for name in claimed_names.difference(&actual_names) {
        println!(
            "tzip verify: MISSING sentinel claimed by manifest: {}",
            name
        );
        findings += 1;
    }
    // Extra: in archive, not in manifest.
    for name in actual_names.difference(&claimed_names) {
        println!(
            "tzip verify: EXTRA sentinel not listed in manifest: {}",
            name
        );
        findings += 1;
    }
    // Moved: both carry it, but offsets / sizes differ.
    for name in claimed_names.intersection(&actual_names) {
        let c = &claimed[*name];
        let a = &actual[*name];
        if c.lfh_offset != a.lfh_offset
            || c.comp_size != a.comp_size
            || c.uncomp_size != a.uncomp_size
            || c.cdr_index != a.cdr_index
        {
            println!(
                "tzip verify: MOVED sentinel {} — \
                 manifest says cdr_index={} lfh_offset={} comp_size={} uncomp_size={}, \
                 archive says cdr_index={} lfh_offset={} comp_size={} uncomp_size={}",
                name,
                c.cdr_index,
                c.lfh_offset,
                c.comp_size,
                c.uncomp_size,
                a.cdr_index,
                a.lfh_offset,
                a.comp_size,
                a.uncomp_size,
            );
            findings += 1;
        }
    }

    if findings == 0 {
        println!(
            "tzip verify: OK — {} segment(s) accounted for, generation {}.",
            claimed.len(),
            manifest.generation(),
        );
        Ok(0)
    } else {
        eprintln!(
            "tzip verify: {} disagreement(s) between manifest and CDR.",
            findings
        );
        Ok(1)
    }
}

struct ClaimedSegment {
    cdr_index: u32,
    lfh_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
}

struct ActualSegment {
    cdr_index: u32,
    lfh_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
}
