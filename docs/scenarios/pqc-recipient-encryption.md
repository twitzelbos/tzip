# Post-quantum recipient encryption: a shared archive three people edit

Three researchers — Alice, Bob, Carol — share a corpus of working
papers they each need to read and occasionally edit. They want
confidentiality against a future quantum-capable adversary (the
"harvest-now, decrypt-later" threat model), **and** they want each
recipient to decrypt independently without a shared password to
rotate. They also want to keep editing the archive without
plaintext ever touching a disk outside the mount.

## Why PQ for recipient encryption

Classical password archives are symmetric and PQ-safe on their own
(Grover only halves the effective key length). The weak spot is
**key distribution**: either you ship a password out-of-band
(painful rotation, everyone shares the secret) or you use a
public-key KEM (ECDH / RSA — classical, broken by a CRQC). Hybrid
KEMs fix distribution without giving up PQ safety.

`tzip` wraps a fresh content-encryption key (CEK) for each
recipient using **ML-KEM-768 (FIPS 203) + X25519** combined via
HKDF-SHA256. The body is AES-256-GCM (PQ-safe symmetric); the key
wrap is PQ-safe (lattice KEM) AND classical-safe (X25519) in the
same envelope — compromise either algorithm and the other still
holds.

## Without tzip

```sh
# Shared password: everyone knows it, rotation re-encrypts the whole archive.
zip -e -P hunter2 docs.zip ./papers

# Per-recipient GPG tarball: three ciphertexts, three uploads, three
# invalidations when a paper changes; classical crypto only.
for r in alice bob carol; do
  tar czf - ./papers | gpg --encrypt --recipient $r > docs.$r.tgz
done
```

Neither scales: password-based has no multi-recipient story;
GPG-per-recipient is classical-only and forces "download, decrypt,
edit, re-encrypt, re-upload" on every change — plaintext lives on
every laptop.

## With tzip

### One-time: each researcher generates a hybrid keypair

```sh
tzip keygen --pq-hybrid alice.pub alice.priv
tzip keygen --pq-hybrid bob.pub   bob.priv
tzip keygen --pq-hybrid carol.pub carol.priv
```

Public keys are small PEM files, shareable over any channel.
Private keys are written mode `0600`; keep them like any Ed25519
SSH key.

### Create an encrypted archive for all three

```sh
tzip create docs.zip ./papers \
  --recipient alice.pub \
  --recipient bob.pub \
  --recipient carol.pub
```

Each entry gets a fresh random CEK. The CEK is wrapped once per
recipient via hybrid KEM and stored in the entry's local file
header under extra ID `0x7A69` (`TZIP_PQ_WRAP_EXTRA_ID`). The
compressed body is replaced by `AES-256-GCM(CEK, Deflate(body))`
on method `65532` (`METHOD_TZIP_PQC_AES_GCM`). Signatures
(`.tzip/sig.v1` from the [release-signing scenario](pqc-release-signing.md))
compose on top.

### Read as any recipient — just their private key

```sh
# Alice on her laptop:
tzip cat docs.zip papers/kyber-notes.md --identity ./alice.priv

# Bob on a different machine, extracting the whole archive:
tzip x docs.zip --identity ./bob.priv -o ./papers.plain

# Carol grepping across the corpus without extracting:
tzip grep docs.zip "lattice" --identity ./carol.priv
```

No keyring daemon, no shared password, no sidecar. Each identity
is tried against every recipient slot on each entry until one
decapsulates successfully — present the wrong key and the entry
stays opaque.

### Store the pubkeys in the system keyring (one-time per laptop)

For **editing** (next section), the mount needs access to all
recipient public keys so it can re-wrap edited entries for the
same set of people. Rather than passing `--recipient alice.pub
--recipient bob.pub --recipient carol.pub` on every mount
invocation, each person imports the pubkeys into their system
keyring once:

```sh
tzip keyring import alice.pub
tzip keyring import bob.pub
tzip keyring import carol.pub
```

The keyring entry is keyed by the pubkey's 16-byte fingerprint
(SHA-256 truncation of the hybrid key material). Backends shipped
today:

| Platform | Backend |
|---|---|
| macOS | Keychain (`com.tzip.pqc.pubkey` service) |
| Linux | Secret Service (`gnome-keyring`, KDE Wallet) via D-Bus |
| Headless / CI (no keyring daemon) | fall back to `--recipient PUB.pem` on the CLI |

Audit what's stored by probing specific pubkey files:

```sh
tzip keyring list alice.pub bob.pub carol.pub
# a3f1…c902  alice.pub  stored
# 8d47…1b08  bob.pub    stored
# 2e9a…4f5d  carol.pub  stored
```

