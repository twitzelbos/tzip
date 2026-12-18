//! Per-entry PQC wrap extra-field (de)serialiser + AES-GCM body
//! encrypt / decrypt (#234 phase 2).
//!
//! Sits on top of [`crate::pqc::kem`] — that module handles the
//! raw hybrid KEM primitive (ML-KEM-768 + X25519 → HKDF) and
//! whole-plaintext wrapping. This module adds the on-disk framing
//! the ZIP pipeline needs:
//!
//! - A header carrying `inner_method` / `plaintext_crc32` /
//!   `plaintext_size` so the reader can decompress + verify integrity
//!   without a separate CRC pass.
//! - A `body_gcm_nonce` stored alongside the recipient wraps so the
//!   entry body ciphertext is just `AES-GCM(ct) || tag` — no inline
//!   nonce prefix, which lets the writer stream the body straight
//!   from the compressor.
//!
//! The authoritative on-disk layout lives in the doc comment on
//! [`crate::zipformat::TZIP_PQ_WRAP_EXTRA_ID`].
//!
//! ## Reuse of kem primitives
//!
//! [`crate::pqc::kem::wrap_body`] / `unwrap_body` are kept — they
//! predate this module and still underlie the kem round-trip tests.
//! They encapsulate per-call CEK + body-nonce generation + whole-
//! message encrypt, which the ZIP pipeline doesn't want (it needs
//! separate control over CEK and body-nonce so they can be stored in
//! the extra field ahead of the streamed body ciphertext). This
//! module therefore reaches into the lower-level `wrap_one` /
//! `try_unwrap_one` helpers directly rather than going through the
//! high-level API.

use anyhow::{anyhow, bail, Context, Result};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use rand::rngs::OsRng;
use rand_core::RngCore;
use std::io::Cursor;

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};

use super::kem::{
    try_unwrap_one, wrap_one, HybridIdentity, HybridRecipientPublicKey, AES_GCM_NONCE_LEN,
    AES_GCM_TAG_LEN, DATA_KEY_LEN, RECIPIENT_WRAP_LEN,
};

/// Version byte stored in the wrap extra header. Bump whenever the
/// on-disk layout changes.
pub const WRAP_FORMAT_VERSION: u8 = 1;

/// Fixed-size header before the per-recipient array:
///   `[version:1 inner_method:2 plaintext_crc32:4 plaintext_size:8 n:1]`
pub const WRAP_HEADER_LEN: usize = 1 + 2 + 4 + 8 + 1;

/// Fully parsed `TZIP_PQ_WRAP_EXTRA_ID` payload — everything the
/// reader needs to try each identity against each recipient slot
/// and then decrypt the entry body.
#[derive(Debug)]
pub struct ParsedPqcWrap<'a> {
    pub inner_method: u16,
    pub plaintext_crc32: u32,
    pub plaintext_size: u64,
    pub body_nonce: [u8; AES_GCM_NONCE_LEN],
    /// Borrowed per-recipient slots, each of length
    /// [`RECIPIENT_WRAP_LEN`].
    pub recipient_wraps: &'a [u8],
    pub n_recipients: u8,
}

impl<'a> ParsedPqcWrap<'a> {
    /// Parse a wrap extra body (the payload AFTER the standard
    /// `id:u16 size:u16` extra framing).
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < WRAP_HEADER_LEN {
            bail!(
                "pqc wrap extra too short: {} bytes, need ≥ {} for header",
                bytes.len(),
                WRAP_HEADER_LEN
            );
        }
        let mut cur = Cursor::new(bytes);
        let version = cur.read_u8()?;
        if version != WRAP_FORMAT_VERSION {
            bail!(
                "pqc wrap extra: unsupported version {} (reader handles v{})",
                version,
                WRAP_FORMAT_VERSION
            );
        }
        let inner_method = cur.read_u16::<LittleEndian>()?;
        let plaintext_crc32 = cur.read_u32::<LittleEndian>()?;
        let plaintext_size = cur.read_u64::<LittleEndian>()?;
        let n_recipients = cur.read_u8()?;
        if n_recipients == 0 {
            bail!("pqc wrap extra declares zero recipients");
        }
        let header_end = cur.position() as usize;
        let wraps_len = n_recipients as usize * RECIPIENT_WRAP_LEN;
        let expected_len = header_end + wraps_len + AES_GCM_NONCE_LEN;
        if bytes.len() != expected_len {
            bail!(
                "pqc wrap extra size mismatch: got {}, expected {} for {} recipient(s)",
                bytes.len(),
                expected_len,
                n_recipients
            );
        }
        let recipient_wraps = &bytes[header_end..header_end + wraps_len];
        let mut body_nonce = [0u8; AES_GCM_NONCE_LEN];
        body_nonce.copy_from_slice(&bytes[header_end + wraps_len..]);
        Ok(Self {
            inner_method,
            plaintext_crc32,
            plaintext_size,
            body_nonce,
            recipient_wraps,
            n_recipients,
        })
    }

    /// Iterate wrap slots, trying each identity against each. First
    /// identity that successfully decapsulates + unwraps the CEK
    /// wins; returns the recovered 32-byte CEK. Returns `None` if no
    /// identity matched any slot.
    pub fn try_unwrap_cek(&self, identities: &[HybridIdentity]) -> Option<[u8; DATA_KEY_LEN]> {
        for w in 0..self.n_recipients as usize {
            let start = w * RECIPIENT_WRAP_LEN;
            let slot = &self.recipient_wraps[start..start + RECIPIENT_WRAP_LEN];
            for id in identities {
                if let Some(cek) = try_unwrap_one(id, slot) {
                    return Some(cek);
                }
            }
        }
        None
    }
}

