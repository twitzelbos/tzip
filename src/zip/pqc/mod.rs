//! Post-quantum cryptography primitives for tzip (#234).
//!
//! Two independent features live here:
//!
//! 1. **Hybrid recipient encryption** — [`kem`]. An archive entry is
//!    encrypted with AES-256-GCM under a fresh per-entry key. That
//!    key is wrapped for each recipient via a hybrid KEM composed
//!    from ML-KEM-768 (FIPS 203) + X25519 → HKDF-SHA256. Hybrid so
//!    an attacker must break BOTH the post-quantum KEM AND the
//!    classical ECDH to recover the body.
//!
//! 2. **Archive signing** — [`sig`]. ML-DSA-65 (FIPS 204) signatures
//!    over an archive "root hash" (SHA-256 of the sorted entry
//!    manifest + CDR extents). Stored as a `.tzip/sig.v1` sentinel
//!    entry supporting multi-signer archives.
//!
//! Both features use pure-RustCrypto primitives — no FFI, no
//! C build dependency. Keys live on disk in a PEM-ish framing
//! (see [`keys`]).
//!
//! ## Why hand-compose the hybrid KEM instead of using X-Wing?
//!
//! The IRTF draft `draft-connolly-cfrg-xwing-kem` (currently at -11)
//! is still moving. Pinning the wire format to a pre-RFC draft
//! would force an archive-breaking change when the RFC finalizes.
//! Composing ML-KEM + X25519 → HKDF ourselves keeps the wire format
//! independent of that draft's evolution; we can migrate to X-Wing
//! in a `TZIP_PQ_WRAP_V2` once the RFC is final.

pub mod kem;
pub mod keys;
pub mod sig;
pub mod wrap;
