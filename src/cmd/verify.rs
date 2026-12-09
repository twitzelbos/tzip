//! `tzip verify ARCHIVE` — check the archive's v2 manifest
//! against the real CDR state (#188).
//!
//! All the actual comparison logic lives in `Manifest::verify_against`
//! so this module just:
//!
//! 1. Opens the archive.
//! 2. Finds the v2 manifest sentinel; absent → no-op OK exit.
//! 3. Walks the CDR, builds one `ManifestActualSegment` per sentinel
//!    entry (excluding the manifest sentinels themselves).
//! 4. Hands both to `Manifest::verify_against` and renders the
//!    returned `ManifestFinding`s as human-readable lines.
//!
//! Exit status: 0 = manifest and CDR agree, 1 = disagreement
//! reported, 2 = error (unreadable archive / corrupt v2 sentinel).

use anyhow::{Context, Result};

use crate::cli::VerifyOptions;
use crate::manifest::{
    Manifest, ManifestActualSegment, ManifestFinding, MANIFEST_ENTRY_NAME,
    MANIFEST_V2_ENTRY_NAME,
};
use crate::reader::open_archive;

/// Top-level entry. Returns an exit code: 0 OK, 1 disagreement.
pub fn run(opts: VerifyOptions) -> Result<i32> {
    let spec = opts.archive.to_string_lossy().into_owned();
    let mut arch = open_archive(&spec)
        .with_context(|| format!("open archive {}", spec))?;
    if let Some(pw) = opts.password.as_deref() {
        arch.attach_password(pw.to_string());
    }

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

    let mut buf: Vec<u8> = Vec::new();
    arch.stream_entry_to(v2_idx, opts.password.as_deref(), &mut buf)
        .context("read v2 manifest body")?;
    let manifest =
        Manifest::decode_v2(&buf).context("decode v2 manifest payload")?;

    // Collect the archive's actual sentinel entries. Skip the two
    // manifest sentinels themselves — they're deliberately excluded
    // from the manifest's claim table.
    let mut actuals: Vec<ManifestActualSegment> = Vec::new();
    for (idx, e) in arch.iter_entries().enumerate() {
        if e.name == MANIFEST_V2_ENTRY_NAME || e.name == MANIFEST_ENTRY_NAME {
            continue;
        }
        if Manifest::classify_sentinel_name(&e.name).is_none() {
            continue;
        }
        actuals.push(ManifestActualSegment {
            name: e.name.clone(),
            cdr_index: idx as u32,
            lfh_offset: e.lfh_offset,
            comp_size: e.comp_size,
            uncomp_size: e.uncomp_size,
        });
    }

    let findings = manifest.verify_against(&actuals);

    for f in &findings {
        match f {
            ManifestFinding::Missing { name } => {
                println!(
                    "tzip verify: MISSING sentinel claimed by manifest: {}",
                    name
                );
            }
            ManifestFinding::Extra { name } => {
                println!(
                    "tzip verify: EXTRA sentinel not listed in manifest: {}",
                    name
                );
            }
            ManifestFinding::Moved {
                name,
                claimed_cdr_index,
                actual_cdr_index,
                claimed_lfh_offset,
                actual_lfh_offset,
                claimed_comp_size,
                actual_comp_size,
                claimed_uncomp_size,
                actual_uncomp_size,
            } => {
                println!(
                    "tzip verify: MOVED sentinel {} — \
                     manifest says cdr_index={} lfh_offset={} comp_size={} uncomp_size={}, \
                     archive says cdr_index={} lfh_offset={} comp_size={} uncomp_size={}",
                    name,
                    claimed_cdr_index,
                    claimed_lfh_offset,
                    claimed_comp_size,
                    claimed_uncomp_size,
                    actual_cdr_index,
                    actual_lfh_offset,
                    actual_comp_size,
                    actual_uncomp_size,
                );
            }
        }
    }

    if findings.is_empty() {
        println!(
            "tzip verify: OK — {} segment(s) accounted for, generation {}.",
            manifest.non_manifest_segment_count(),
            manifest.generation(),
        );
        Ok(0)
    } else {
        eprintln!(
            "tzip verify: {} disagreement(s) between manifest and CDR.",
            findings.len()
        );
        Ok(1)
    }
}
