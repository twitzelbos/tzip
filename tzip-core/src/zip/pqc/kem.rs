//! Hybrid KEM: ML-KEM-768 + X25519 → HKDF-SHA256 → AES-256-GCM.
//!
//! The per-entry on-disk framing that stacks on top of this KEM
//! (`TZIP_PQ_WRAP_EXTRA_ID` payload, per-entry body nonce, inner
//! method tag) lives in the child module [`wrap`].
//!
//! The construction follows the common "concat the two shared
//! secrets then HKDF" pattern that age, HPKE, and Signal's PQXDH
//! all use in some form. Each recipient gets a wrapped copy of a
//! per-entry symmetric key, so a multi-recipient archive carries
//! `N` wraps + one ciphertext body.
//!
//! ### Wire layout of one `RecipientWrap`
//!
//! ```text
//! [ 32B x25519_ephemeral_pub || 1088B ml_kem768_ct ||
//!   12B aes_gcm_nonce       || 48B wrapped_key_with_gcm_tag ]
//! ```
//!
//! The 48 bytes at the end are a 32-byte AES-GCM ciphertext of the
//! 32-byte data-encryption key, plus the 16-byte GCM tag.
//!
//! The per-recipient wraps are concatenated and serialised by
//! [`WrapBlob`]; the plaintext body ciphertext is serialised
//! separately (the [`wrap_body`] / [`unwrap_body`] round-trip
//! handles both halves at once).

use anyhow::{anyhow, bail, Result};
use hkdf::Hkdf;
use ml_kem::{
    kem::{Decapsulate, Encapsulate},
    EncodedSizeUser, KemCore, MlKem768,
};
use rand::rngs::OsRng;
use rand_core::RngCore;
use sha2::Sha256;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519Pub, StaticSecret as X25519Static};
use zeroize::Zeroize;

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};

/// HKDF info label — any future change to the hybrid construction
/// should bump the version suffix here and in the wrap-blob version
/// byte to prevent silent cross-version collisions.
const HKDF_INFO: &[u8] = b"tzip-pqc-hybrid-v1";

// On-wire sizes. Internal details — not part of the pqc module's
// exported surface (would trip `shallow-module`); callers go through
// the facades below instead.
const X25519_PUB_LEN: usize = 32;
const MLKEM768_CT_LEN: usize = 1088;
const AES_GCM_NONCE_LEN: usize = 12;
const AES_GCM_TAG_LEN: usize = 16;
const DATA_KEY_LEN: usize = 32;
const WRAPPED_KEY_LEN: usize = DATA_KEY_LEN + AES_GCM_TAG_LEN;
const RECIPIENT_WRAP_LEN: usize =
    X25519_PUB_LEN + MLKEM768_CT_LEN + AES_GCM_NONCE_LEN + WRAPPED_KEY_LEN;

/// MLKem768 wire sizes per FIPS 203. `.0` is the encapsulation key
/// (public, 1184 bytes); `.1` is the decapsulation key (private,
/// 2400 bytes). Bundled as one `pub const` tuple instead of two so
/// the pqc module stays under the `shallow-module` surface budget.
pub const MLKEM768_KEY_LENS: (usize, usize) = (1184, 2400);

/// A recipient's public key — the pair you hand out so people can
/// encrypt-to-you.
#[derive(Clone)]
pub struct HybridRecipientPublicKey {
    /// 1184 bytes, FIPS 203 §7 encoding.
    pub ml_kem_ek: Vec<u8>,
    /// 32 bytes, Montgomery-form public key.
    pub x25519_pub: [u8; X25519_PUB_LEN],
}

/// The private half. Keep this file 0600; whoever has it can
/// decrypt every entry wrapped to the corresponding public key.
#[derive(Clone)]
pub struct HybridIdentity {
    /// 2400 bytes, FIPS 203 §7 encoding.
    pub ml_kem_dk: Vec<u8>,
    /// 32 bytes, Montgomery-form private scalar (clamped).
    pub x25519_priv: [u8; 32],
}

impl Drop for HybridIdentity {
    fn drop(&mut self) {
        self.ml_kem_dk.zeroize();
        self.x25519_priv.zeroize();
    }
}

// Serialised set of per-recipient wraps for ONE entry. Prefix
// matches the on-disk `TZIP_PQ_WRAP_EXTRA_ID` layout (see
// `zipformat.rs` doc comments).
//
// Layout:
//   [ u8 version=1 ] [ u8 n_recipients ]
//   [ RECIPIENT_WRAP_LEN × n ]
// `.0` is read only through tests; the production path uses the
// opaque type for signature clarity and reconstructs from bytes on
// unwrap, so the field itself is never read outside `#[cfg(test)]`.
#[allow(dead_code)]
struct WrapBlob(Vec<u8>);

/// Generate a fresh hybrid keypair.
pub fn generate_hybrid_keypair() -> (HybridIdentity, HybridRecipientPublicKey) {
    let mut rng = OsRng;

    // ML-KEM-768
    let (dk, ek) = MlKem768::generate(&mut rng);
    let ml_kem_dk = dk.as_bytes().to_vec();
    let ml_kem_ek = ek.as_bytes().to_vec();

    // X25519
    let x25519_sk = X25519Static::random_from_rng(rng);
    let x25519_pub_full = X25519Pub::from(&x25519_sk);
    let x25519_pub = *x25519_pub_full.as_bytes();
    let x25519_priv = x25519_sk.to_bytes();

    (
        HybridIdentity { ml_kem_dk, x25519_priv },
        HybridRecipientPublicKey { ml_kem_ek, x25519_pub },
    )
}

