//! PEM-ish serialization for tzip PQC keys.
//!
//! Four PEM labels, mirroring OpenSSH / age file conventions:
//!
//! - `TZIP PQ-HYBRID PUBLIC KEY` — recipient public key file
//! - `TZIP PQ-HYBRID PRIVATE KEY` — recipient identity file
//! - `TZIP ML-DSA-65 PUBLIC KEY` — archive-verifier (signer public)
//! - `TZIP ML-DSA-65 PRIVATE KEY` — archive-signer (private)
//!
//! Private-key files are written with mode 0600 on Unix. On other
//! OSes the file is written with default permissions; add an OS-
//! specific hardening pass in a follow-up if the deployment target
//! requires it.
//!
//! ## Hybrid key wire layout (body bytes under the PEM wrapper)
//!
//! Public:  `[ u8 version=1 ] [ 1184B ml_kem_ek ] [ 32B x25519_pub ]`
//! Private: `[ u8 version=1 ] [ 2400B ml_kem_dk ] [ 32B x25519_priv ]`
//!
//! ML-DSA-65 keys are stored verbatim as the ml-dsa crate's
//! `encode()` output (no version prefix — the signature algorithm
//! identifier is part of the PEM label, and a second key type will
//! live under a different label entirely).

use anyhow::{anyhow, bail, Result};
use std::fs;
use std::path::Path;

use super::kem::{HybridIdentity, HybridRecipientPublicKey, MLKEM768_KEY_LENS};
const MLKEM768_EK_LEN: usize = MLKEM768_KEY_LENS.0;
const MLKEM768_DK_LEN: usize = MLKEM768_KEY_LENS.1;
use super::sig::{ArchiveVerifyingKey, SigningIdentity};

const LABEL_HYBRID_PUB: &str = "TZIP PQ-HYBRID PUBLIC KEY";
const LABEL_HYBRID_PRIV: &str = "TZIP PQ-HYBRID PRIVATE KEY";
const LABEL_MLDSA_PUB: &str = "TZIP ML-DSA-65 PUBLIC KEY";
const LABEL_MLDSA_PRIV: &str = "TZIP ML-DSA-65 PRIVATE KEY";

const HYBRID_PUB_BODY_LEN: usize = 1 + MLKEM768_EK_LEN + 32;
const HYBRID_PRIV_BODY_LEN: usize = 1 + MLKEM768_DK_LEN + 32;
const HYBRID_VERSION: u8 = 1;

// ──────────────────────────────────────────────────────────────────────────
//  Encode
// ──────────────────────────────────────────────────────────────────────────

pub fn encode_hybrid_pub(pk: &HybridRecipientPublicKey) -> String {
    let mut body = Vec::with_capacity(HYBRID_PUB_BODY_LEN);
    body.push(HYBRID_VERSION);
    body.extend_from_slice(&pk.ml_kem_ek);
    body.extend_from_slice(&pk.x25519_pub);
    pem_encode(LABEL_HYBRID_PUB, &body)
}

pub fn encode_hybrid_priv(id: &HybridIdentity) -> String {
    let mut body = Vec::with_capacity(HYBRID_PRIV_BODY_LEN);
    body.push(HYBRID_VERSION);
    body.extend_from_slice(&id.ml_kem_dk);
    body.extend_from_slice(&id.x25519_priv);
    pem_encode(LABEL_HYBRID_PRIV, &body)
}

pub fn encode_mldsa_pub(vk: &ArchiveVerifyingKey) -> String {
    pem_encode(LABEL_MLDSA_PUB, &vk.bytes)
}

pub fn encode_mldsa_priv(id: &SigningIdentity) -> String {
    pem_encode(LABEL_MLDSA_PRIV, &id.bytes)
}

fn pem_encode(label: &str, body: &[u8]) -> String {
    // 64-char lines per RFC 7468. We hand-roll the formatter so we
    // don't pull in another crate just for this.
    use base64::{engine::general_purpose::STANDARD, Engine};
    let b64 = STANDARD.encode(body);
    let mut out = String::with_capacity(body.len() * 2);
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    let bytes = b64.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let end = (i + 64).min(bytes.len());
        out.push_str(std::str::from_utf8(&bytes[i..end]).unwrap());
        out.push('\n');
        i = end;
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

// ──────────────────────────────────────────────────────────────────────────
//  Decode
// ──────────────────────────────────────────────────────────────────────────

pub(crate) fn decode_hybrid_pub(s: &str) -> Result<HybridRecipientPublicKey> {
    let body = pem_decode(s, LABEL_HYBRID_PUB)?;
    if body.len() != HYBRID_PUB_BODY_LEN {
        bail!(
            "hybrid public key: wrong length (got {}, expected {})",
            body.len(),
            HYBRID_PUB_BODY_LEN
        );
    }
    if body[0] != HYBRID_VERSION {
        bail!("hybrid public key: unsupported version {}", body[0]);
    }
    let ml_kem_ek = body[1..1 + MLKEM768_EK_LEN].to_vec();
    let mut x25519_pub = [0u8; 32];
    x25519_pub.copy_from_slice(&body[1 + MLKEM768_EK_LEN..]);
    Ok(HybridRecipientPublicKey { ml_kem_ek, x25519_pub })
}

fn decode_hybrid_priv(s: &str) -> Result<HybridIdentity> {
    let body = pem_decode(s, LABEL_HYBRID_PRIV)?;
    if body.len() != HYBRID_PRIV_BODY_LEN {
        bail!(
            "hybrid private key: wrong length (got {}, expected {})",
            body.len(),
            HYBRID_PRIV_BODY_LEN
        );
    }
    if body[0] != HYBRID_VERSION {
        bail!("hybrid private key: unsupported version {}", body[0]);
    }
    let ml_kem_dk = body[1..1 + MLKEM768_DK_LEN].to_vec();
    let mut x25519_priv = [0u8; 32];
    x25519_priv.copy_from_slice(&body[1 + MLKEM768_DK_LEN..]);
    Ok(HybridIdentity { ml_kem_dk, x25519_priv })
}

fn decode_mldsa_pub(s: &str) -> Result<ArchiveVerifyingKey> {
    let body = pem_decode(s, LABEL_MLDSA_PUB)?;
    Ok(ArchiveVerifyingKey { bytes: body })
}

fn decode_mldsa_priv(s: &str) -> Result<SigningIdentity> {
    let body = pem_decode(s, LABEL_MLDSA_PRIV)?;
    Ok(SigningIdentity { bytes: body })
}

fn pem_decode(s: &str, want_label: &str) -> Result<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let begin = format!("-----BEGIN {}-----", want_label);
    let end = format!("-----END {}-----", want_label);
    let begin_idx = s
        .find(&begin)
        .ok_or_else(|| anyhow!("pem: missing `{}` header", begin))?;
    let end_idx = s
        .find(&end)
        .ok_or_else(|| anyhow!("pem: missing `{}` footer", end))?;
    if end_idx <= begin_idx {
        bail!("pem: end before begin");
    }
    let body_start = begin_idx + begin.len();
    let body_str = &s[body_start..end_idx];
    let collapsed: String = body_str.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = STANDARD
        .decode(collapsed.as_bytes())
        .map_err(|e| anyhow!("pem: base64 decode failed: {}", e))?;
    Ok(bytes)
}

