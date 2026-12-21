//! #242 writable-PQC-mount recipient resolver: maps the fingerprint
//! set extracted from a mounted archive's wrap extras to concrete
//! hybrid recipient public keys, drawing from two sources:
//!
//!   1. **Explicit `--recipient PUB.pem` files** on the CLI. These win
//!      when a fingerprint matches both a file and a keyring entry.
//!   2. **System keyring** (`keyring` crate). On macOS this is the
//!      user's login Keychain; on Linux the Secret Service daemon
//!      (gnome-keyring / KDE Wallet); on Windows the Credential
//!      Manager. Headless CI runners typically lack a daemon — the
//!      lookup returns `NoEntry` and the resolver falls through to
//!      the `--recipient` path.
//!
//! The resolver returns a `HashMap<fingerprint → pubkey>` on success.
//! Unresolved fingerprints become an error naming the first missing
//! fingerprint's hex prefix, with a hint about both remediations.
//!
//! [`tzip_keyring`] is the lower-level import/list surface used by
//! the `tzip keyring` subcommand.

use anyhow::{anyhow, Context, Result};
use std::collections::{HashMap, HashSet};

use crate::pqc::HybridRecipientPublicKey;

/// Keyring service name under which `tzip` stores recipient pubkeys.
/// The account is the lowercase hex-encoded 16-byte fingerprint.
pub(crate) const KEYRING_SERVICE: &str = "com.tzip.pqc.pubkey";