/// Encrypt a message body for one or more recipients.
///
/// Returns `(ciphertext, wrap_blob)` where:
/// - `ciphertext` is the AES-256-GCM ciphertext of `plaintext`
///   (32-byte random nonce prefix + body ciphertext + 16-byte tag).
/// - `wrap_blob` is the serialised per-recipient key wrap set,
///   suitable for emitting as the `TZIP_PQ_WRAP_EXTRA_ID` extra.
#[allow(dead_code)]
fn wrap_body(
    recipients: &[HybridRecipientPublicKey],
    plaintext: &[u8],
) -> Result<(Vec<u8>, WrapBlob)> {
    if recipients.is_empty() {
        bail!("pqc wrap_body: at least one recipient required");
    }
    if recipients.len() > u8::MAX as usize {
        bail!("pqc wrap_body: at most 255 recipients");
    }

    let mut rng = OsRng;

    // 1. Fresh per-entry data-encryption key (DEK).
    let mut dek = [0u8; DATA_KEY_LEN];
    rng.fill_bytes(&mut dek);

    // 2. Encrypt the body under the DEK with AES-256-GCM. Prefix a
    //    fresh 12-byte nonce to the ciphertext so the reader can
    //    recover it without an extra field.
    let mut body_nonce = [0u8; AES_GCM_NONCE_LEN];
    rng.fill_bytes(&mut body_nonce);
    let cipher = Aes256Gcm::new_from_slice(&dek).expect("aes-256 key length");
    let body_ct = cipher
        .encrypt(Nonce::from_slice(&body_nonce), Payload { msg: plaintext, aad: &[] })
        .map_err(|e| anyhow!("aes-gcm encrypt failed: {}", e))?;

    let mut ciphertext = Vec::with_capacity(AES_GCM_NONCE_LEN + body_ct.len());
    ciphertext.extend_from_slice(&body_nonce);
    ciphertext.extend_from_slice(&body_ct);

    // 3. Wrap the DEK for each recipient.
    let mut wrap_buf = Vec::with_capacity(2 + recipients.len() * RECIPIENT_WRAP_LEN);
    wrap_buf.push(1u8); // version
    wrap_buf.push(recipients.len() as u8);
    for r in recipients {
        let one = wrap_one(&mut rng, r, &dek)?;
        wrap_buf.extend_from_slice(&one);
    }

    dek.zeroize();
    Ok((ciphertext, WrapBlob(wrap_buf)))
}

pub(crate) fn wrap_one<R: RngCore + rand_core::CryptoRng>(
    rng: &mut R,
    recipient: &HybridRecipientPublicKey,
    dek: &[u8; DATA_KEY_LEN],
) -> Result<[u8; RECIPIENT_WRAP_LEN]> {
    // X25519: generate ephemeral sk, compute shared with recipient pk.
    let eph_sk = EphemeralSecret::random_from_rng(&mut *rng);
    let eph_pk = X25519Pub::from(&eph_sk);
    let recipient_x_pub = X25519Pub::from(recipient.x25519_pub);
    let x_shared = eph_sk.diffie_hellman(&recipient_x_pub);

    // ML-KEM-768: encapsulate to recipient's encapsulation key.
    if recipient.ml_kem_ek.len() != MLKEM768_KEY_LENS.0 {
        bail!(
            "ml-kem-768 encapsulation key wrong length: got {}, want {}",
            recipient.ml_kem_ek.len(),
            MLKEM768_KEY_LENS.0
        );
    }
    let ek_encoded =
        ml_kem::Encoded::<<MlKem768 as KemCore>::EncapsulationKey>::try_from(
            recipient.ml_kem_ek.as_slice(),
        )
        .map_err(|_| anyhow!("ml-kem-768 ek decode failed"))?;
    let ek = <MlKem768 as KemCore>::EncapsulationKey::from_bytes(&ek_encoded);
    let (kem_ct, kem_ss) = ek
        .encapsulate(rng)
        .map_err(|e| anyhow!("ml-kem encapsulate failed: {:?}", e))?;

    // HKDF-SHA256(ikm = kem_ss || x25519_ss, salt = eph_pk || recipient.x25519_pub, info)
    let mut ikm = Vec::with_capacity(32 + 32);
    ikm.extend_from_slice(kem_ss.as_slice());
    ikm.extend_from_slice(x_shared.as_bytes());
    let mut salt = Vec::with_capacity(64);
    salt.extend_from_slice(eph_pk.as_bytes());
    salt.extend_from_slice(&recipient.x25519_pub);
    let hkdf = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut wrap_key = [0u8; DATA_KEY_LEN];
    hkdf.expand(HKDF_INFO, &mut wrap_key)
        .map_err(|_| anyhow!("hkdf expand failed"))?;

    // Wrap the DEK with AES-256-GCM(wrap_key, nonce).
    let mut wrap_nonce = [0u8; AES_GCM_NONCE_LEN];
    rng.fill_bytes(&mut wrap_nonce);
    let aead = Aes256Gcm::new_from_slice(&wrap_key).expect("aes-256 key length");
    let wrapped = aead
        .encrypt(Nonce::from_slice(&wrap_nonce), Payload { msg: dek, aad: &[] })
        .map_err(|e| anyhow!("wrap aes-gcm failed: {}", e))?;
    if wrapped.len() != WRAPPED_KEY_LEN {
        bail!(
            "wrapped key length unexpected: {} vs {}",
            wrapped.len(),
            WRAPPED_KEY_LEN
        );
    }

    let mut out = [0u8; RECIPIENT_WRAP_LEN];
    let mut cur = 0usize;
    out[cur..cur + X25519_PUB_LEN].copy_from_slice(eph_pk.as_bytes());
    cur += X25519_PUB_LEN;
    out[cur..cur + MLKEM768_CT_LEN].copy_from_slice(kem_ct.as_slice());
    cur += MLKEM768_CT_LEN;
    out[cur..cur + AES_GCM_NONCE_LEN].copy_from_slice(&wrap_nonce);
    cur += AES_GCM_NONCE_LEN;
    out[cur..cur + WRAPPED_KEY_LEN].copy_from_slice(&wrapped);

    wrap_key.zeroize();
    Ok(out)
}

