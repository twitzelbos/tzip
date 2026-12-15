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
use sha2::{Digest, Sha256};

use crate::cli::VerifyOptions;
use crate::manifest::{
    Manifest, ManifestActualSegment, ManifestFinding, Validity,
    MANIFEST_ENTRY_NAME, MANIFEST_V2_ENTRY_NAME,
};
use crate::reader::open_archive;

struct Sha256HashSink {
    inner: Sha256,
}
impl Sha256HashSink {
    fn new() -> Self {
        Self { inner: Sha256::new() }
    }
    fn finalize(self) -> [u8; 32] {
        self.inner.finalize().into()
    }
}
impl std::io::Write for Sha256HashSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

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
    //
    // First pass: walk the CDR to enumerate the sentinels + their
    // byte-level metadata. We can't stream-hash in the same loop
    // because `arch.iter_entries()` borrows `arch` immutably and
    // `stream_entry_to` needs a mutable borrow.
    struct SentinelCdr {
        name: String,
        cdr_index: u32,
        lfh_offset: u64,
        comp_size: u64,
        uncomp_size: u64,
    }
    let mut sentinels: Vec<SentinelCdr> = Vec::new();
    for (idx, e) in arch.iter_entries().enumerate() {
        if e.name == MANIFEST_V2_ENTRY_NAME || e.name == MANIFEST_ENTRY_NAME {
            continue;
        }
        if Manifest::classify_sentinel_name(&e.name).is_none() {
            continue;
        }
        sentinels.push(SentinelCdr {
            name: e.name.clone(),
            cdr_index: idx as u32,
            lfh_offset: e.lfh_offset,
            comp_size: e.comp_size,
            uncomp_size: e.uncomp_size,
        });
    }

    // Second pass: stream-hash each sentinel body unless `--fast`
    // was passed. On a huge archive this is the dominant cost of
    // `tzip verify`, which is exactly why `--fast` exists (#197).
    let mut actuals: Vec<ManifestActualSegment> = Vec::with_capacity(sentinels.len());
    for s in sentinels {
        let body_sha256 = if opts.fast {
            None
        } else {
            let idx = arch
                .lookup_entry_idx(&s.name)
                .expect("sentinel we just enumerated must exist");
            let mut sink = Sha256HashSink::new();
            arch.stream_entry_to(idx, opts.password.as_deref(), &mut sink)
                .with_context(|| {
                    format!("hash-stream sentinel body {}", s.name)
                })?;
            Some(crate::manifest::hex_encode(&sink.finalize()))
        };
        actuals.push(ManifestActualSegment {
            name: s.name,
            cdr_index: s.cdr_index,
            lfh_offset: s.lfh_offset,
            comp_size: s.comp_size,
            uncomp_size: s.uncomp_size,
            body_sha256,
        });
    }

    let mut findings = manifest.verify_against(&actuals);

    // #198: fold in effective-validity findings for segments that
    // stayed `Fresh` in the manifest but no longer cover the
    // archive (append-mode left them behind, no re-emit).
    let user_entry_cdrs: Vec<u32> = arch
        .iter_entries()
        .enumerate()
        .filter_map(|(idx, e)| {
            if Manifest::classify_sentinel_name(&e.name).is_none() {
                Some(idx as u32)
            } else {
                None
            }
        })
        .collect();
    for (name, effective) in manifest.compute_effective_validity(&user_entry_cdrs) {
        if let Validity::Stale { reason } = &effective {
            findings.push(ManifestFinding::Stale {
                name,
                effective: effective.clone(),
                reason: reason.clone(),
            });
        } else if let Validity::Partial { .. } = &effective {
            findings.push(ManifestFinding::Stale {
                name,
                effective: effective.clone(),
                reason: "partial coverage".to_string(),
            });
        }
    }

    // Count disagreement-class findings (Missing / Extra / Moved /
    // HashMismatch). Stale is informational — it reflects a known
    // runtime state, not an archive bug — so it doesn't flip the
    // exit code. Users who want stale to fail CI can grep stderr.
    let hard_finding_count = findings
        .iter()
        .filter(|f| !matches!(f, ManifestFinding::Stale { .. }))
        .count();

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
            ManifestFinding::HashMismatch { name, claimed, actual } => {
                println!(
                    "tzip verify: HASH_MISMATCH sentinel {} — \
                     manifest sha256={} archive sha256={}",
                    name, claimed, actual,
                );
            }
            ManifestFinding::Stale { name, reason, .. } => {
                // #198: informational. Stdout so it lands alongside
                // the rest of the verify report; doesn't flip exit.
                println!(
                    "tzip verify: STALE sentinel {} — {} (informational; \
                     re-run `tzip u --atomic` to refresh)",
                    name, reason,
                );
            }
        }
    }

    if hard_finding_count == 0 {
        println!(
            "tzip verify: OK — {} segment(s) accounted for, generation {}.",
            manifest.non_manifest_segment_count(),
            manifest.generation(),
        );
        Ok(0)
    } else {
        eprintln!(
            "tzip verify: {} disagreement(s) between manifest and CDR.",
            hard_finding_count
        );
        Ok(1)
    }
}
