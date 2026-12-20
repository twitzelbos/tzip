//! Archive signing with ML-DSA-65 (FIPS 204).
//!
//! Signs the archive **root hash** — not individual entries, not the
//! raw file bytes. The root hash is computed from the CDR manifest so
//! two signers can co-sign the same archive without re-serialising
//! any entries, and so verification doesn't require streaming every
//! body byte.
//!
//! ## Root hash definition
//!
//! ```text
//! sha256(
//!   be64(n_entries) ‖
//!   foreach entry sorted by name:
//!     be64(name_len) ‖ name_bytes ‖
//!     be32(crc32) ‖ be64(uncomp_size) ‖ be64(comp_size)
//! )
//! ```
//!
//! Bytes are serialised in big-endian so the hash is wire-format
//! deterministic and endian-neutral. The sort is lexicographic on
//! the UTF-8 byte sequence of the name, so a signer and a verifier
//! independently iterating the same archive always produce the same
//! bytes.
//!
//! The CDR extents (`cdr_offset`, `cdr_size`) are deliberately NOT
//! in the preimage — appending the `.tzip/sig.v1` sentinel itself
//! shifts them, so including them would make the signature cover
//! its own container and defeat the whole point. The entry manifest
//! above fingerprints the content; the CRC+size tuple per entry
//! catches any body swap.
//!
//! ## Why not hash every entry body?
//!
//! The CRC-32 is already a non-cryptographic checksum; a motivated
//! attacker can swap in colliding bytes. Shipping each entry's SHA-256
//! in the CDR (via `--write-sha256`) would let us include them in
//! the root hash and get full cryptographic integrity for free.
//! That's an extension for v2 of this sentinel — see the TODO in
//! [`compute_root_hash`].

use anyhow::{anyhow, Result};
use ml_dsa::{
    signature::{Signer, Verifier},
    EncodedSignature, EncodedVerifyingKey, Keypair, MlDsa65, Signature, SigningKey, VerifyingKey,
};
use sha2::{Digest, Sha256};

/// ML-DSA-65 signing key wrapper. Stores the 32-byte **seed** form
/// (not the expanded private key) — that's what the ml-dsa crate's
/// canonical [`KeyExport`](ml_dsa::KeyExport) interface produces,
/// and it round-trips through [`SigningKey::from_seed`] to recover
/// the full expanded key.
#[derive(Clone)]
pub struct SigningIdentity {
    /// 32 bytes.
    pub bytes: Vec<u8>,
}

/// ML-DSA-65 verifying key wrapper. The encoded form is 1952 bytes
/// per FIPS 204.
#[derive(Clone)]
pub struct ArchiveVerifyingKey {
    pub bytes: Vec<u8>,
}

/// One entry's contribution to the root-hash preimage.
pub struct EntryDigestInput<'a> {
    pub name: &'a str,
    pub crc32: u32,
    pub uncomp_size: u64,
    pub comp_size: u64,
}

/// Generate a fresh ML-DSA-65 keypair.
pub fn generate_signing_keypair() -> (SigningIdentity, ArchiveVerifyingKey) {
    use ml_dsa::Generate;
    let sk = SigningKey::<MlDsa65>::generate();
    let vk = sk.verifying_key();
    (
        SigningIdentity {
            bytes: sk.to_seed().to_vec(),
        },
        ArchiveVerifyingKey {
            bytes: vk.encode().to_vec(),
        },
    )
}

/// Compute the archive root hash from the list of entries.
/// Entries are sorted by name before being folded into the digest,
/// so the caller can pass them in any order.
pub fn compute_root_hash(entries: &[EntryDigestInput<'_>]) -> [u8; 32] {
    let mut sorted: Vec<&EntryDigestInput<'_>> = entries.iter().collect();
    sorted.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));

    let mut h = Sha256::new();
    h.update((sorted.len() as u64).to_be_bytes());
    for e in &sorted {
        let name_bytes = e.name.as_bytes();
        h.update((name_bytes.len() as u64).to_be_bytes());
        h.update(name_bytes);
        h.update(e.crc32.to_be_bytes());
        h.update(e.uncomp_size.to_be_bytes());
        h.update(e.comp_size.to_be_bytes());
    }
    h.finalize().into()
}