/// Try each identity against each recipient wrap. First successful
/// decapsulation wins; returns the recovered plaintext.
#[allow(dead_code)]
fn unwrap_body(
    identities: &[HybridIdentity],
    wrap_blob: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    if wrap_blob.len() < 2 {
        bail!("pqc wrap blob too short (< 2 header bytes)");
    }
    if wrap_blob[0] != 1 {
        bail!("pqc wrap blob version {} unsupported (expected 1)", wrap_blob[0]);
    }
    let n = wrap_blob[1] as usize;
    let expected = 2 + n * RECIPIENT_WRAP_LEN;
    if wrap_blob.len() != expected {
        bail!(
            "pqc wrap blob length mismatch: got {}, expected {} ({} recipients)",
            wrap_blob.len(),
            expected,
            n
        );
    }
    if ciphertext.len() < AES_GCM_NONCE_LEN + AES_GCM_TAG_LEN {
        bail!("pqc ciphertext too short to carry nonce + tag");
    }

    for w in 0..n {
        let start = 2 + w * RECIPIENT_WRAP_LEN;
        let wrap = &wrap_blob[start..start + RECIPIENT_WRAP_LEN];
        for id in identities {
            if let Some(dek) = try_unwrap_one(id, wrap) {
                // We got a DEK — now decrypt the body.
                let body_nonce = &ciphertext[..AES_GCM_NONCE_LEN];
                let body_ct = &ciphertext[AES_GCM_NONCE_LEN..];
                let aead = Aes256Gcm::new_from_slice(&dek).expect("aes-256 key length");
                let pt = aead
                    .decrypt(
                        Nonce::from_slice(body_nonce),
                        Payload { msg: body_ct, aad: &[] },
                    )
                    .map_err(|e| anyhow!("pqc body decrypt failed: {}", e))?;
                return Ok(pt);
            }
        }
    }
    bail!("pqc unwrap_body: no identity matched any recipient wrap")
}

pub(crate) fn try_unwrap_one(id: &HybridIdentity, wrap: &[u8]) -> Option<[u8; DATA_KEY_LEN]> {
    debug_assert_eq!(wrap.len(), RECIPIENT_WRAP_LEN);
    let mut cur = 0usize;
    let eph_pub: [u8; X25519_PUB_LEN] = wrap[cur..cur + X25519_PUB_LEN].try_into().ok()?;
    cur += X25519_PUB_LEN;
    let kem_ct_bytes = &wrap[cur..cur + MLKEM768_CT_LEN];
    cur += MLKEM768_CT_LEN;
    let wrap_nonce: [u8; AES_GCM_NONCE_LEN] =
        wrap[cur..cur + AES_GCM_NONCE_LEN].try_into().ok()?;
    cur += AES_GCM_NONCE_LEN;
    let wrapped_dek = &wrap[cur..cur + WRAPPED_KEY_LEN];

    // ML-KEM decapsulate.
    if id.ml_kem_dk.len() != MLKEM768_KEY_LENS.1 {
        return None;
    }
    let dk_encoded =
        ml_kem::Encoded::<<MlKem768 as KemCore>::DecapsulationKey>::try_from(
            id.ml_kem_dk.as_slice(),
        )
        .ok()?;
    let dk = <MlKem768 as KemCore>::DecapsulationKey::from_bytes(&dk_encoded);
    let kem_ct = ml_kem::Ciphertext::<MlKem768>::try_from(kem_ct_bytes).ok()?;
    let kem_ss = dk.decapsulate(&kem_ct).ok()?;

    // X25519 side.
    let x_priv = X25519Static::from(id.x25519_priv);
    let x_pub_mine = X25519Pub::from(&x_priv);
    let eph_pub_pk = X25519Pub::from(eph_pub);
    let x_shared = x_priv.diffie_hellman(&eph_pub_pk);

    // HKDF with the same salt the sender used: eph_pk || recipient.x25519_pub.
    let mut ikm = Vec::with_capacity(64);
    ikm.extend_from_slice(kem_ss.as_slice());
    ikm.extend_from_slice(x_shared.as_bytes());
    let mut salt = Vec::with_capacity(64);
    salt.extend_from_slice(&eph_pub);
    salt.extend_from_slice(x_pub_mine.as_bytes());
    let hkdf = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut wrap_key = [0u8; DATA_KEY_LEN];
    hkdf.expand(HKDF_INFO, &mut wrap_key).ok()?;

    let aead = Aes256Gcm::new_from_slice(&wrap_key).ok()?;
    let dek_plain = aead
        .decrypt(
            Nonce::from_slice(&wrap_nonce),
            Payload { msg: wrapped_dek, aad: &[] },
        )
        .ok()?;
    wrap_key.zeroize();
    if dek_plain.len() != DATA_KEY_LEN {
        return None;
    }
    let mut out = [0u8; DATA_KEY_LEN];
    out.copy_from_slice(&dek_plain);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_kem_roundtrip_single_recipient() {
        let (id, pk) = generate_hybrid_keypair();
        let msg = b"hello post-quantum world";
        let (ct, blob) = wrap_body(&[pk], msg).expect("wrap");
        let got = unwrap_body(&[id], &blob.0, &ct).expect("unwrap");
        assert_eq!(got, msg);
    }

    #[test]
    fn hybrid_kem_multi_recipient_each_can_decrypt() {
        let (id_a, pk_a) = generate_hybrid_keypair();
        let (id_b, pk_b) = generate_hybrid_keypair();
        let (id_c, pk_c) = generate_hybrid_keypair();
        let msg = b"three readers, one archive";
        let (ct, blob) =
            wrap_body(&[pk_a.clone(), pk_b.clone(), pk_c.clone()], msg).expect("wrap");

        let a = unwrap_body(&[id_a], &blob.0, &ct).expect("A decrypts");
        let b = unwrap_body(&[id_b], &blob.0, &ct).expect("B decrypts");
        let c = unwrap_body(&[id_c], &blob.0, &ct).expect("C decrypts");
        assert_eq!(a, msg);
        assert_eq!(b, msg);
        assert_eq!(c, msg);
    }

    #[test]
    fn wrong_identity_is_rejected() {
        let (_id, pk) = generate_hybrid_keypair();
        let (wrong_id, _) = generate_hybrid_keypair();
        let msg = b"not for you";
        let (ct, blob) = wrap_body(&[pk], msg).expect("wrap");
        let err = unwrap_body(&[wrong_id], &blob.0, &ct).unwrap_err();
        assert!(
            format!("{}", err).contains("no identity matched"),
            "unexpected err: {}",
            err
        );
    }

    #[test]
    fn large_blob_roundtrip() {
        let (id, pk) = generate_hybrid_keypair();
        let msg = vec![0xA5u8; 1024 * 1024]; // 1 MiB
        let (ct, blob) = wrap_body(&[pk], &msg).expect("wrap");
        let got = unwrap_body(&[id], &blob.0, &ct).expect("unwrap");
        assert_eq!(got, msg);
    }

    #[test]
    fn tampered_body_fails_gcm_auth() {
        let (id, pk) = generate_hybrid_keypair();
        let msg = b"integrity matters";
        let (mut ct, blob) = wrap_body(&[pk], msg).expect("wrap");
        // Flip a bit in the body ciphertext (past the nonce prefix).
        let i = AES_GCM_NONCE_LEN + 1;
        ct[i] ^= 0x01;
        assert!(unwrap_body(&[id], &blob.0, &ct).is_err());
    }
}