/// Encode + encrypt flow output — used by the pipeline to patch an
/// `EncodedEntry` with its final `(body, extra)` pair.
pub struct BuiltPqcEntry {
    /// `AES-256-GCM(compressed_body) || 16B tag`. This is what lands
    /// on disk as the entry body.
    pub ciphertext: Vec<u8>,
    /// Ready-to-emit `TZIP_PQ_WRAP_EXTRA_ID` payload (header +
    /// per-recipient wraps + body nonce).
    pub extra_blob: Vec<u8>,
}

/// Build the full on-disk extra blob + GCM-encrypt the compressed
/// body for one entry.
///
/// Generates a fresh 32-byte CEK and 12-byte body nonce via
/// `OsRng`. The CEK is wrapped once per recipient via
/// [`wrap_one`] (hybrid KEM → HKDF → AES-GCM(CEK)).
pub fn build_entry(
    recipients: &[HybridRecipientPublicKey],
    inner_method: u16,
    plaintext_crc32: u32,
    plaintext_size: u64,
    compressed_body: &[u8],
) -> Result<BuiltPqcEntry> {
    if recipients.is_empty() {
        bail!("pqc build_entry: at least one recipient required");
    }
    if recipients.len() > u8::MAX as usize {
        bail!(
            "pqc build_entry: at most {} recipients, got {}",
            u8::MAX,
            recipients.len()
        );
    }

    let mut rng = OsRng;

    // Fresh per-entry CEK + body nonce.
    let mut cek = [0u8; DATA_KEY_LEN];
    rng.fill_bytes(&mut cek);
    let mut body_nonce = [0u8; AES_GCM_NONCE_LEN];
    rng.fill_bytes(&mut body_nonce);

    // AES-256-GCM(compressed_body) under CEK + body_nonce.
    let cipher = Aes256Gcm::new_from_slice(&cek).expect("aes-256 key length");
    let mut ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&body_nonce),
            Payload { msg: compressed_body, aad: &[] },
        )
        .map_err(|e| anyhow!("pqc body encrypt failed: {}", e))?;

    // Build the extra header + per-recipient wrap array + body nonce.
    let mut extra = Vec::with_capacity(
        WRAP_HEADER_LEN + recipients.len() * RECIPIENT_WRAP_LEN + AES_GCM_NONCE_LEN,
    );
    extra.push(WRAP_FORMAT_VERSION);
    extra.write_u16::<LittleEndian>(inner_method)?;
    extra.write_u32::<LittleEndian>(plaintext_crc32)?;
    extra.write_u64::<LittleEndian>(plaintext_size)?;
    extra.push(recipients.len() as u8);
    for r in recipients {
        let wrap = wrap_one(&mut rng, r, &cek)
            .context("wrap CEK for recipient")?;
        extra.extend_from_slice(&wrap);
    }
    extra.extend_from_slice(&body_nonce);

    // Scrub the CEK; the ciphertext we just produced and the wraps
    // in `extra` are the only copies the pipeline needs.
    use zeroize::Zeroize;
    cek.zeroize();
    // `ciphertext.len() == compressed_body.len() + AES_GCM_TAG_LEN` — sanity.
    debug_assert_eq!(ciphertext.len(), compressed_body.len() + AES_GCM_TAG_LEN);
    ciphertext.shrink_to_fit();
    Ok(BuiltPqcEntry { ciphertext, extra_blob: extra })
}

