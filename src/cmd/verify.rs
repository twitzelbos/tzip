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
            // #234: the v2 manifest check is additive, but
            // --signer still applies even on archives that predate
            // the manifest — fall through to the signer path so
            // an unsigned archive fails the signer check loudly
            // instead of silently returning 0.
            drop(arch);
            let sig_exit = if !opts.signers.is_empty() {
                verify_signatures(&spec, &opts)?
            } else {
                0
            };
            return Ok(sig_exit);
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

    // #234: --signer path. Independent of the v2 manifest check;
    // both must pass for an overall OK. Short-circuit the "no
    // --signer passed" case so plain `tzip verify` is unchanged.
    let sig_exit = if !opts.signers.is_empty() {
        verify_signatures(&spec, &opts)?
    } else {
        0
    };

    let manifest_exit = if hard_finding_count == 0 {
        println!(
            "tzip verify: OK — {} segment(s) accounted for, generation {}.",
            manifest.non_manifest_segment_count(),
            manifest.generation(),
        );
        0
    } else {
        eprintln!(
            "tzip verify: {} disagreement(s) between manifest and CDR.",
            hard_finding_count
        );
        1
    };
    Ok(manifest_exit.max(sig_exit))
}

/// Returns the overall exit code for the signature check: 0 on
/// success, 1 if no signature in the archive verified under any of
/// the supplied signers.
fn verify_signatures(spec: &str, opts: &VerifyOptions) -> Result<i32> {
    use crate::pqc::keys::read_mldsa_pub_file;
    use crate::pqc::sig::{
        compute_root_hash, verifier_fingerprint, verify_root_hash, EntryDigestInput,
    };
    use crate::sign::{SigSentinel, SIG_SENTINEL_NAME};
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    let mut arch = open_archive(spec)
        .with_context(|| format!("re-open archive {} for sig verify", spec))?;
    if let Some(pw) = opts.password.as_deref() {
        arch.attach_password(pw.to_string());
    }

    let sentinel_idx = match arch.lookup_entry_idx(SIG_SENTINEL_NAME) {
        Some(i) => i,
        None => {
            eprintln!(
                "tzip verify: --signer given but archive carries no {} sentinel.",
                SIG_SENTINEL_NAME,
            );
            return Ok(1);
        }
    };
    let mut body: Vec<u8> = Vec::new();
    arch.stream_entry_to(sentinel_idx, opts.password.as_deref(), &mut body)
        .with_context(|| format!("read {}", SIG_SENTINEL_NAME))?;
    let sentinel: SigSentinel = serde_json::from_slice(&body)
        .with_context(|| format!("decode {} JSON", SIG_SENTINEL_NAME))?;

    if sentinel.algorithm != "ml-dsa-65" {
        eprintln!(
            "tzip verify: unsupported signature algorithm `{}` in {} (expected `ml-dsa-65`)",
            sentinel.algorithm, SIG_SENTINEL_NAME,
        );
        return Ok(1);
    }

    // Compute current root hash and cross-check against the
    // sentinel's claim.
    let snapshot: Vec<_> = arch
        .iter_entries()
        .filter(|e| e.name != SIG_SENTINEL_NAME)
        .cloned()
        .collect();
    let inputs: Vec<EntryDigestInput<'_>> = snapshot
        .iter()
        .map(|e| EntryDigestInput {
            name: &e.name,
            crc32: e.crc32,
            uncomp_size: e.uncomp_size,
            comp_size: e.comp_size,
        })
        .collect();
    let root = compute_root_hash(&inputs);
    if hex::encode(root) != sentinel.root_hash {
        eprintln!(
            "tzip verify: root_hash mismatch — archive hashes to {} but \
             {} claims {}",
            hex::encode(root),
            SIG_SENTINEL_NAME,
            sentinel.root_hash,
        );
        return Ok(1);
    }

    // Load each --signer file and build a (fingerprint, verifier)
    // table so each sentinel signature only has to look up its
    // matching verifier by fingerprint — avoids N·M verifies.
    let mut want: std::collections::HashMap<String, crate::pqc::sig::ArchiveVerifyingKey> =
        std::collections::HashMap::new();
    for p in &opts.signers {
        let vk = read_mldsa_pub_file(p)
            .with_context(|| format!("read --signer {}", p.display()))?;
        want.insert(hex::encode(verifier_fingerprint(&vk)), vk);
    }

    let mut matched = 0usize;
    for rec in &sentinel.signatures {
        let Some(vk) = want.get(&rec.signer_fingerprint) else {
            continue;
        };
        let sig_bytes = B64
            .decode(rec.signature.as_bytes())
            .with_context(|| format!("decode signature base64 for {}", rec.signer_fingerprint))?;
        match verify_root_hash(vk, &root, &sig_bytes) {
            Ok(()) => {
                matched += 1;
                println!(
                    "tzip verify: signature OK — signer {} ({})",
                    rec.signer_fingerprint, sentinel.algorithm,
                );
            }
            Err(e) => {
                eprintln!(
                    "tzip verify: signature FAIL — signer {} ({}): {}",
                    rec.signer_fingerprint, sentinel.algorithm, e,
                );
                return Ok(1);
            }
        }
    }
    if matched == 0 {
        eprintln!(
            "tzip verify: {} carries {} signature(s) but none matched any \
             --signer fingerprint supplied.",
            SIG_SENTINEL_NAME,
            sentinel.signatures.len(),
        );
        return Ok(1);
    }
    Ok(0)
}