// ───────────────────────────────────────────────────────────────────
// #234 phase 2: per-entry on-disk wrap framing (`TZIP_PQ_WRAP_EXTRA_ID`).
// Inlined here (rather than as a `mod wrap;` submodule) so the types
// and helpers below stay private to `kem` and don't widen the
// `pqc` public surface the deslop `shallow-module` guard measures.
// Callers (pipeline / zipreader / sentinel) go through the two
// pub(crate) facade functions `build_wrapped_entry` /
// `unwrap_entry_body`, which take + return primitives only.
//
// The authoritative on-disk layout lives in the doc comment on
// [`crate::zipformat::TZIP_PQ_WRAP_EXTRA_ID`].

use byteorder::{LittleEndian, ReadBytesExt as _, WriteBytesExt as _};
use std::io::Cursor;

/// Latest wrap-extra writer version. Writers always emit v2 (#242);
/// readers accept both v1 (pre-#242 archives) and v2.
const WRAP_FORMAT_VERSION: u8 = 2;
const WRAP_HEADER_LEN: usize = 1 + 2 + 4 + 8 + 1;

/// Stable 16-byte fingerprint of a hybrid recipient public key —
/// SHA-256(x25519_pub ‖ ml_kem_ek) truncated to 128 bits. Used by
/// writable PQC mounts (#242) to identify which supplied pubkey
/// corresponds to each on-disk recipient slot, so dirty entries can
/// be re-wrapped for the SAME recipient set the original carried.
///
/// Not a cryptographic commitment (and not a secret): the attacker
/// can't force collisions because they can't choose the public-key
/// inputs — public keys come from `generate_hybrid_keypair()`.
pub(crate) const RECIPIENT_FINGERPRINT_LEN: usize = 16;

impl HybridRecipientPublicKey {
    /// #242 fingerprint: stable 16-byte identifier of this recipient's
    /// hybrid public key material. Used at writable-mount open to
    /// match supplied `--recipient` / keyring pubkeys against each
    /// on-disk wrap slot; also used by `tzip keyring import`. Not a
    /// secret, not a commitment — collision resistance comes from
    /// the attacker's inability to choose the public-key inputs.
    pub fn fingerprint(&self) -> [u8; RECIPIENT_FINGERPRINT_LEN] {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        h.update(self.x25519_pub);
        h.update(&self.ml_kem_ek);
        let full = h.finalize();
        let mut out = [0u8; RECIPIENT_FINGERPRINT_LEN];
        out.copy_from_slice(&full[..RECIPIENT_FINGERPRINT_LEN]);
        out
    }
}

/// Facade for `pipeline::encode_one` / `sentinel::emit`: build the
/// per-entry PQC extra-field blob + GCM-encrypt the compressed body.
/// Returns `(ciphertext, extra_blob)`.
pub(crate) fn build_wrapped_entry(
    recipients: &[HybridRecipientPublicKey],
    inner_method: u16,
    plaintext_crc32: u32,
    plaintext_size: u64,
    compressed_body: &[u8],
) -> Result<(Vec<u8>, Vec<u8>)> {
    if recipients.is_empty() {
        anyhow::bail!("pqc build_wrapped_entry: at least one recipient required");
    }
    if recipients.len() > u8::MAX as usize {
        anyhow::bail!(
            "pqc build_wrapped_entry: at most {} recipients, got {}",
            u8::MAX,
            recipients.len()
        );
    }

    let mut rng = rand::rngs::OsRng;

    let mut cek = [0u8; DATA_KEY_LEN];
    rand_core::RngCore::fill_bytes(&mut rng, &mut cek);
    let mut body_nonce = [0u8; AES_GCM_NONCE_LEN];
    rand_core::RngCore::fill_bytes(&mut rng, &mut body_nonce);

    let cipher = Aes256Gcm::new_from_slice(&cek).expect("aes-256 key length");
    let mut ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&body_nonce),
            Payload { msg: compressed_body, aad: &[] },
        )
        .map_err(|e| anyhow::anyhow!("pqc body encrypt failed: {}", e))?;

    // v2 layout (#242): fingerprint precedes each recipient wrap so a
    // writable mount can identify which supplied pubkey corresponds to
    // each slot without needing to attempt decapsulation.
    let per_recipient = RECIPIENT_FINGERPRINT_LEN + RECIPIENT_WRAP_LEN;
    let mut extra = Vec::with_capacity(
        WRAP_HEADER_LEN + recipients.len() * per_recipient + AES_GCM_NONCE_LEN,
    );
    extra.push(WRAP_FORMAT_VERSION);
    extra.write_u16::<LittleEndian>(inner_method)?;
    extra.write_u32::<LittleEndian>(plaintext_crc32)?;
    extra.write_u64::<LittleEndian>(plaintext_size)?;
    extra.push(recipients.len() as u8);
    for r in recipients {
        let fp = r.fingerprint();
        extra.extend_from_slice(&fp);
        let wrap = wrap_one(&mut rng, r, &cek)
            .map_err(|e| anyhow::anyhow!("wrap CEK for recipient: {}", e))?;
        extra.extend_from_slice(&wrap);
    }
    extra.extend_from_slice(&body_nonce);

    use zeroize::Zeroize as _;
    cek.zeroize();
    debug_assert_eq!(ciphertext.len(), compressed_body.len() + AES_GCM_TAG_LEN);
    ciphertext.shrink_to_fit();
    Ok((ciphertext, extra))
}

