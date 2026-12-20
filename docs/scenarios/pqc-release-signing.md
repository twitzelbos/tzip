# Post-quantum release signing: ML-DSA archives today

An OSS project ships release artifacts as ZIP archives. Three
co-maintainers co-sign each release so no single compromised laptop
can push a bad binary. Today they use `gpg --detach-sign` with
Ed25519 identities. They want to add a **post-quantum** signature
layer now — not in 2028, when the "harvest-now, decrypt-later"
window closes on classical signatures — without throwing out their
existing release process.

## Why PQ for signatures, not just encryption

NIST's standardization clock for classical signatures runs out
around 2030; Mosca's inequality already puts the migration deadline
inside most archive-retention windows. **Signatures on long-lived
release artifacts are the most urgent PQ-vulnerable case** —
unlike ephemeral TLS keys, a signed release from 2026 still has
to verify in 2036 even if a CRQC has arrived by then.

The AES-256 body encryption tzip already ships with (symmetric
AE-2) is considered PQ-safe — Grover's algorithm only halves the
effective key length to 128 bits. The gap was signatures and
public-key-recipient encryption. Both are now shipped: #234 phase 1
closed signatures; #234 phase 2 adds recipient encryption via
ML-KEM-768 + X25519 → HKDF → AES-256-GCM (see the "Recipient
encryption" section of the README for the CLI flags).

## Without tzip

```sh
# Classical: detached Ed25519 signatures per maintainer
gpg --detach-sign --armor -u alice@example.org release-v1.2.0.zip
gpg --detach-sign --armor -u bob@example.org   release-v1.2.0.zip
gpg --detach-sign --armor -u carol@example.org release-v1.2.0.zip

# Ship 4 files: archive + 3 .sig files
# Consumer verifies with each maintainer's public key
```

- Classical-only. If a CRQC lands before an auditor opens the
  archive, every past signature loses non-repudiation.
- Three sidecar files to host, mirror, and keep in sync. CDN
  caching invalidates them independently from the archive.
- No standardized way to add a PQ signature alongside without
  changing the artifact format.

## With tzip

`tzip sign` stores one ML-DSA-65 signature per maintainer inside
the archive itself, at a well-known sentinel entry (`.tzip/sig.v1`).
The archive remains a valid ZIP — `unzip -l` still works for every
consumer; signature verification is additive.

```sh
# One-time setup: each maintainer generates an ML-DSA-65 keypair
tzip keygen --sign ml-dsa ./alice.pub ./alice.key
tzip keygen --sign ml-dsa ./bob.pub   ./bob.key
tzip keygen --sign ml-dsa ./carol.pub ./carol.key

# Per release: each maintainer appends their signature to the shared
# `.tzip/sig.v1` sentinel. Order doesn't matter; the sign path is
# truncate-then-append — LFHs + bodies at their original offsets,
# only the CDR + EOCD is re-serialised + the fresh sentinel appended.
tzip sign release-v1.2.0.zip --identity ./alice.key
tzip sign release-v1.2.0.zip --identity ./bob.key
tzip sign release-v1.2.0.zip --identity ./carol.key

# One archive. Ship it.
```

### Consumer side

```sh
# Fetch the maintainers' public keys (same channel you'd use for GPG
# today — a well-known URL, a keyserver, a repo-root `.maintainers/`
# directory).
curl -sO https://example.org/release-keys/alice.pub
curl -sO https://example.org/release-keys/bob.pub
curl -sO https://example.org/release-keys/carol.pub

# Verify: passes when `.tzip/sig.v1` carries at least one signature
# that validates under any supplied public key.
tzip verify release-v1.2.0.zip \
  --signer alice.pub --signer bob.pub --signer carol.pub

# Exit 0 = archive content matches a signature from any listed
# maintainer AND the v2 manifest is consistent (both gates hold).
```

### What's inside `.tzip/sig.v1`

A small JSON payload at a sentinel entry:

```json
{
  "version": 1,
  "algorithm": "ml-dsa-65",
  "root_hash": "<hex sha256 over sorted (entry name, crc32, uncomp_size) + CDR offset+size>",
  "signatures": [
    { "signer_fingerprint": "<8-byte hex>", "signature": "<base64>" },
    { "signer_fingerprint": "<8-byte hex>", "signature": "<base64>" },
    { "signer_fingerprint": "<8-byte hex>", "signature": "<base64>" }
  ]
}
```

The root hash covers the archive's logical content (entries + CDR
layout), not the compressed bytes. That means re-compression at a
different `-x` level — or round-tripping through `tzip u` — doesn't
invalidate the signature as long as every entry's `(name, crc32,
uncomp_size)` and CDR position stays put. Mutating one entry's
content fails verification.

## Scale numbers

| Item | Classical (GPG Ed25519) | PQ (ML-DSA-65 via tzip) |
|---|---|---|
| Signature size per signer | 64 B | 3,309 B |
| 3-signer overhead per release | 192 B (3 × .sig files) | ~10 KB (one JSON sentinel in the archive) |
| Artifacts to ship | archive + 3 sidecars | **1** archive |
| Consumer round trips to verify | 4 (archive + 3 sigs) | **1** (Range GET if remote) |
| Verify time (per signer, modern CPU) | ~40 µs | ~60 µs |
| PQ-safe against a future CRQC | no | yes |

Signature growth from ~192 B to ~10 KB is real but negligible for
release artifacts measured in MB-to-GB. The sentinel JSON is also
compressible (base64 + repeated fingerprint strings), so a Deflate
or Zstd wrapper on the sentinel entry cuts it further.

## Reader compatibility

`.tzip/sig.v1` is a regular ZIP entry under the `.tzip/` sentinel
prefix tzip already uses for every other sidecar (`columnar.v1`,
`terms.v1`, `pdf-pages.v1`, etc.). Behaviour across tools:

| Reader | Behaviour |
|---|---|
| `tzip verify --signer` | Validates ML-DSA-65 signatures |
| `tzip ls` / `tzip cat` / `tzip x` | Transparent — lists `.tzip/sig.v1` as any other entry, extracts fine |
| `unzip -l` / 7-Zip / macOS Archive Utility | Lists everything correctly, extracts the sentinel as a regular JSON file (consumers can ignore it) |
| Non-PQ-aware signature verifiers | Ignore it; no error |

The archive is spec-conformant. PQ-unaware consumers get the same
archive they would have gotten without signing; PQ-aware consumers
get verification.

## Running alongside GPG during migration

Signing with tzip doesn't remove the ability to also GPG-sign the
archive. A dual-signed release:

```sh
# tzip signs inside the archive
tzip sign release-v1.2.0.zip --identity ./alice.key

