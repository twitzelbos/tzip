//! `tzip sign` — append an ML-DSA-65 signature sentinel to an
//! archive (#234).
//!
//! The signature sentinel lives at `.tzip/sig.v1` as a small JSON
//! payload:
//!
//! ```json
//! {
//!   "version": 1,
//!   "algorithm": "ml-dsa-65",
//!   "root_hash": "<hex sha256>",
//!   "signatures": [
//!     { "signer_fingerprint": "<hex8>", "signature": "<base64>" }
//!   ]
//! }
//! ```
//!
//! Multi-signer archives: each `--identity` passed to `tzip sign`
//! appends its own entry to the `signatures` array. Re-signing an
//! archive that already carries a `.tzip/sig.v1` merges — prior
//! signatures stay, new ones are appended. Operators who want a
//! clean start can `tzip u --delete '.tzip/sig.v1'` first.
//!
//! The append uses the standard `ZipWriter::new_at(cd_offset)`
//! truncate-then-append path: existing LFHs + bodies stay at their
//! original offsets, only the CDR + EOCD is re-serialised + the
//! fresh sentinel's LFH + body is appended.

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use clap::Args;
use std::fs;
use std::io::{Seek, SeekFrom};
use std::path::PathBuf;

use crate::options::resolve_password;
use crate::pqc::keys::read_mldsa_priv_file;
use crate::pqc::sig::{
    compute_root_hash, sign_root_hash, verifier_fingerprint, ArchiveVerifyingKey, EntryDigestInput,
    SigningIdentity,
};
use crate::reader::open_archive;
use crate::zipformat::ReadEntry;
use crate::zipwriter::{EncodedEntry, ZipWriter};

#[derive(Args, Debug)]
pub struct SignArgs {
    /// Archive to sign in place. Must be a local file.
    pub archive: PathBuf,

    /// ML-DSA-65 signing identity (private-key file). Repeatable
    /// for multi-signer archives; each signer's signature is
    /// appended to the shared `.tzip/sig.v1` sentinel.
    #[arg(long, value_name = "PATH", required = true)]
    pub identity: Vec<PathBuf>,

    /// Archive password — threaded through so an existing
    /// `.tzip/sig.v1` sentinel (if any; re-sign case) can be read
    /// on password-protected archives. Not consulted on fresh signs.
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    #[arg(long, conflicts_with = "password")]
    pub password_file: Option<PathBuf>,

    #[arg(short = 'q', long)]
    pub quiet: bool,
}

#[derive(Clone, Debug)]
pub struct SignOptions {
    pub archive: PathBuf,
    pub identities: Vec<PathBuf>,
    pub password: Option<String>,
    pub quiet: bool,
}

impl SignArgs {
    pub fn into_options(self) -> Result<SignOptions> {
        Ok(SignOptions {
            archive: self.archive,
            identities: self.identity,
            password: resolve_password(
                self.password.as_deref(),
                self.password_file.as_deref(),
            )?,
            quiet: self.quiet,
        })
    }
}

pub const SIG_SENTINEL_NAME: &str = ".tzip/sig.v1";

/// JSON payload shape stored at `.tzip/sig.v1`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SigSentinel {
    pub version: u32,
    pub algorithm: String,
    /// Hex-encoded SHA-256 of the archive root.
    pub root_hash: String,
    pub signatures: Vec<SigRecord>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SigRecord {
    /// 16-hex-char (8-byte) fingerprint of the verifying key.
    pub signer_fingerprint: String,
    /// Base64-encoded ML-DSA-65 signature.
    pub signature: String,
}

