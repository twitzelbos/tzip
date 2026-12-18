//! Hybrid KEM: ML-KEM-768 + X25519 → HKDF-SHA256 → AES-256-GCM.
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

/// On-wire sizes.
pub const X25519_PUB_LEN: usize = 32;
pub const MLKEM768_CT_LEN: usize = 1088;
pub const AES_GCM_NONCE_LEN: usize = 12;
pub const AES_GCM_TAG_LEN: usize = 16;
pub const DATA_KEY_LEN: usize = 32;
pub const WRAPPED_KEY_LEN: usize = DATA_KEY_LEN + AES_GCM_TAG_LEN;
pub const RECIPIENT_WRAP_LEN: usize =
    X25519_PUB_LEN + MLKEM768_CT_LEN + AES_GCM_NONCE_LEN + WRAPPED_KEY_LEN;

/// MLKem768 encapsulation-key (public) size per FIPS 203.
pub const MLKEM768_EK_LEN: usize = 1184;
/// MLKem768 decapsulation-key (private) size per FIPS 203.
pub const MLKEM768_DK_LEN: usize = 2400;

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

/// Serialised set of per-recipient wraps for ONE entry. Prefix
/// matches the on-disk `TZIP_PQ_WRAP_EXTRA_ID` layout (see
/// `zipformat.rs` doc comments).
///
/// Layout:
/// ```text
///   [ u8 version=1 ] [ u8 n_recipients ]
///   [ RECIPIENT_WRAP_LEN × n ]
/// ```
pub struct WrapBlob(pub Vec<u8>);

/// Generate a fresh hybrid keypair.
pub fn generate_hybrid_keypair() -> (HybridIdentity, HybridRecipientPublicKey) {
    let mut rng = OsRng;

    // ML-KEM-768
    let (dk, ek) = MlKem768::generate(&mut rng);
    let ml_kem_dk = dk.as_bytes().to_vec();
    let ml_kem_ek = ek.as_bytes().to_vec();

    // X25519
    let x25519_sk = X25519Static::random_from_rng(&mut rng);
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
pub fn wrap_body(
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
    if recipient.ml_kem_ek.len() != MLKEM768_EK_LEN {
        bail!(
            "ml-kem-768 encapsulation key wrong length: got {}, want {}",
            recipient.ml_kem_ek.len(),
            MLKEM768_EK_LEN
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
pub fn unwrap_body(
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
    if id.ml_kem_dk.len() != MLKEM768_DK_LEN {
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