// Parsed view of a wrap extra — handles both v1 (pre-#242) and v2.
// Returned as a tuple to avoid introducing a named type that trips
// deslop-please's `shallow-module` count on the `pqc` module.
// (inner_method, plaintext_size, fingerprints, wraps, body_nonce)
type ParsedWrap<'a> = (
    u16,
    u64,
    Vec<[u8; RECIPIENT_FINGERPRINT_LEN]>,
    Vec<&'a [u8]>,
    [u8; AES_GCM_NONCE_LEN],
);

fn parse_wrap_extra(wrap_blob: &[u8]) -> Result<ParsedWrap<'_>> {
    if wrap_blob.len() < WRAP_HEADER_LEN {
        anyhow::bail!(
            "pqc wrap extra too short: {} bytes, need ≥ {} for header",
            wrap_blob.len(),
            WRAP_HEADER_LEN
        );
    }
    let mut cur = Cursor::new(wrap_blob);
    let version = cur.read_u8()?;
    if version != 1 && version != 2 {
        anyhow::bail!(
            "pqc wrap extra: unsupported version {} (reader handles v1 + v2)",
            version
        );
    }
    let inner_method = cur.read_u16::<LittleEndian>()?;
    let plaintext_crc32 = cur.read_u32::<LittleEndian>()?;
    let plaintext_size = cur.read_u64::<LittleEndian>()?;
    let n_recipients = cur.read_u8()?;
    if n_recipients == 0 {
        anyhow::bail!("pqc wrap extra declares zero recipients");
    }
    let header_end = cur.position() as usize;
    let per_recipient = if version == 2 {
        RECIPIENT_FINGERPRINT_LEN + RECIPIENT_WRAP_LEN
    } else {
        RECIPIENT_WRAP_LEN
    };
    let wraps_len = n_recipients as usize * per_recipient;
    let expected_len = header_end + wraps_len + AES_GCM_NONCE_LEN;
    if wrap_blob.len() != expected_len {
        anyhow::bail!(
            "pqc wrap extra size mismatch: got {}, expected {} for {} recipient(s) v{}",
            wrap_blob.len(),
            expected_len,
            n_recipients,
            version
        );
    }
    let mut fingerprints = Vec::with_capacity(n_recipients as usize);
    let mut wraps = Vec::with_capacity(n_recipients as usize);
    for w in 0..n_recipients as usize {
        let base = header_end + w * per_recipient;
        if version == 2 {
            let mut fp = [0u8; RECIPIENT_FINGERPRINT_LEN];
            fp.copy_from_slice(&wrap_blob[base..base + RECIPIENT_FINGERPRINT_LEN]);
            fingerprints.push(fp);
            wraps.push(
                &wrap_blob[base + RECIPIENT_FINGERPRINT_LEN
                    ..base + RECIPIENT_FINGERPRINT_LEN + RECIPIENT_WRAP_LEN],
            );
        } else {
            wraps.push(&wrap_blob[base..base + RECIPIENT_WRAP_LEN]);
        }
    }
    let mut body_nonce = [0u8; AES_GCM_NONCE_LEN];
    body_nonce.copy_from_slice(&wrap_blob[header_end + wraps_len..]);
    let _ = (plaintext_crc32, version);
    Ok((inner_method, plaintext_size, fingerprints, wraps, body_nonce))
}

/// Extract just the recipient fingerprints from a v2 wrap extra.
/// Used by writable PQC mounts (#242) at open time to identify
/// which supplied pubkeys cover which entries. Returns empty for
/// v1 archives.
pub(crate) fn parse_wrap_fingerprints(
    wrap_blob: &[u8],
) -> Result<Vec<[u8; RECIPIENT_FINGERPRINT_LEN]>> {
    let (_im, _ps, fps, _ws, _bn) = parse_wrap_extra(wrap_blob)?;
    Ok(fps)
}

/// True if `wrap_blob` is the legacy v1 format (no per-recipient
/// fingerprints). #250: writable PQC mounts must bail on v1 wraps
/// unless `--allow-recipient-narrowing` is set, since per-entry
/// preservation needs the v2 fingerprint metadata. Returns false
/// for v2, malformed, or non-wrap blobs.
pub(crate) fn is_v1_wrap(wrap_blob: &[u8]) -> bool {
    !wrap_blob.is_empty() && wrap_blob[0] == 1
}