# GPG signs the whole archive from outside
gpg --detach-sign --armor -u alice@example.org release-v1.2.0.zip

# Ship release-v1.2.0.zip + release-v1.2.0.zip.asc
```

Consumers on a classical-only workflow keep verifying via GPG;
consumers who've started adopting PQ verify via `tzip verify
--signer` and get a stronger guarantee. No fork in the release
process; no "PQ release" / "legacy release" split.

## Features at work

- `src/zip/pqc/sig.rs` — ML-DSA-65 (FIPS 204) sign + verify via the
  pure-Rust `ml-dsa` crate (#234)
- `src/zip/pqc/keys.rs` — PEM key file I/O; private keys written 0600
  on Unix
- `src/cmd/keygen.rs` — `tzip keygen --sign ml-dsa <pub> <priv>`
- `src/cmd/sign.rs` — truncate-then-append CDR rewrite; existing
  LFHs + bodies stay in place at their original offsets
- `src/cmd/verify.rs` — `--signer` (repeatable) extends the
  existing v2-manifest verify path; both must pass for exit 0

## Caveats

- **Private key custody**. ML-DSA-65 private keys are 32-byte
  seeds; keep them like any Ed25519 key. 0600 on disk, in a
  password manager, or ideally in a hardware wallet once HSM
  support lands (follow-up to #234).
- **Signing a non-tzip-created archive**. `tzip sign` works on any
  valid ZIP — it only appends the sentinel. But if you then
  re-pack the archive with a tool that drops sentinel entries, the
  signature is lost. Easiest path: stay in the tzip toolchain for
  the signing-side artifact flow.
- **Recipient encryption is now shipped too**, including writable
  PQC mounts on Linux/FUSE3. The create / read paths
  (`tzip create --recipient`, `tzip cat|x|grep --identity`)
  shipped first (#234 phase 2); writable mount landed via #240
  (mount-time `--recipient` re-wrap, closes #238) and #243
  (per-entry recipient preservation via wire-format v2 + system
  keyring, closes #242 — `tzip keyring import` to store recipient
  pubkeys in macOS Keychain / Linux Secret Service, then
  `tzip mount --write --identity` resolves each entry's wrap
  fingerprints against the keyring). macOS FSKit mount with
  `--identity` is still deferred; use Linux/FUSE3 for writable PQC
  mounts, or `tzip x --identity` on macOS.
- **Algorithm choice**. `ml-dsa` (FIPS 204) is the only signing
  algorithm in v1. `slh-dsa` (FIPS 205 — hash-based, most
  conservative security assumption) will land behind a feature
  flag; use it if your threat model dismisses lattice assumptions.

## Related

- [OSS release distribution at zero egress cost](tailscale-funnel-oss-release.md) — the hosting side; stack with this for a complete release flow
- [Writable mount editing](writable-mount-crash-safe.md) — sign-then-edit-then-resign works through the same `.tzip/sig.v1` merge path
- Issue [#234](https://github.com/twitzelbos/tzip/issues/234), PR [#235](https://github.com/twitzelbos/tzip/pull/235)
