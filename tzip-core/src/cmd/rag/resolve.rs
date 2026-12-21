//! `tzip resolve` — turn a `tzip://…` citation back into the exact
//! bytes it names. Opens the referenced archive, verifies signature
//! integrity (unless `--no-verify`), streams the resolved byte range
//! for the fragment's `entry=` to stdout or `--output`.
//!
//! Lives behind the `rag` feature.
//!
//! Byte-range semantics (from `docs/design/tzip-rag-foundation.md` §3):
//!   * `bytes=<start>-<end>` is inclusive on decompressed plaintext.
//!   * If absent, the whole decompressed entry is emitted.
//!   * `page=` / `line=` are citation hints only; they don't drive
//!     slicing (the chunker already baked them into `bytes=` when
//!     writing the chunks JSONL).

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use clap::Args;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use tzip_rag::{ArchiveRef, TzipUri};

use crate::reader;

#[derive(Args, Debug)]
pub struct ResolveArgs {
    /// The `tzip://…` URI to resolve. Quote on the shell — the `#`
    /// introduces a shell comment otherwise.
    pub uri: String,

    /// Override the archive location. REQUIRED when the URI's
    /// archive-ref is a bare `ca:<sha>` (no filesystem anchor);
    /// optional for `path:` / `url:` (defaults to the URI's own ref).
    /// When both are present, this flag wins and the URI's SHA (if
    /// `ca:` form) becomes an integrity assertion — `tzip resolve`
    /// bails if the archive's actual SHA-256 disagrees.
    #[arg(long = "archive")]
    pub archive: Option<String>,

    /// Where to write the resolved bytes. Default: stdout.
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,

    /// Skip ALL integrity checks: don't verify the archive SHA
    /// against a `ca:` URI, don't require a `.tzip/sig.v1`
    /// sentinel, don't check `--signer` fingerprints. Only use on
    /// trusted inputs.
    #[arg(long = "no-verify")]
    pub no_verify: bool,

    /// Verifying ML-DSA-65 public key. Repeatable. When supplied,
    /// `.tzip/sig.v1` must carry a signature matching at least one
    /// of these fingerprints (same semantics as `tzip verify
    /// --signer`).
    #[arg(long = "signer")]
    pub signers: Vec<PathBuf>,

    /// PQC identity for encrypted archive entries (method 65532).
    /// Repeatable.
    #[arg(long = "identity")]
    pub identity: Vec<PathBuf>,

    /// Quiet: suppress the stderr summary line on success.
    #[arg(short = 'q', long)]
    pub quiet: bool,
}

pub fn run(args: ResolveArgs) -> Result<()> {
    let uri = TzipUri::parse(&args.uri)
        .with_context(|| format!("parse tzip URI {:?}", args.uri))?;
    let archive_ref = uri.archive.clone();

    let archive_spec = pick_archive_spec(&archive_ref, args.archive.as_deref())
        .with_context(|| "determine archive location from URI + --archive")?;

    // Integrity check #1: when the URI is `ca:<sha>` AND we're opening
    // a local file, verify the file's SHA-256 matches (skip for
    // remote archives: streaming an N-GB blob just to hash it is a
    // surprise; the signature check below covers tamper-detection).
    if !args.no_verify {
        verify_ca_sha_if_local(&archive_ref, &archive_spec)?;
    }

    // Integrity check #2: `.tzip/sig.v1` root_hash matches CDR,
    // and (if --signer supplied) at least one signature verifies.
    if !args.no_verify {
        verify_signature(&archive_spec, &args.signers).with_context(|| {
            format!(
                "verify signature on {archive_spec} (pass --no-verify to skip)"
            )
        })?;
    }

    // Open the archive proper for entry read.
    let opened = reader::open_archive(&archive_spec)
        .with_context(|| format!("open archive {archive_spec}"))?;
    let mut arch = opened.into_archive();

    let idx = arch
        .lookup_entry_idx(&uri.entry)
        .ok_or_else(|| anyhow::anyhow!("entry {:?} not found in {}", uri.entry, archive_spec))?;

    let identities: Vec<crate::pqc::HybridIdentity> = args
        .identity
        .iter()
        .map(|p| crate::pqc::read_hybrid_priv_file(p))
        .collect::<Result<_>>()
        .context("load --identity key(s) for tzip resolve")?;
    let identities_opt: Option<&[crate::pqc::HybridIdentity]> =
        if identities.is_empty() { None } else { Some(&identities) };

    // Decompress fully — the chunker worked on decompressed bytes,
    // so the byte range in the URI is decompressed-plaintext indices.
    // Streaming a sub-range from compressed input would require an
    // entry-format-aware partial decompressor; deferred past inc. 1.
    let mut plaintext: Vec<u8> = Vec::new();
    arch.stream_entry_to_with_identities(idx, None, identities_opt, &mut plaintext)
        .with_context(|| format!("decompress entry {:?}", uri.entry))?;

    let slice = slice_bytes(&plaintext, uri.bytes, &uri.entry)?;

    let mut out: Box<dyn Write> = match &args.output {
        Some(p) => Box::new(BufWriter::new(
            File::create(p).with_context(|| format!("create --output {}", p.display()))?,
        )),
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };
    out.write_all(slice)?;
    out.flush()?;

    if !args.quiet {
        eprintln!(
            "tzip resolve: {} byte(s) from {} ({})",
            slice.len(),
            uri.entry,
            archive_ref.short(),
        );
    }
    Ok(())
}