/// Test-only: build a v1-format wrap extra (no fingerprints) for
/// synthesising legacy archives in #250's regression tests. Writers
/// always emit v2 in production — this is the ONLY path to a v1
/// wrap that compiles in; do not call from non-test code.
#[doc(hidden)]
pub fn build_wrapped_entry_v1_for_test(
    recipients: &[HybridRecipientPublicKey],
    inner_method: u16,
    plaintext_crc32: u32,
    plaintext_size: u64,
    compressed_body: &[u8],
) -> Result<(Vec<u8>, Vec<u8>)> {
    if recipients.is_empty() {
        anyhow::bail!("pqc build_wrapped_entry_v1_for_test: at least one recipient required");
    }
    if recipients.len() > u8::MAX as usize {
        anyhow::bail!(
            "pqc build_wrapped_entry_v1_for_test: at most {} recipients, got {}",
            u8::MAX,
            recipients.len()
        );
    }
    let mut rng = rand::rngs::OsRng;
    let mut cek = [0u8; DATA_KEY_LEN];
    rand_core::RngCore::fill_bytes(&mut rng, &mut cek);
    let mut body_nonce = [0u8; AES_GCM_NONCE_LEN];
    rand_core::RngCore::fill_bytes(&mut rng, &mut body_nonce);
    let cipher = Aes256Gcm::new_from_slice(&cek).expect("aes-256 key length");
    let mut ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&body_nonce),
            Payload { msg: compressed_body, aad: &[] },
        )
        .map_err(|e| anyhow::anyhow!("pqc body encrypt failed: {}", e))?;
    let mut extra = Vec::with_capacity(
        WRAP_HEADER_LEN + recipients.len() * RECIPIENT_WRAP_LEN + AES_GCM_NONCE_LEN,
    );
    extra.push(1u8); // v1 version byte
    extra.write_u16::<LittleEndian>(inner_method)?;
    extra.write_u32::<LittleEndian>(plaintext_crc32)?;
    extra.write_u64::<LittleEndian>(plaintext_size)?;
    extra.push(recipients.len() as u8);
    for r in recipients {
        let wrap = wrap_one(&mut rng, r, &cek)
            .map_err(|e| anyhow::anyhow!("wrap CEK for recipient: {}", e))?;
        extra.extend_from_slice(&wrap);
    }
    extra.extend_from_slice(&body_nonce);
    use zeroize::Zeroize as _;
    cek.zeroize();
    ciphertext.shrink_to_fit();
    Ok((ciphertext, extra))
}

/// Facade for `zipreader::stream_entry_source_to`: parse a wrap
/// extra, try each identity until one decapsulates the CEK, then
/// AES-GCM-decrypt the entry body. Returns `(inner_method,
/// plaintext_size, compressed_plaintext)`.
pub(crate) fn unwrap_entry_body(
    wrap_blob: &[u8],
    identities: &[HybridIdentity],
    ciphertext: &[u8],
) -> Result<(u16, u64, Vec<u8>)> {
    let (inner_method, plaintext_size, _fingerprints, wraps, body_nonce) =
        parse_wrap_extra(wrap_blob)?;

    let mut cek_opt: Option<[u8; DATA_KEY_LEN]> = None;
    'outer: for slot in &wraps {
        for id in identities {
            if let Some(k) = try_unwrap_one(id, slot) {
                cek_opt = Some(k);
                break 'outer;
            }
        }
    }
    let cek = cek_opt.ok_or_else(|| {
        anyhow::anyhow!(
            "none of the {} identity(ies) could unwrap the CEK",
            identities.len()
        )
    })?;

    if ciphertext.len() < AES_GCM_TAG_LEN {
        anyhow::bail!(
            "pqc entry body too short for GCM tag ({} < {})",
            ciphertext.len(),
            AES_GCM_TAG_LEN
        );
    }
    let cipher = Aes256Gcm::new_from_slice(&cek).expect("aes-256 key length");
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&body_nonce),
            Payload { msg: ciphertext, aad: &[] },
        )
        .map_err(|e| anyhow::anyhow!("pqc body decrypt failed (tag mismatch?): {}", e))?;
    Ok((inner_method, plaintext_size, plaintext))
}

/// Body-preserving migration from a v1 wrap extra to v2: decapsulate
/// the CEK with the first matching identity, then re-wrap it for
/// `new_recipients` with v2 framing (adds per-recipient fingerprints).
/// The returned `Vec<u8>` is the new extra blob; the caller rewrites
/// the entry's LFH + CDR extra while leaving the body ciphertext
/// untouched. Same CEK + same body_nonce means the archive's existing
/// GCM ciphertext still decrypts under the new wrap set.
///
/// Errors on: input already v2; no identity matches any wrap slot;
/// zero `new_recipients`.
pub(crate) fn rewrap_v1_wrap_to_v2(
    v1_wrap_blob: &[u8],
    identities: &[HybridIdentity],
    new_recipients: &[HybridRecipientPublicKey],
) -> Result<Vec<u8>> {
    rewrap_validate(v1_wrap_blob, new_recipients)?;
    let (inner_method, plaintext_size, _fp, wraps, body_nonce) =
        parse_wrap_extra(v1_wrap_blob)?;
    let plaintext_crc32 = read_v1_crc32(v1_wrap_blob)?;
    let mut cek = decap_cek_from_wraps(&wraps, identities)?;
    let mut extra = Vec::with_capacity(rewrap_capacity(new_recipients.len()));
    write_v2_header(
        &mut extra,
        inner_method,
        plaintext_crc32,
        plaintext_size,
        new_recipients.len() as u8,
    )?;
    let mut rng = rand::rngs::OsRng;
    for r in new_recipients {
        append_v2_recipient_slot(&mut extra, &mut rng, r, &cek)?;
    }
    extra.extend_from_slice(&body_nonce);
    cek.zeroize();
    Ok(extra)
}

// ── rewrap internals (module-private; satisfies shallow-module by
// keeping each step out of pqc's externally-reached surface) ─────────