(`tzip keyring list` does **not** enumerate — the `keyring` crate
doesn't expose cross-platform listing. Supply the pubkeys you're
probing.)

### Edit via a writable mount, per-entry preservation

Now any of the three can mount the archive writable and edit in
place:

```sh
tzip mount docs.zip /mnt/docs --write --identity ./bob.priv

# Edit as usual — your editor sees a real filesystem:
vim /mnt/docs/papers/kyber-notes.md
```

On commit (unmount), each dirty entry is re-wrapped **for its
original recipient set**, resolved via the keyring. The mount
prints what it did on startup:

```
tzip mount: --write --identity resolved 3 recipient pubkey(s) for
per-entry preservation (dirty entries re-wrap for their original
recipient set; new files use mount-level --recipient set)
```

Unchanged entries pass through verbatim at their original LFH
offsets — carried bytes are never re-encrypted. Only touched
entries flow through the encoder.

Re-read as any of the three recipients and the edit is visible
with the same identity-key setup as before.

#### Brand-new files added via the mount

New files (not edits of existing entries) have no original wrap
to preserve. Pass `--recipient` at mount time to set their wrap:

```sh
tzip mount docs.zip /mnt/docs --write --identity ./bob.priv \
  --recipient alice.pub --recipient bob.pub --recipient carol.pub
```

The mount-level `--recipient` set covers brand-new files; edited
pre-existing entries still use their per-entry preserved set.

### Dropping a recipient when someone leaves

Carol leaves the project. The team wants Carol's key removed from
any entry edited going forward (unchanged entries still have her
wrap — rewrapping the whole archive is a separate `tzip u`
operation). The `--allow-recipient-narrowing` opt-in acknowledges
the narrowing and lets commit proceed with the resolved subset:

```sh
tzip mount docs.zip /mnt/docs --write --identity ./bob.priv \
  --recipient alice.pub --recipient bob.pub \
  --allow-recipient-narrowing

# Edits land re-wrapped for {alice, bob}; Carol's fingerprint on
# edited entries is dropped. Mount prints an unresolved-fingerprint
# count and the first dropped fingerprint prefix so the operator
# sees exactly what narrowed.
```

Without `--allow-recipient-narrowing` the mount bails at open
time, naming the first unresolved fingerprint. This is the guard
rail against accidental narrowing — crypto is loud by default.

### Migrating v1 archives to v2