pub fn run(opts: SignOptions) -> Result<i32> {
    if opts.identities.is_empty() {
        bail!("tzip sign: at least one --identity is required");
    }

    let spec = opts.archive.to_string_lossy().into_owned();
    if spec.starts_with("s3://") || spec.starts_with("http://") || spec.starts_with("https://") {
        bail!(
            "tzip sign: remote archives not supported yet — pull local, \
             sign, then `tzip u s3://...` to push back"
        );
    }

    let mut arch = open_archive(&spec).with_context(|| format!("open archive {}", spec))?;
    if let Some(pw) = opts.password.as_deref() {
        arch.attach_password(pw.to_string());
    }

    // Collect every entry's CDR metadata, excluding the sentinel's
    // own slot (so re-signing is stable — the digest of the archive
    // doesn't depend on the previous signature's size).
    let entries_snapshot: Vec<ReadEntry> = arch
        .iter_entries()
        .filter(|e| e.name != SIG_SENTINEL_NAME)
        .cloned()
        .collect();
    let cd_offset = arch.cd_offset();

    // Compute root hash. CDR extents are intentionally not in the
    // preimage — see `src/pqc/sig.rs` module docs.
    let digest_inputs: Vec<EntryDigestInput<'_>> = entries_snapshot
        .iter()
        .map(|e| EntryDigestInput {
            name: &e.name,
            crc32: e.crc32,
            uncomp_size: e.uncomp_size,
            comp_size: e.comp_size,
        })
        .collect();
    let root = compute_root_hash(&digest_inputs);

    // Load identities + sign.
    let mut identities: Vec<(SigningIdentity, ArchiveVerifyingKey)> = Vec::new();
    for p in &opts.identities {
        let id = read_mldsa_priv_file(p)
            .with_context(|| format!("read identity {}", p.display()))?;
        // Reconstruct the verifying key so we can fingerprint it.
        let vk = reconstruct_verifying_key(&id)
            .with_context(|| format!("reconstruct verifier for {}", p.display()))?;
        identities.push((id, vk));
    }

    // Merge with any existing .tzip/sig.v1 sentinel.
    let mut sentinel: SigSentinel =
        match arch.lookup_entry_idx(SIG_SENTINEL_NAME) {
            Some(idx) => {
                let mut body: Vec<u8> = Vec::new();
                arch.stream_entry_to(idx, opts.password.as_deref(), &mut body)
                    .context("read prior .tzip/sig.v1 body")?;
                let prior: SigSentinel = serde_json::from_slice(&body)
                    .context("decode prior .tzip/sig.v1 JSON")?;
                if prior.root_hash != hex::encode(root) {
                    bail!(
                        "tzip sign: existing .tzip/sig.v1 has root_hash {} but \
                         current archive hashes to {} — delete the stale sentinel \
                         (`tzip u --delete '.tzip/sig.v1'`) and re-sign",
                        prior.root_hash,
                        hex::encode(root),
                    );
                }
                prior
            }
            None => SigSentinel {
                version: 1,
                algorithm: "ml-dsa-65".to_string(),
                root_hash: hex::encode(root),
                signatures: Vec::new(),
            },
        };

    for (id, vk) in &identities {
        let sig = sign_root_hash(id, &root)?;
        sentinel.signatures.push(SigRecord {
            signer_fingerprint: hex::encode(verifier_fingerprint(vk)),
            signature: B64.encode(&sig),
        });
    }

    let body = serde_json::to_vec_pretty(&sentinel).context("serialize sig sentinel")?;

    // Re-serialise the CDR with the new sentinel appended.
    //
    // We do this by:
    //   1. snapshotting the existing CDR entries (so we can
    //      re-record them in the new writer),
    //   2. dropping our read-side Archive handle,
    //   3. opening the file R+W and truncating at cd_offset,
    //   4. seeking to cd_offset and starting a fresh ZipWriter
    //      at that position,
    //   5. record_existing() for every carried entry,
    //   6. write_entry() for the new sentinel,
    //   7. finish() — writes fresh CDR + EOCD.
    let snapshot = entries_snapshot;
    let had_prior_sentinel = arch.lookup_entry_idx(SIG_SENTINEL_NAME).is_some();
    drop(arch);

    // When re-signing: the old sentinel's LFH+body stays on disk
    // between the last-non-sentinel entry and the old cd_offset,
    // orphaned (no CDR entry → no reader surfaces it). That's a
    // small wart but harmless; a user who cares runs `tzip u
    // --atomic` to compact. Flag it on verbose.
    if had_prior_sentinel && !opts.quiet {
        eprintln!(
            "tzip sign: replaced existing .tzip/sig.v1 (prior LFH+body left \
             orphaned between last entry and CDR; run `tzip u --atomic` to \
             compact)"
        );
    }

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&opts.archive)
        .with_context(|| format!("open {} for R+W", opts.archive.display()))?;
    file.set_len(cd_offset)
        .with_context(|| format!("truncate {} to cd_offset={}", opts.archive.display(), cd_offset))?;
    file.seek(SeekFrom::Start(cd_offset))?;

    let mut zw = ZipWriter::new_at(file, cd_offset);
    for re in &snapshot {
        zw.record_existing(re, re.lfh_offset);
    }

    // Build the sentinel entry. Stored (method 0), no encryption
    // — the signature is itself a public attestation; encrypting
    // it would only obscure the signer identity for integrity
    // consumers.
    let entry = encoded_entry_for_sentinel(SIG_SENTINEL_NAME, body)?;
    zw.write_entry(entry).context("write .tzip/sig.v1 entry")?;
    let _inner = zw.finish().context("finish signed archive")?;

    if !opts.quiet {
        for sig in &sentinel.signatures[sentinel.signatures.len().saturating_sub(identities.len())..] {
            eprintln!(
                "tzip sign: signed by {} ({})",
                sig.signer_fingerprint, sentinel.algorithm,
            );
        }
        eprintln!(
            "tzip sign: {} total signature(s) now embedded in {}",
            sentinel.signatures.len(),
            opts.archive.display(),
        );
    }

    Ok(0)
}

/// Build a stored, unencrypted `.tzip/sig.v1` sentinel entry ready
/// for `ZipWriter::write_entry`.
fn encoded_entry_for_sentinel(name: &str, body: Vec<u8>) -> Result<EncodedEntry> {
    use crc32fast::Hasher as Crc32;
    let mut h = Crc32::new();
    h.update(&body);
    let crc32 = h.finalize();
    let uncomp = body.len() as u64;
    Ok(EncodedEntry {
        index: 0,
        name: name.to_string(),
        body,
        uncompressed_size: uncomp,
        crc32,
        method_on_wire: 0, // STORE
        inner_method: 0,
        encrypted: false,
        gp_bit1: false,
        version_needed: 20,
        mtime: {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            crate::dos_time::unix_to_dos(now)
        },
        external_attr: 0,
        md5_digest: None,
        sha256_digest: None,
        index_terms: None,
        facet_body: None,
        pdf_pages: None,
        pq_wrap: None,
    })
}

/// The ml-dsa crate stores keys as seeds; derive the verifying key
/// from the seed by regenerating the signing key.
fn reconstruct_verifying_key(id: &SigningIdentity) -> Result<ArchiveVerifyingKey> {
    use ml_dsa::{Keypair, MlDsa65, Seed, SigningKey};
    if id.bytes.len() != 32 {
        return Err(anyhow!(
            "signing identity: wrong size {} (expected 32 bytes)",
            id.bytes.len()
        ));
    }
    let seed = Seed::try_from(id.bytes.as_slice())
        .map_err(|_| anyhow!("seed decode failed"))?;
    let sk = SigningKey::<MlDsa65>::from_seed(&seed);
    let vk = sk.verifying_key();
    Ok(ArchiveVerifyingKey {
        bytes: vk.encode().to_vec(),
    })
}