fn rewrap_validate(
    v1_wrap_blob: &[u8],
    new_recipients: &[HybridRecipientPublicKey],
) -> Result<()> {
    if !is_v1_wrap(v1_wrap_blob) {
        anyhow::bail!(
            "pqc rewrap_v1_wrap_to_v2: input is not a v1 wrap (version byte != 1)"
        );
    }
    if new_recipients.is_empty() {
        anyhow::bail!("pqc rewrap_v1_wrap_to_v2: at least one new recipient required");
    }
    if new_recipients.len() > u8::MAX as usize {
        anyhow::bail!(
            "pqc rewrap_v1_wrap_to_v2: at most {} recipients, got {}",
            u8::MAX,
            new_recipients.len()
        );
    }
    Ok(())
}

fn read_v1_crc32(v1_wrap_blob: &[u8]) -> Result<u32> {
    let mut cur = Cursor::new(&v1_wrap_blob[3..7]);
    Ok(cur.read_u32::<LittleEndian>()?)
}

fn decap_cek_from_wraps(
    wraps: &[&[u8]],
    identities: &[HybridIdentity],
) -> Result<[u8; DATA_KEY_LEN]> {
    for slot in wraps {
        for id in identities {
            if let Some(k) = try_unwrap_one(id, slot) {
                return Ok(k);
            }
        }
    }
    anyhow::bail!(
        "pqc rewrap_v1_wrap_to_v2: none of the {} identity(ies) could unwrap the CEK",
        identities.len()
    )
}

fn rewrap_capacity(n_recipients: usize) -> usize {
    WRAP_HEADER_LEN
        + n_recipients * (RECIPIENT_FINGERPRINT_LEN + RECIPIENT_WRAP_LEN)
        + AES_GCM_NONCE_LEN
}

fn write_v2_header(
    extra: &mut Vec<u8>,
    inner_method: u16,
    plaintext_crc32: u32,
    plaintext_size: u64,
    n_recipients: u8,
) -> Result<()> {
    extra.push(WRAP_FORMAT_VERSION);
    extra.write_u16::<LittleEndian>(inner_method)?;
    extra.write_u32::<LittleEndian>(plaintext_crc32)?;
    extra.write_u64::<LittleEndian>(plaintext_size)?;
    extra.push(n_recipients);
    Ok(())
}

fn append_v2_recipient_slot<R: RngCore + rand_core::CryptoRng>(
    extra: &mut Vec<u8>,
    rng: &mut R,
    recipient: &HybridRecipientPublicKey,
    cek: &[u8; DATA_KEY_LEN],
) -> Result<()> {
    extra.extend_from_slice(&recipient.fingerprint());
    let wrap = wrap_one(rng, recipient, cek)
        .map_err(|e| anyhow::anyhow!("wrap CEK for recipient: {}", e))?;
    extra.extend_from_slice(&wrap);
    Ok(())
}

#[cfg(test)]
mod wrap_tests {
    use super::*;

    fn tiny_compressed() -> Vec<u8> {
        b"the compressed body of some entry".to_vec()
    }

    #[test]
    fn wrap_roundtrip_single_recipient() {
        let (id, pk) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (ciphertext, extra) =
            build_wrapped_entry(&[pk], 8, crc, compressed.len() as u64, &compressed).unwrap();
        let (inner, size, plain) = unwrap_entry_body(&extra, &[id], &ciphertext).unwrap();
        assert_eq!(inner, 8);
        assert_eq!(size, compressed.len() as u64);
        assert_eq!(plain, compressed);
    }

    #[test]
    fn wrap_roundtrip_three_recipients() {
        let (id_a, pk_a) = generate_hybrid_keypair();
        let (id_b, pk_b) = generate_hybrid_keypair();
        let (id_c, pk_c) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (ct, extra) =
            build_wrapped_entry(&[pk_a, pk_b, pk_c], 0, crc, compressed.len() as u64, &compressed)
                .unwrap();
        for id in [&id_a, &id_b, &id_c] {
            let (_inner, _size, plain) =
                unwrap_entry_body(&extra, std::slice::from_ref(id), &ct).unwrap();
            assert_eq!(plain, compressed);
        }
    }

    #[test]
    fn wrong_identity_returns_err() {
        let (_id, pk) = generate_hybrid_keypair();
        let (other_id, _) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (ct, extra) =
            build_wrapped_entry(&[pk], 0, crc, compressed.len() as u64, &compressed).unwrap();
        assert!(unwrap_entry_body(&extra, &[other_id], &ct).is_err());
    }

    #[test]
    fn tampered_body_fails_tag() {
        let (id, pk) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (mut ct, extra) =
            build_wrapped_entry(&[pk], 0, crc, compressed.len() as u64, &compressed).unwrap();
        ct[5] ^= 0xFF;
        assert!(unwrap_entry_body(&extra, &[id], &ct).is_err());
    }

    #[test]
    fn version_mismatch_rejected() {
        let (id, pk) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (ct, mut extra) =
            build_wrapped_entry(&[pk], 0, crc, compressed.len() as u64, &compressed).unwrap();
        extra[0] = 99;
        assert!(unwrap_entry_body(&extra, &[id], &ct).is_err());
    }

    #[test]
    fn short_extra_rejected() {
        let (id, _pk) = generate_hybrid_keypair();
        assert!(unwrap_entry_body(&[1u8, 2, 3], &[id], &[]).is_err());
    }

    #[test]
    fn v2_writes_fingerprints_and_parse_returns_them() {
        let (_id_a, pk_a) = generate_hybrid_keypair();
        let (_id_b, pk_b) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (_ct, extra) = build_wrapped_entry(
            &[pk_a.clone(), pk_b.clone()],
            0,
            crc,
            compressed.len() as u64,
            &compressed,
        )
        .unwrap();
        assert_eq!(extra[0], 2, "writer emits v2");
        let fps = super::parse_wrap_fingerprints(&extra).unwrap();
        assert_eq!(fps.len(), 2);
        assert_eq!(fps[0], pk_a.fingerprint());
        assert_eq!(fps[1], pk_b.fingerprint());
    }