Archives produced during the brief window between recipient encryption
landing in PR [#237](https://github.com/twitzelbos/tzip/pull/237)
and per-entry preservation landing in PR [#243](https://github.com/twitzelbos/tzip/pull/243)
use a v1 wrap format that predates per-recipient fingerprints.
Writable mounts on these archives bail at open with:

```
tzip mount --write --identity on archive containing v1-format PQC wraps:
fingerprint metadata is missing on N entries ...
```

`tzip u --rewrap` migrates such archives in place. Body ciphertext is
preserved — no decrypt / recompress / re-encrypt — so even gigabyte
corpora rewrap in seconds:

```sh
tzip u docs.zip --rewrap \
  --identity ./bob.priv \
  --recipient alice.pub --recipient bob.pub --recipient carol.pub
# tzip u --rewrap: migrated 1200 v1→v2, carried 0, dropped 3 .tzip/* sentinel(s)
```

Behaviour:

- **Body ciphertext untouched.** The CEK is decapsulated from the v1
  wrap using your `--identity`, then re-wrapped under the supplied
  `--recipient` set with v2 framing. Same CEK + same body nonce means
  the archive's existing AES-GCM ciphertext still decrypts.
- **Signature is dropped.** If the archive carried a `.tzip/sig.v1`
  sentinel, rewrap invalidates it (wrap-extra bytes change, so the
  root hash shifts) and drops it with a stderr warning. Re-sign with
  `tzip sign --algo mldsa-65` after rewrapping if you need a signature.
- **`.tzip/*` sidecars drop too.** Index segments, `manifest.v2`,
  columnar sidecars reference entries by CDR position — new v2 wraps
  shift everything after the first rewrapped entry, so those caches go
  stale. Re-run your `tzip create --index-terms / --facet / --write-columnar`
  commands against the rewrapped archive if you depend on them.
- **Atomic.** Writes to `<archive>.tzip-rewrap-<pid>` then renames
  on success. A crash before the rename leaves the original intact.
- **Exit 2 on no-op.** An archive with zero v1 wraps (already v2, or
  non-PQC) exits code 2 with a specific message so scripts can treat
  it as "nothing to do" rather than an error.
- **Local only.** S3 / HTTP archives are refused up front — see
  [#254](https://github.com/twitzelbos/tzip/issues/254) for the remote
  rewrap plan. Workaround: download, rewrap locally, upload.

After rewrap the archive carries v2 fingerprints and the writable
mount flow above works without `--allow-recipient-narrowing`.

## Scale numbers

| Metric | GPG-per-recipient | tzip hybrid |
|---|---|---|
| Ciphertexts on disk for 3 recipients | 3 | 1 archive |
| PQ-safe key wrap | no (RSA / ECC) | yes (ML-KEM-768 + X25519 hybrid) |
| Edit one entry | re-encrypt whole archive | writable mount, one entry re-wrapped |
| Wrap overhead per recipient per entry | n/a | ~1,240 B (KEM ciphertext + X25519 + fingerprint) |

For a 3-person corpus of 10,000 small papers the wrap overhead is
~37 MB — negligible against body volume, and uniform so one 10 GB
entry costs ~3.7 KB total.

## Reader compatibility

Encrypted bodies use reserved compression method `65532`
(`METHOD_TZIP_PQC_AES_GCM`). Non-tzip readers (`unzip -l`, 7-Zip,
Finder, `python -m zipfile`) list entries correctly but refuse
extraction with "unknown method" — the extra fields and sentinels
are additive so nothing crashes on them. Mix encrypted and
unencrypted entries in one archive; the encoder skips the wrap
for entries where no `--recipient` applies.

## Features at work

- `src/zip/pqc/kem.rs` — hybrid KEM (ML-KEM-768 + X25519 → HKDF-SHA256 → AES-256-GCM); recipient fingerprinting
- `src/zip/pqc/keys.rs` — PEM I/O for hybrid pub + priv key files; private keys written `0600`
- `src/cmd/keygen.rs` — `tzip keygen --pq-hybrid` + `tzip keyring import` / `list`
- `src/mount/pqc_keyring.rs` — system-keyring backend via the `keyring` crate; `resolve_recipients` enforces the narrowing guardrail
- `src/mount/fuse3.rs` — mount-time fingerprint probe; bails before mount succeeds if any required pubkey is unresolved and `--allow-recipient-narrowing` is off
- `src/mount/vfs.rs::commit_options` — per-entry `pqc_recipient_overrides` map threaded into commit
- `src/update/local.rs::encode_items_into_writer` — override-aware encoder; falls back to `opts.recipients` for brand-new files
- `src/update/rewrap.rs` — `tzip u --rewrap` body-preserving v1 → v2 migration ([#252](https://github.com/twitzelbos/tzip/issues/252))
- Wire format: method `65532` body, extra `0x7A69` wrap (v2 carries recipient fingerprints; v1 is read-only compat — rewrap to v2 with `tzip u --rewrap`)

## Caveats

- **macOS writable PQC mount (FSKit)** is deferred — `--identity`
  with FSKit bails today. Use Linux/FUSE3 for writable PQC
  mounts, or `tzip x --identity` + repack on macOS.
- **Headless environments** (CI, container builds) usually lack
  a keyring daemon; the `keyring` crate returns `None` and the
  mount falls back to `--recipient PUB.pem` on the CLI.
- **v1-format archives** predate recipient fingerprints in the
  wrap extra. Writable mounts bail at open unless you pass
  `--allow-recipient-narrowing`, or run `tzip u --rewrap` first to
  migrate (see the section above).
- **Adding a recipient to every existing entry** is exactly what
  `tzip u --rewrap` does — rerun with the expanded `--recipient`
  list and every v1 entry lands wrapped for the new set. For v2
  archives the mount-based editing path narrows each entry as it's
  touched; a full-archive add-a-recipient pass on a v2 archive is
  a planned follow-up.
- **Private key custody**. Treat hybrid private keys like any
  Ed25519 SSH key: `0600`, password manager, or hardware wallet
  once HSM support lands.

## Related

- [Post-quantum release signing](pqc-release-signing.md) — the signing side; combine both for an archive that's confidential AND signed
- [Writable mount editing](writable-mount-crash-safe.md) — Phase-3 journal + crash semantics apply equally to PQC-wrapped entries
- Issues [#238](https://github.com/twitzelbos/tzip/issues/238), [#242](https://github.com/twitzelbos/tzip/issues/242), PRs [#240](https://github.com/twitzelbos/tzip/pull/240), [#243](https://github.com/twitzelbos/tzip/pull/243), [#247](https://github.com/twitzelbos/tzip/pull/247)