/// Reader-side counterpart: given the recovered CEK + body nonce,
/// AES-GCM-decrypt the stored entry body (ciphertext || tag).
/// Returns the compressed plaintext bytes; the caller still has to
/// run it through the decompressor matched to the extra's
/// `inner_method`.
pub fn decrypt_body(
    cek: &[u8; DATA_KEY_LEN],
    body_nonce: &[u8; AES_GCM_NONCE_LEN],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    if ciphertext.len() < AES_GCM_TAG_LEN {
        bail!(
            "pqc entry body too short for GCM tag ({} < {})",
            ciphertext.len(),
            AES_GCM_TAG_LEN
        );
    }
    let cipher = Aes256Gcm::new_from_slice(cek).expect("aes-256 key length");
    cipher
        .decrypt(
            Nonce::from_slice(body_nonce),
            Payload { msg: ciphertext, aad: &[] },
        )
        .map_err(|e| anyhow!("pqc body decrypt failed (tag mismatch?): {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pqc::kem::generate_hybrid_keypair;

    #[test]
    fn roundtrip_single_recipient() {
        let (id, pk) = generate_hybrid_keypair();
        let compressed = b"the compressed body of some entry".to_vec();
        let crc = crc32fast::hash(&compressed);
        let built = build_entry(&[pk], 8, crc, compressed.len() as u64, &compressed)
            .expect("build");
        let parsed = ParsedPqcWrap::parse(&built.extra_blob).expect("parse");
        assert_eq!(parsed.inner_method, 8);
        assert_eq!(parsed.plaintext_crc32, crc);
        assert_eq!(parsed.plaintext_size, compressed.len() as u64);
        assert_eq!(parsed.n_recipients, 1);
        let cek = parsed.try_unwrap_cek(&[id]).expect("cek unwrap");
        let got = decrypt_body(&cek, &parsed.body_nonce, &built.ciphertext).expect("body");
        assert_eq!(got, compressed);
    }

    #[test]
    fn roundtrip_three_recipients_each_decrypts() {
        let (id_a, pk_a) = generate_hybrid_keypair();
        let (id_b, pk_b) = generate_hybrid_keypair();
        let (id_c, pk_c) = generate_hybrid_keypair();
        let compressed = vec![0xAAu8; 4096];
        let crc = crc32fast::hash(&compressed);
        let built = build_entry(
            &[pk_a, pk_b, pk_c],
            0,
            crc,
            compressed.len() as u64,
            &compressed,
        )
        .expect("build");
        let parsed = ParsedPqcWrap::parse(&built.extra_blob).expect("parse");
        assert_eq!(parsed.n_recipients, 3);

        for id in &[id_a, id_b, id_c] {
            let cek = parsed
                .try_unwrap_cek(std::slice::from_ref(id))
                .expect("cek");
            let got = decrypt_body(&cek, &parsed.body_nonce, &built.ciphertext).expect("body");
            assert_eq!(got, compressed);
        }
    }

    #[test]
    fn wrong_identity_returns_none() {
        let (_id, pk) = generate_hybrid_keypair();
        let (wrong, _) = generate_hybrid_keypair();
        let compressed = b"nope".to_vec();
        let built = build_entry(
            &[pk],
            0,
            crc32fast::hash(&compressed),
            compressed.len() as u64,
            &compressed,
        )
        .expect("build");
        let parsed = ParsedPqcWrap::parse(&built.extra_blob).expect("parse");
        assert!(parsed.try_unwrap_cek(&[wrong]).is_none());
    }

    #[test]
    fn tampered_body_fails_gcm_tag() {
        let (id, pk) = generate_hybrid_keypair();
        let compressed = b"authentic bytes".to_vec();
        let mut built = build_entry(
            &[pk],
            0,
            crc32fast::hash(&compressed),
            compressed.len() as u64,
            &compressed,
        )
        .expect("build");
        let parsed = ParsedPqcWrap::parse(&built.extra_blob).expect("parse");
        let cek = parsed.try_unwrap_cek(&[id]).expect("cek");
        // Flip one bit in the ciphertext body (not the tag — same
        // effect, GCM authenticates both).
        built.ciphertext[0] ^= 0x01;
        assert!(decrypt_body(&cek, &parsed.body_nonce, &built.ciphertext).is_err());
    }

    #[test]
    fn version_mismatch_rejected() {
        let (_id, pk) = generate_hybrid_keypair();
        let compressed = b"version matters".to_vec();
        let mut built = build_entry(
            &[pk],
            0,
            crc32fast::hash(&compressed),
            compressed.len() as u64,
            &compressed,
        )
        .expect("build");
        built.extra_blob[0] = 99; // bogus version
        let err = ParsedPqcWrap::parse(&built.extra_blob).unwrap_err();
        assert!(format!("{}", err).contains("version"));
    }

    #[test]
    fn short_extra_rejected() {
        let err = ParsedPqcWrap::parse(&[1u8, 2, 3]).unwrap_err();
        assert!(format!("{}", err).contains("too short"));
    }
}