/// Decide which archive path/URL to actually open.
///
/// Precedence:
///   1. `--archive` flag if supplied (cross-check against `ca:` URI).
///   2. URI's `path:` ref.
///   3. URI's `url:` ref.
///   4. `ca:` URI with no `--archive`: error — we have no CAS lookup.
fn pick_archive_spec(archive_ref: &ArchiveRef, flag: Option<&str>) -> Result<String> {
    if let Some(a) = flag {
        return Ok(a.to_string());
    }
    match archive_ref {
        ArchiveRef::Path { path } => Ok(path.clone()),
        ArchiveRef::Url { url } => Ok(url.clone()),
        ArchiveRef::Ca { sha256_hex } => bail!(
            "tzip resolve: URI is `ca:{sha256_hex}` with no on-disk anchor. \
             Pass --archive <path|url> to supply the archive to open."
        ),
    }
}

/// If the URI says `ca:<sha>` AND the chosen archive_spec is a local
/// file, read it and verify SHA-256 agreement. Hard-fail on mismatch.
fn verify_ca_sha_if_local(archive_ref: &ArchiveRef, archive_spec: &str) -> Result<()> {
    let ArchiveRef::Ca { sha256_hex: want } = archive_ref else {
        return Ok(());
    };
    if archive_spec.starts_with("s3://")
        || archive_spec.starts_with("http://")
        || archive_spec.starts_with("https://")
    {
        return Ok(());
    }
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = File::open(archive_spec)
        .with_context(|| format!("open {archive_spec} for SHA-256 check"))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let got = hex::encode(h.finalize());
    if got != *want {
        bail!(
            "tzip resolve: archive SHA-256 mismatch — URI cites ca:{want} but \
             {archive_spec} hashes to {got}"
        );
    }
    Ok(())
}

/// Thin wrapper for other rag subcommands (`tzip query`) to reuse the
/// same signature-verify contract without pulling in all of resolve.
pub fn verify_signature_public(archive_spec: &str, signers: &[PathBuf]) -> Result<()> {
    verify_signature(archive_spec, signers)
}