/// Convert a 16-byte fingerprint to the 32-char lowercase hex string
/// used as the keyring account. Stable across platforms.
pub(crate) fn fingerprint_hex(fp: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in fp {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// Store `pubkey` in the system keyring under its own fingerprint.
/// Overwrites any existing entry at the same fingerprint (same pubkey
/// bytes, so the overwrite is a no-op in content).
pub fn keyring_import(pubkey: &HybridRecipientPublicKey) -> Result<[u8; 16]> {
    let fp = pubkey.fingerprint();
    let hex = fingerprint_hex(&fp);
    let entry = keyring::Entry::new(KEYRING_SERVICE, &hex)
        .with_context(|| format!("construct keyring entry for {}", hex))?;
    let encoded = crate::pqc::encode_hybrid_pub(pubkey);
    entry
        .set_password(&encoded)
        .with_context(|| format!("store pubkey {} in system keyring", hex))?;
    Ok(fp)
}

/// List fingerprint → stored pubkey for all tzip pqc entries in the
/// system keyring. The `keyring` crate's `3.x` API doesn't expose a
/// list operation on all platforms, so this takes an explicit list
/// of candidate fingerprints and returns which ones are present.
/// Used by `tzip keyring list` when the operator provides archives
/// to inspect against.
#[allow(dead_code)]
pub fn keyring_lookup_many(
    fingerprints: &[[u8; 16]],
) -> HashMap<[u8; 16], HybridRecipientPublicKey> {
    let mut out = HashMap::new();
    for fp in fingerprints {
        if let Some(pk) = keyring_lookup_one(fp) {
            out.insert(*fp, pk);
        }
    }
    out
}

/// Look up one fingerprint in the system keyring. Returns `None` on
/// any error path (no daemon, no entry, decode failure) — the
/// caller decides whether unresolved is fatal.
pub(crate) fn keyring_lookup_one(fp: &[u8; 16]) -> Option<HybridRecipientPublicKey> {
    let hex = fingerprint_hex(fp);
    let entry = keyring::Entry::new(KEYRING_SERVICE, &hex).ok()?;
    let pem = entry.get_password().ok()?;
    let pk = crate::pqc::decode_hybrid_pub(&pem).ok()?;
    if pk.fingerprint() == *fp {
        Some(pk)
    } else {
        None
    }
}

/// Resolve every required fingerprint by first checking supplied
/// `--recipient` files (by fingerprint match) and then falling back
/// to the system keyring. Returns the full map on success, or an
/// error naming the first unresolved fingerprint.
///
/// `allow_narrowing` opts into #240 semantics when the resolution
/// is incomplete: unresolved fingerprints are simply dropped and
/// the commit path will use the mount-level `--recipient` set for
/// those entries (recipient narrowing, logged by the mount
/// adapter). When `false` (default), any unresolved fingerprint is
/// a hard error.
// Linux-only `fuse3` adapter is the sole non-test caller; on other
// targets this function is reachable only from its own tests.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn resolve_recipients(
    required: &HashSet<[u8; 16]>,
    recipient_files: &[std::path::PathBuf],
    allow_narrowing: bool,
) -> Result<HashMap<[u8; 16], HybridRecipientPublicKey>> {
    let mut out = HashMap::new();

    // Load every --recipient and index by fingerprint.
    for p in recipient_files {
        let pk = crate::pqc::read_hybrid_pub_file(p)
            .with_context(|| format!("load --recipient key {}", p.display()))?;
        out.insert(pk.fingerprint(), pk);
    }

    // For required fingerprints not satisfied by files, try the keyring.
    let mut unresolved: Vec<[u8; 16]> = Vec::new();
    for fp in required {
        if out.contains_key(fp) {
            continue;
        }
        if let Some(pk) = keyring_lookup_one(fp) {
            out.insert(*fp, pk);
            continue;
        }
        unresolved.push(*fp);
    }

    if !unresolved.is_empty() && !allow_narrowing {
        let first = fingerprint_hex(&unresolved[0]);
        let n = unresolved.len();
        return Err(anyhow!(
            "tzip mount --identity --write: {} recipient pubkey(s) could not be \
             resolved for existing PQC-wrapped entries (first unresolved: {}…). \
             Supply the missing key(s) via `--recipient PUB.pem` or import them \
             into the system keyring with `tzip keyring import PUB.pem`, or pass \
             --allow-recipient-narrowing to fall back to the mount-level \
             recipient set (narrows per-entry access on commit).",
            n,
            &first[..16],
        ));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_hex_is_32_lowercase_chars() {
        let fp = [0xDEu8, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(fingerprint_hex(&fp), "deadbeef000000000000000000000000");
    }

    #[test]
    fn resolve_from_files_covers_all() {
        use crate::pqc::generate_hybrid_keypair;
        let (_, pk_a) = generate_hybrid_keypair();
        let (_, pk_b) = generate_hybrid_keypair();

        let tmp = tempfile::tempdir().unwrap();
        let a_path = tmp.path().join("a.pub");
        let b_path = tmp.path().join("b.pub");
        std::fs::write(&a_path, crate::pqc::encode_hybrid_pub(&pk_a)).unwrap();
        std::fs::write(&b_path, crate::pqc::encode_hybrid_pub(&pk_b)).unwrap();

        let required: HashSet<[u8; 16]> =
            [pk_a.fingerprint(), pk_b.fingerprint()].into_iter().collect();
        let got = match resolve_recipients(&required, &[a_path, b_path], false) {
            Ok(m) => m,
            Err(e) => panic!("resolve_recipients failed: {}", e),
        };
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn resolve_without_file_or_keyring_bails_by_default() {
        use crate::pqc::generate_hybrid_keypair;
        let (_, pk) = generate_hybrid_keypair();
        let required: HashSet<[u8; 16]> = [pk.fingerprint()].into_iter().collect();
        let err = match resolve_recipients(&required, &[], false) {
            Ok(_) => panic!("expected bail"),
            Err(e) => e,
        };
        let msg = format!("{}", err);
        assert!(msg.contains("could not be resolved"), "unexpected err: {}", msg);
        assert!(msg.contains("--allow-recipient-narrowing"));
    }

    #[test]
    fn resolve_allow_narrowing_drops_unresolved() {
        use crate::pqc::generate_hybrid_keypair;
        let (_, pk) = generate_hybrid_keypair();
        let required: HashSet<[u8; 16]> = [pk.fingerprint()].into_iter().collect();
        let got = match resolve_recipients(&required, &[], true) {
            Ok(m) => m,
            Err(e) => panic!("resolve_recipients should have succeeded: {}", e),
        };
        // May or may not be empty depending on whether an unrelated
        // keyring entry happens to live at this random fingerprint;
        // the required pk itself is NEVER imported so it stays out.
        assert!(!got.contains_key(&pk.fingerprint()));
    }
}