/// Sign the root hash. Produces a 3309-byte ML-DSA-65 signature.
pub fn sign_root_hash(identity: &SigningIdentity, root_hash: &[u8; 32]) -> Result<Vec<u8>> {
    if identity.bytes.len() != 32 {
        return Err(anyhow!(
            "ml-dsa-65 signing key: wrong size (got {}, want 32 seed bytes)",
            identity.bytes.len()
        ));
    }
    let seed = ml_dsa::Seed::try_from(identity.bytes.as_slice())
        .map_err(|_| anyhow!("ml-dsa-65 seed decode failed"))?;
    let sk = SigningKey::<MlDsa65>::from_seed(&seed);
    let sig = sk.sign(root_hash);
    Ok(sig.encode().to_vec())
}

/// Verify a root-hash signature. Returns `Ok(())` on success; an
/// error with a specific reason otherwise.
pub fn verify_root_hash(
    verifier: &ArchiveVerifyingKey,
    root_hash: &[u8; 32],
    signature: &[u8],
) -> Result<()> {
    let vk_encoded = EncodedVerifyingKey::<MlDsa65>::try_from(verifier.bytes.as_slice())
        .map_err(|_| {
            anyhow!(
                "ml-dsa-65 verifying key: wrong size (got {})",
                verifier.bytes.len()
            )
        })?;
    let vk = VerifyingKey::<MlDsa65>::decode(&vk_encoded);
    let sig_encoded = EncodedSignature::<MlDsa65>::try_from(signature)
        .map_err(|_| anyhow!("ml-dsa-65 signature: wrong size (got {})", signature.len()))?;
    let sig = Signature::<MlDsa65>::decode(&sig_encoded)
        .ok_or_else(|| anyhow!("ml-dsa-65 signature: decode failed"))?;
    vk.verify(root_hash, &sig)
        .map_err(|e| anyhow!("ml-dsa-65 signature verify failed: {}", e))?;
    Ok(())
}

/// Short, stable fingerprint of a verifying key for display /
/// correlation in the `.tzip/sig.v1` sentinel. SHA-256 of the
/// verifier-key bytes, truncated to 8 bytes (16 hex chars) —
/// matches the ergonomic level of OpenSSH's `SHA256:` fingerprints
/// without being unreasonably long.
pub fn verifier_fingerprint(verifier: &ArchiveVerifyingKey) -> [u8; 8] {
    let full: [u8; 32] = Sha256::digest(&verifier.bytes).into();
    let mut out = [0u8; 8];
    out.copy_from_slice(&full[..8]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_entries() -> Vec<EntryDigestInput<'static>> {
        vec![
            EntryDigestInput {
                name: "alpha.txt",
                crc32: 0xdead_beef,
                uncomp_size: 100,
                comp_size: 80,
            },
            EntryDigestInput {
                name: "beta.log",
                crc32: 0xcafe_f00d,
                uncomp_size: 2048,
                comp_size: 400,
            },
        ]
    }

    #[test]
    fn root_hash_is_order_independent() {
        let e = fake_entries();
        let a = compute_root_hash(&e);
        let reversed: Vec<EntryDigestInput<'static>> = e.into_iter().rev().collect();
        let b = compute_root_hash(&reversed);
        assert_eq!(a, b, "root hash must be sort-order independent");
    }

    #[test]
    fn root_hash_sensitive_to_crc() {
        let mut e = fake_entries();
        let a = compute_root_hash(&e);
        e[0].crc32 ^= 1;
        let b = compute_root_hash(&e);
        assert_ne!(a, b, "root hash must change when CRC changes");
    }

    #[test]
    fn sign_verify_roundtrip() {
        let (id, vk) = generate_signing_keypair();
        let root = [0x33u8; 32];
        let sig = sign_root_hash(&id, &root).expect("sign");
        verify_root_hash(&vk, &root, &sig).expect("verify");
    }

    #[test]
    fn sign_verify_tamper() {
        let (id, vk) = generate_signing_keypair();
        let mut root = [0x33u8; 32];
        let sig = sign_root_hash(&id, &root).expect("sign");
        root[5] ^= 1;
        assert!(verify_root_hash(&vk, &root, &sig).is_err());
    }

    #[test]
    fn signature_from_one_key_fails_verify_under_another() {
        let (id_a, _vk_a) = generate_signing_keypair();
        let (_id_b, vk_b) = generate_signing_keypair();
        let root = [0x77u8; 32];
        let sig = sign_root_hash(&id_a, &root).expect("sign");
        assert!(verify_root_hash(&vk_b, &root, &sig).is_err());
    }

    #[test]
    fn fingerprint_is_stable() {
        let (_id, vk) = generate_signing_keypair();
        let a = verifier_fingerprint(&vk);
        let b = verifier_fingerprint(&vk);
        assert_eq!(a, b);
    }
}