/// Integrity + (optional) authenticity check against `.tzip/sig.v1`.
///
///  * Sentinel missing: tolerated (nothing to verify). Users who need
///    hard-fail on unsigned archives should combine `tzip verify` into
///    their pipeline.
///  * Sentinel present: `root_hash` MUST match the computed CDR root.
///    (This is the tamper-evidence check — it costs ~nothing and
///    catches archives that were modified after signing.)
///  * `signers` non-empty: at least one `.tzip/sig.v1` signature MUST
///    verify under one of the supplied verifying keys.
fn verify_signature(archive_spec: &str, signers: &[PathBuf]) -> Result<()> {
    use crate::pqc::{
        compute_root_hash, read_mldsa_pub_file, verifier_fingerprint, verify_root_hash,
        EntryDigestInput,
    };
    use crate::sign::{SigSentinel, SIG_SENTINEL_NAME};
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    let opened = reader::open_archive(archive_spec)
        .with_context(|| format!("re-open {archive_spec} for sig verify"))?;
    let mut arch = opened.into_archive();

    let Some(sentinel_idx) = arch.lookup_entry_idx(SIG_SENTINEL_NAME) else {
        // No sentinel. If the caller explicitly named signers, that
        // demand can't be met; otherwise it's fine.
        if !signers.is_empty() {
            bail!(
                "--signer supplied but archive has no {SIG_SENTINEL_NAME} sentinel"
            );
        }
        return Ok(());
    };

    let mut body = Vec::new();
    arch.stream_entry_to(sentinel_idx, None, &mut body)
        .with_context(|| format!("read {SIG_SENTINEL_NAME}"))?;
    let sentinel: SigSentinel = serde_json::from_slice(&body)
        .with_context(|| format!("decode {SIG_SENTINEL_NAME} JSON"))?;

    if sentinel.algorithm != "ml-dsa-65" {
        bail!(
            "unsupported signature algorithm {:?} in {SIG_SENTINEL_NAME} (expected ml-dsa-65)",
            sentinel.algorithm,
        );
    }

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
        bail!(
            "{SIG_SENTINEL_NAME} root_hash mismatch — archive now hashes to {} but \
             sentinel claims {}",
            hex::encode(root),
            sentinel.root_hash,
        );
    }

    if signers.is_empty() {
        return Ok(()); // integrity confirmed; nothing more demanded
    }

    let mut want: std::collections::HashMap<String, crate::pqc::ArchiveVerifyingKey> =
        std::collections::HashMap::new();
    for p in signers {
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
        verify_root_hash(vk, &root, &sig_bytes).with_context(|| {
            format!("signer {} failed verification", rec.signer_fingerprint)
        })?;
        matched += 1;
    }
    if matched == 0 {
        bail!(
            "{SIG_SENTINEL_NAME} carries {} signature(s) but none matched any --signer fingerprint",
            sentinel.signatures.len(),
        );
    }
    Ok(())
}

/// Resolve an optional `bytes=` slice against the entry's decompressed
/// contents. Inclusive byte indexing per the URI grammar.
fn slice_bytes<'a>(
    plaintext: &'a [u8],
    bytes: Option<(u64, u64)>,
    entry: &str,
) -> Result<&'a [u8]> {
    let Some((start, end)) = bytes else {
        return Ok(plaintext);
    };
    let len = plaintext.len() as u64;
    if start >= len {
        bail!(
            "tzip resolve: bytes={start}-{end} starts past end of entry {entry:?} (len {len})"
        );
    }
    // `end` is inclusive. Clamp when the chunker's last chunk recorded
    // an end past the decoded length — can happen when the chunker
    // over-counted due to trailing CRLF normalisation.
    let end_clamped = end.min(len.saturating_sub(1));
    Ok(&plaintext[start as usize..=end_clamped as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_full_entry_when_bytes_absent() {
        let data = b"hello world";
        assert_eq!(slice_bytes(data, None, "x.txt").unwrap(), b"hello world");
    }

    #[test]
    fn slice_inclusive_range() {
        let data = b"hello world";
        assert_eq!(
            slice_bytes(data, Some((6, 10)), "x.txt").unwrap(),
            b"world"
        );
    }

    #[test]
    fn slice_clamps_overshooting_end() {
        let data = b"hello";
        assert_eq!(
            slice_bytes(data, Some((0, 99)), "x.txt").unwrap(),
            b"hello"
        );
    }

    #[test]
    fn slice_rejects_start_past_end() {
        let data = b"hi";
        assert!(slice_bytes(data, Some((5, 10)), "x.txt").is_err());
    }

    #[test]
    fn pick_archive_flag_wins() {
        let r = ArchiveRef::Path { path: "/a/b.zip".into() };
        assert_eq!(pick_archive_spec(&r, Some("/x/y.zip")).unwrap(), "/x/y.zip");
    }

    #[test]
    fn pick_archive_falls_back_to_path_ref() {
        let r = ArchiveRef::Path { path: "/a/b.zip".into() };
        assert_eq!(pick_archive_spec(&r, None).unwrap(), "/a/b.zip");
    }

    #[test]
    fn pick_archive_bare_ca_needs_flag() {
        let r = ArchiveRef::Ca { sha256_hex: "a".repeat(64) };
        assert!(pick_archive_spec(&r, None).is_err());
    }
}