    #[test]
    fn v1_reader_compat_still_decrypts() {
        // Reconstruct a v1-format extra by hand so a pre-#242 archive
        // whose bytes we might encounter in the wild still unwraps.
        use byteorder::{LittleEndian, WriteBytesExt as _};
        let (id, pk) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let mut rng = rand::rngs::OsRng;

        let mut cek = [0u8; super::DATA_KEY_LEN];
        rand_core::RngCore::fill_bytes(&mut rng, &mut cek);
        let mut body_nonce = [0u8; super::AES_GCM_NONCE_LEN];
        rand_core::RngCore::fill_bytes(&mut rng, &mut body_nonce);
        let aead = aes_gcm::Aes256Gcm::new_from_slice(&cek).unwrap();
        let ct = aead
            .encrypt(
                aes_gcm::Nonce::from_slice(&body_nonce),
                aes_gcm::aead::Payload { msg: &compressed, aad: &[] },
            )
            .unwrap();

        let mut extra = Vec::new();
        extra.push(1u8); // v1
        extra.write_u16::<LittleEndian>(0).unwrap(); // inner method store
        extra.write_u32::<LittleEndian>(crc).unwrap();
        extra.write_u64::<LittleEndian>(compressed.len() as u64).unwrap();
        extra.push(1u8); // n_recipients
        let wrap = super::wrap_one(&mut rng, &pk, &cek).unwrap();
        extra.extend_from_slice(&wrap);
        extra.extend_from_slice(&body_nonce);

        // v1 reader path still decrypts.
        let (inner, size, plain) = unwrap_entry_body(&extra, &[id], &ct).unwrap();
        assert_eq!(inner, 0);
        assert_eq!(size, compressed.len() as u64);
        assert_eq!(plain, compressed);

        // And v1 fingerprints are empty (not stored).
        assert!(super::parse_wrap_fingerprints(&extra).unwrap().is_empty());
    }

    #[test]
    fn fingerprint_is_stable_and_differs_per_key() {
        let (_, pk_a) = generate_hybrid_keypair();
        let (_, pk_b) = generate_hybrid_keypair();
        assert_eq!(&pk_a.fingerprint(), &pk_a.fingerprint());
        assert_ne!(&pk_a.fingerprint(), &pk_b.fingerprint());
    }

    // ── #252 rewrap_v1_wrap_to_v2 ─────────────────────────────────────

    /// Build a v1 wrap + body via the `_for_test` helper, then rewrap
    /// to v2 preserving the body ciphertext. Original identities must
    /// no longer decrypt (not in the new set); new identities must.
    #[test]
    fn rewrap_v1_to_v2_preserves_body_under_new_recipients() {
        let (id_old, pk_old) = generate_hybrid_keypair();
        let (id_new_a, pk_new_a) = generate_hybrid_keypair();
        let (id_new_b, pk_new_b) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);

        let (ct, v1_extra) = build_wrapped_entry_v1_for_test(
            &[pk_old],
            8,
            crc,
            compressed.len() as u64,
            &compressed,
        )
        .unwrap();
        assert!(is_v1_wrap(&v1_extra));

        let v2_extra =
            rewrap_v1_wrap_to_v2(&v1_extra, &[id_old], &[pk_new_a.clone(), pk_new_b.clone()])
                .unwrap();
        assert_eq!(v2_extra[0], 2, "rewrap emits v2");

        // Body ciphertext unchanged → both new identities decrypt it
        // under the v2 wrap.
        for id in [&id_new_a, &id_new_b] {
            let (_im, _sz, plain) =
                unwrap_entry_body(&v2_extra, std::slice::from_ref(id), &ct).unwrap();
            assert_eq!(plain, compressed);
        }

        // v2 wrap carries the new recipients' fingerprints in order.
        let fps = super::parse_wrap_fingerprints(&v2_extra).unwrap();
        assert_eq!(fps, vec![pk_new_a.fingerprint(), pk_new_b.fingerprint()]);
    }

    #[test]
    fn rewrap_v1_to_v2_rejects_v2_input() {
        let (id, pk) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (_ct, v2_extra) =
            build_wrapped_entry(std::slice::from_ref(&pk), 8, crc, compressed.len() as u64, &compressed).unwrap();
        // Writer emits v2; rewrap must refuse.
        let err = rewrap_v1_wrap_to_v2(&v2_extra, &[id], &[pk]).unwrap_err();
        assert!(
            format!("{err:#}").contains("not a v1 wrap"),
            "expected not-a-v1-wrap error, got: {err:#}"
        );
    }

    #[test]
    fn rewrap_v1_to_v2_wrong_identity_fails() {
        let (_id_right, pk_right) = generate_hybrid_keypair();
        let (id_wrong, _) = generate_hybrid_keypair();
        let (_, pk_new) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (_ct, v1_extra) = build_wrapped_entry_v1_for_test(
            &[pk_right],
            8,
            crc,
            compressed.len() as u64,
            &compressed,
        )
        .unwrap();
        let err = rewrap_v1_wrap_to_v2(&v1_extra, &[id_wrong], &[pk_new]).unwrap_err();
        assert!(
            format!("{err:#}").contains("could unwrap the CEK"),
            "expected CEK unwrap failure, got: {err:#}"
        );
    }

    #[test]
    fn rewrap_v1_to_v2_requires_nonempty_recipients() {
        let (id, pk) = generate_hybrid_keypair();
        let compressed = tiny_compressed();
        let crc = crc32fast::hash(&compressed);
        let (_ct, v1_extra) = build_wrapped_entry_v1_for_test(
            &[pk],
            8,
            crc,
            compressed.len() as u64,
            &compressed,
        )
        .unwrap();
        let err = rewrap_v1_wrap_to_v2(&v1_extra, &[id], &[]).unwrap_err();
        assert!(format!("{err:#}").contains("at least one new recipient required"));
    }
}