// ──────────────────────────────────────────────────────────────────────────
//  File I/O helpers
// ──────────────────────────────────────────────────────────────────────────

/// Write `contents` to `path` with 0600 on Unix. Intended for
/// private-key files.
pub fn write_private_key_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).ok();
        }
    }
    fs::write(path, contents.as_bytes())
        .map_err(|e| anyhow!("write private key to {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(path, perms)
            .map_err(|e| anyhow!("chmod 0600 {}: {}", path.display(), e))?;
    }
    Ok(())
}

pub fn write_public_key_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).ok();
        }
    }
    fs::write(path, contents.as_bytes())
        .map_err(|e| anyhow!("write public key to {}: {}", path.display(), e))?;
    Ok(())
}

pub fn read_hybrid_pub_file(path: &Path) -> Result<HybridRecipientPublicKey> {
    let s = fs::read_to_string(path)
        .map_err(|e| anyhow!("read {}: {}", path.display(), e))?;
    decode_hybrid_pub(&s)
}

pub fn read_hybrid_priv_file(path: &Path) -> Result<HybridIdentity> {
    let s = fs::read_to_string(path)
        .map_err(|e| anyhow!("read {}: {}", path.display(), e))?;
    decode_hybrid_priv(&s)
}

pub fn read_mldsa_pub_file(path: &Path) -> Result<ArchiveVerifyingKey> {
    let s = fs::read_to_string(path)
        .map_err(|e| anyhow!("read {}: {}", path.display(), e))?;
    decode_mldsa_pub(&s)
}

pub fn read_mldsa_priv_file(path: &Path) -> Result<SigningIdentity> {
    let s = fs::read_to_string(path)
        .map_err(|e| anyhow!("read {}: {}", path.display(), e))?;
    decode_mldsa_priv(&s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pqc::kem::generate_hybrid_keypair;
    use crate::pqc::sig::generate_signing_keypair;

    #[test]
    fn hybrid_pub_pem_roundtrip() {
        let (_id, pk) = generate_hybrid_keypair();
        let s = encode_hybrid_pub(&pk);
        let decoded = decode_hybrid_pub(&s).expect("decode");
        assert_eq!(decoded.ml_kem_ek, pk.ml_kem_ek);
        assert_eq!(decoded.x25519_pub, pk.x25519_pub);
    }

    #[test]
    fn hybrid_priv_pem_roundtrip() {
        let (id, _pk) = generate_hybrid_keypair();
        let s = encode_hybrid_priv(&id);
        let decoded = decode_hybrid_priv(&s).expect("decode");
        assert_eq!(decoded.ml_kem_dk, id.ml_kem_dk);
        assert_eq!(decoded.x25519_priv, id.x25519_priv);
    }

    #[test]
    fn mldsa_pub_pem_roundtrip() {
        let (_id, vk) = generate_signing_keypair();
        let s = encode_mldsa_pub(&vk);
        let decoded = decode_mldsa_pub(&s).expect("decode");
        assert_eq!(decoded.bytes, vk.bytes);
    }

    #[test]
    fn mldsa_priv_pem_roundtrip() {
        let (id, _vk) = generate_signing_keypair();
        let s = encode_mldsa_priv(&id);
        let decoded = decode_mldsa_priv(&s).expect("decode");
        assert_eq!(decoded.bytes, id.bytes);
    }

    #[test]
    fn hybrid_pub_decode_rejects_wrong_label() {
        let (_id, pk) = generate_hybrid_keypair();
        let s = encode_hybrid_pub(&pk);
        assert!(decode_mldsa_pub(&s).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn private_key_file_has_0600_perms() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::NamedTempFile::new().expect("tempfile");
        let (id, _pk) = generate_hybrid_keypair();
        let s = encode_hybrid_priv(&id);
        write_private_key_file(tmp.path(), &s).expect("write");
        let meta = std::fs::metadata(tmp.path()).expect("stat");
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "private key file must be 0600, got {:o}", mode);
    }
}
