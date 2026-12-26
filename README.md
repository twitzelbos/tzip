# tzip

A parallel ZIP/7z packer written in Rust that doubles as a **queryable,
append-safe archive-as-database**. Designed for three things at once:

1. **Unspeakably insane throughput on modern CPUs** — libdeflater, hardware
   AES-256 and SHA-1, per-file rayon parallelism, parallel-block DEFLATE
   for single large files, zero-copy mmap, buffer pools, single-alloc AES
   envelope.
2. **Friendly to external drives** — a small, tunable reader pool (default 2
   threads) so USB and network-mounted filesystems don't get seek-stormed;
   optional macOS-specific fast paths (`getattrlistbulk`, `openat`,
   `F_RDADVISE`, `dispatch_io_read`) that reduce syscall count and metadata
   pressure on APFS.
3. **An Elastic-class query stack baked into the archive** — optional
   in-archive indices (names/terms/facets/columnar-Parquet sidecar) turn
   `tzip grep`, `tzip aggregate`, `tzip query --sql`, and `tzip jq` into
   sub-second operations on cold S3 archives. Append-safe segments
   (`.tzip/*.segN`) keep the indices fresh without full rebuilds. See
   [the archive is the database](#the-archive-is-the-database) below for
   the one-paragraph pitch.

Targets `p7zip a -tzip -mx=9 -mem=AES256` as its wire-format baseline —
archives are readable by 7-Zip, Keka, WinZip, PeaZip, iZip, and (for the
non-encrypted subset) `unzip`/macOS Archive Utility/Windows Explorer.

- Written in Rust (edition 2021)
- Single static binary, `cargo build --release`
- BSD-3-Clause

---

## Table of contents

- [Installation](#installation)
- [Quick start](#quick-start)
- [The archive is the database](#the-archive-is-the-database)
- [CLI reference](#cli-reference)
- [Compression methods](#compression-methods)
- [AES-256 encryption](#aes-256-encryption)
- [`.7z` solid archives](#7z-solid-archives)
- [Update mode](#update-mode)
- [Reading archives](#reading-archives)
- [Reading remote archives (HTTP / S3)](#reading-remote-archives-http--s3)
- [Serving an archive over HTTP (`tzip serve`)](#serving-an-archive-over-http-tzip-serve)
- [Searching across many archives (`tzip grep`)](#searching-across-many-archives-tzip-grep)
- [Aggregations over facet indices (`tzip aggregate`)](#aggregations-over-facet-indices-tzip-aggregate)
- [Streamed JSON filtering (`tzip jq`)](#streamed-json-filtering-tzip-jq)
- [SQL via the DuckDB CLI (`tzip query`)](#sql-via-the-duckdb-cli-tzip-query)
- [Finding entries across archives (`tzip find`)](#finding-entries-across-archives-tzip-find)
- [Diffing archives (`tzip diff`)](#diffing-archives-tzip-diff)
- [Checking an archive (`tzip verify`)](#checking-an-archive-tzip-verify)
- [PDF pipeline (`tzip ingest`, `tzip pdf-search`)](#pdf-pipeline-tzip-ingest-tzip-pdf-search)
- [Running tzipd (`tzip daemon`)](#running-tzipd-tzip-daemon)
- [Post-quantum cryptography (`tzip keygen`, `tzip sign`)](#post-quantum-cryptography-tzip-keygen-tzip-sign)
- [Mounting archives as a filesystem (`tzip mount`)](#mounting-archives-as-a-filesystem-tzip-mount)
- [TUI mode](#tui-mode)
- [Benchmarks (`tzip bench`)](#benchmarks-tzip-bench)
- [Scenarios: where tzip changes the cost math](docs/scenarios/README.md)
- [Timestamps: what each entry carries + `tzip tail` semantics](docs/TIMESTAMPS.md)
- [Performance](#performance)
- [External-drive tuning](#external-drive-tuning)
- [macOS-specific fast paths](#macos-specific-fast-paths)
- [Linux-specific fast paths](#linux-specific-fast-paths)
- [APFS-on-USB](#apfs-on-usb)
- [Known limitations](#known-limitations)
- [Architecture](#architecture)
- [Building from source](#building-from-source)
- [Testing](#testing)
- [License](#license)

---

## Installation

### From source

Requires a recent stable Rust toolchain (1.75+).

```
git clone git@github.com:twitzelbos/tzip.git
cd tzip
cargo build --release
# Binary at ./target/release/tzip
```

The release profile uses `-C target-cpu=native` (see `.cargo/config.toml`),
so hardware AES/SHA/CRC32 dispatch is baked into the build. Rebuild when
moving between machine generations.

Optional Cargo features:

```
# Linux: io_uring deep-queue reader (--io-uring), kernel >= 5.6
cargo build --release --features io-uring

# macOS: raw APFS block reader (--raw-block)
cargo build --release --features raw-apfs
```

The Linux FIEMAP extent-order reader (`--raw-block`) needs no feature flag —
it's always compiled in on Linux.

### System requirements at runtime

- macOS 11+ (universal support for ARMv8 crypto + libdispatch + `getattrlistbulk`)
- Linux with kernel 4.14+ (SHA-NI/AES-NI at runtime via `cpufeatures`). The
  FIEMAP extent-order reader (`--raw-block`) works on ext4/xfs/btrfs/f2fs; the
  optional `--io-uring` reader needs kernel ≥ 5.6
- Windows 10+ (build with `cargo build --release` from a POSIX-emulated shell
  such as MSYS2 — the bulk_walker and dispatch_io modules are compiled out
  automatically)

---

## Quick start

tzip 0.2 uses subcommands (`create`, `u`, `ls`, `cat`, `x`). This is a
breaking change from 0.1; the old flat `tzip <archive> <paths>...` form
is gone.

```
# Create a plain .zip archive
tzip create out.zip path/to/source_tree

# With max DEFLATE and AES-256
tzip create out.zip src/ -m deflate -x 12 -p 'hunter2'

# Zstd for high ratio + speed
tzip create out.zip src/ -m zstd -x 19

# .7z solid LZMA2 with header encryption
tzip create out.7z src/ --solid -p 'hunter2'

# Deterministic byte-identical builds
tzip create out.zip src/ --sort

# Add a file to an existing archive without re-compressing anything else
tzip u out.zip extra_file.txt

# Remove entries by glob (triggers a byte-copy rebuild, atomic rename)
tzip u --delete '*.log' out.zip

# Reading side: list, stream one file, extract
tzip ls out.zip
tzip cat out.zip src/main.rs > main.rs
tzip x out.zip --to ./extracted
tzip cat out.zip secret.txt -p 'hunter2'
```

---

## The archive is the database

Optional in-archive indices turn a plain `.zip` into a cold-queryable,
append-safe analytics store — same file, no sidecar database, no cluster.
Indices are themselves ordinary ZIP entries (named `.tzip/*.v1`), so
other tools see them as plain-named entries and ignore them cleanly.

```bash
# Create logs.zip with every read-side index baked in
tzip create logs.zip logs/ -m deflate \
    --index-names                 \ # .tzip/names.v1    → O(1) name lookup
    --index-terms '*.json'        \ # .tzip/terms.v1    → sub-second `tzip grep`
    --facet '.status_code'        \ # .tzip/facets.v1/… → `tzip aggregate`
    --facet '.user'               \
    --write-columnar schema.json    # .tzip/columnar.v1.parquet → `tzip query --sql`

# Fast literal search (uses .tzip/terms.v1 to narrow candidate entries)
tzip grep 'OutOfMemoryError' logs.zip

# Facet aggregation — body-free, millisecond-scale
tzip aggregate --by status_code logs.zip

# Ad-hoc jq filter — compiled once, applied per entry
tzip jq -r 'select(.status_code == 500) | "\(.ts) \(.path)"' logs.zip

# SQL via the DuckDB CLI on the Parquet sidecar
tzip query -s "SELECT path, AVG(latency_ms) FROM tzip
               GROUP BY path ORDER BY 2 DESC LIMIT 10" logs.zip

# Horizontal shard fan-out — all four read verbs accept archive globs.
tzip grep 'OutOfMemoryError' s3://logs/shards/*.zip
tzip aggregate --by status_code s3://logs/shards/*.zip
tzip jq '.user' s3://logs/shards/*.zip
tzip query -s "SELECT status_code, COUNT(*) FROM tzip GROUP BY status_code" \
    s3://logs/shards/*.zip

# Append new data without rebuilding — every index grows a `.segN` segment
tzip u logs.zip new-logs/ --index-terms '*.json' --facet '.status_code' --write-columnar

# Client-side cache keeps repeated remote queries sub-20 ms
tzip query --cache-dir ~/.cache/tzip -s "SELECT ..." s3://logs/shards/*.zip
```

### Picking the right verb

| You want to… | Use | Needs |
|---|---|---|
| Know where a literal token appears | `tzip grep` | `--index-terms` (faster) |
| Count values of a structured field | `tzip aggregate` | `--facet` |
| Filter/reshape raw JSON | `tzip jq` | nothing (reads bodies) |
| Group, join, percentile, date-histogram | `tzip query --sql` | `--write-columnar` + `duckdb` on PATH |
| List / stream / extract files | `tzip ls` / `cat` / `x` | nothing |
| Find entries by name / size / mtime | `tzip find` | nothing |
| See the last N entries by add-order or mtime | `tzip tail` | nothing |

The [elastic-replacement scenarios doc](docs/scenarios/elastic-replacement.md)
walks through six real-world cases where this story replaces Elasticsearch,
ClickHouse, or Athena — with cost numbers and the exact commands.

---

## CLI reference

tzip 0.2 uses subcommands:

```
# Archive write side
tzip create    <ARCHIVE> <PATHS>...   # create a new archive
tzip u         <ARCHIVE> [PATHS]...   # update: add / replace / delete entries
tzip ingest    <ARCHIVE> <PATHS>...   # one-command PDF corpus archiving (metadata + full-text + preflate + dedup)

# Archive read side
tzip ls        <ARCHIVE>              # list entries
tzip cat       <ARCHIVE> <NAME>       # stream one entry to stdout
tzip x         <ARCHIVE> [NAMES]...   # extract (whole archive or selected names)
tzip find      <ARCHIVE>...           # list entries matching name / size / mtime (+ --duplicates)
tzip tail      <ARCHIVE>...           # last N entries by CDR position or mtime
tzip diff      <A> <B>                # CDR-level diff between two archives
tzip hash      <ARCHIVE>              # crc32 / md5 / sha256 of entries
tzip verify    <ARCHIVE>              # cross-check .tzip/manifest.v2.json against the real CDR

# Search / analytics (optional index entries)
tzip grep      PATTERN <ARCHIVE>...   # literal/regex search, uses .tzip/terms.v1; per-page pruning on PDF entries via .tzip/pdf-pages.v1
tzip aggregate --by FIELD <ARCHIVE>…  # count-by-value, uses .tzip/facets.v1/<field>
tzip jq        FILTER <ARCHIVE>…      # streamed JSON filter via jaq
tzip query     -s SQL <ARCHIVE>…      # DuckDB SQL on .tzip/columnar.v1.parquet
tzip pdf-search TERM <ARCHIVE>        # per-page PDF full-text index (.tzip/pdf-pages.v1); prints `file.pdf page N` per hit

# Post-quantum cryptography (#234, #242)
tzip keygen    --pq-hybrid <PUB> <PRIV>     # ML-KEM-768 + X25519 recipient keypair
tzip keygen    --sign ml-dsa <PUB> <PRIV>   # ML-DSA-65 signing keypair
tzip sign      <ARCHIVE> --identity <PRIV>  # append `.tzip/sig.v1` (repeatable --identity = multi-signer)
#   tzip verify <ARCHIVE> --signer <PUB>    (on the verify subcommand above)
tzip keyring   import <PUB>                 # store recipient pubkey in system keyring (macOS Keychain / Linux Secret Service) keyed by fingerprint
tzip keyring   list <PUB>...                # probe each pubkey: prints `<fingerprint-hex> <path> [stored|absent]`

# Misc
tzip mount     <ARCHIVE> <MP>         # FUSE mount an archive as a filesystem
tzip serve     <ARCHIVE> --serve-protocol tzip-v1   # HTTP server; stack --serve-protocol s3-subset for writes; `GET /healthz` always on
tzip daemon                           # long-lived tzipd: JSON config + PID file wrapping `tzip serve`
tzip bench     [CORPUS]               # benchmarks against 7z / zip / unzip
```

Aliases: `a` for `create`, `l` for `ls`, `extract` for `x`, `agg` for `aggregate`.

The flags below are for `create` unless the row says otherwise. `u`
takes the same subset relevant to its work (jobs, read-jobs, walk-jobs,
method/level for new entries, password, sort, exclude, quiet, verbose,
keep-cache, basename-only) plus `--delete GLOB` and `--atomic`.
The reader subcommands (`ls`, `cat`, `x`) take password flags (`-p`,
`--password-file`), the Phase-6 cache flags (`--cache-dir DIR`,
`--cache-size-mb MB`, `--cache-ram-mb MB`) that are useful against
remote archives, `-q`, `-v`, plus `cat`'s `<NAME>` positional and
`x`'s optional `[NAMES]...` + `--to DIR`.

**Positional (create / u)**

| arg | meaning |
|---|---|
| `<ARCHIVE>` | Archive path. `.7z` extension auto-enables `--solid` for `create`. |
| `<PATHS>...` | Files or directories to archive. For `u`, may be empty when `--delete` is given. |

**Compression & encryption**

| flag | default | meaning |
|---|---|---|
| `-m, --method <NAME>` | `deflate` | `store`, `deflate`, `bzip2`, `lzma`, `xz`, `zstd` |
| `-x, --level <N>` | `6` | Level; range per method (auto-clamped): deflate 0-12, bzip2 1-9, lzma/xz 0-9, zstd 1-22 |
| `-p, --password <PW>` | none | AES-256 password. Use `-` to read from stdin (tty prompt if interactive) |
| `--password-file <FILE>` | | Read password from the first line of `<FILE>` |
| `--solid` | off | Emit `.7z` (LZMA2 solid, optional header encryption). Auto-set when archive ends in `.7z` |

**Concurrency**

| flag | default | meaning |
|---|---|---|
| `-j, --jobs <N>` | physical cores | CPU workers (compress + encrypt) |
| `--read-jobs <N \| auto>` | `2` | Reader threads. `auto` = `min(cpu_jobs, 8)` — safe on internal NVMe, avoid on external USB drives |
| `--walk-jobs <N>` | `min(cpu_jobs, 4)` | Directory-scan threads (jwalk backend only) |

**macOS fast paths**

| flag | default | meaning |
|---|---|---|
| `--classic-walk` | off | Use portable jwalk walker instead of the `getattrlistbulk` bulk walker (only useful for debugging) |
| `--dispatch-io` | off | Route small-file reads (<1 MiB) through GCD `dispatch_io_read` instead of blocking `read()` |
| `--keep-cache` | off | Skip `F_NOCACHE` — keep read blocks in the OS page cache. Useful on APFS-USB where page-cache bypass hurts more than helps |
| `--raw-block[=true\|false]` | auto (root+APFS-on-USB) | Read files by parsing APFS on-disk format directly from `/dev/rdiskN` (bypasses VFS + AV hooks). Requires root. Auto-enabled when eligible. See [`docs/RAW_BLOCK.md`](docs/RAW_BLOCK.md). Requires the `raw-apfs` Cargo feature. |

**Linux fast paths**

| flag | default | meaning |
|---|---|---|
| `--raw-block[=true\|false]` | auto (rotational/removable media) | Extent-order reader: use the `FS_IOC_FIEMAP` ioctl to sort files by physical block offset and read them in disk order, turning a seek storm into a forward sweep. Works on ext4/xfs/btrfs/f2fs. Big win on spinning / USB media, neutral on NVMe (so auto-enabled only on seeking media). See [`docs/LINUX.md`](docs/LINUX.md). |
| `--io-uring` | off | Read file bodies via io_uring at queue depth 128 instead of one blocking `read` per reader thread — keeps NVMe busy from a single thread. Pairs with `--raw-block` (files submitted in disk order). Requires the `io-uring` Cargo feature and kernel ≥ 5.6. |
| `--apfs-device <DEV>` | off | Archive an **APFS** volume by parsing it directly off a raw device (e.g. `/dev/sda1`) — no mount, no APFS driver needed. Positional args become in-volume paths; omit them for the whole volume. Requires the `raw-apfs` Cargo feature + read access to the device. See [`docs/LINUX.md`](docs/LINUX.md). |

**Output selection & ordering**

| flag | default | meaning |
|---|---|---|
| `--sort` | off | Deterministic order — same inputs produce byte-identical archives (STORE mode; AES randomizes salt so byte-identical AES output requires additional work) |
| `--exclude <GLOB>` | none | Repeatable simple glob (`*` `?`) matched against the archive path |

#### PDF + dedup indexing

Available on `create` and on `u` for backfill; `tzip ingest` wraps the three PDF flags on by default when the matching features are built.

| flag | default | meaning |
|---|---|---|
| `--pdf-metadata` | off | Extract DOI / title / authors / year / abstract etc. from each PDF into `.tzip/columnar.v1.parquet` (and `pdf_paper` schema). Queryable via `tzip query` / `tzip jq` / `tzip aggregate`. Requires the `pdf-metadata` Cargo feature (built in on release binaries). See [#182](https://github.com/twitzelbos/tzip/issues/182). |
| `--pdf-fulltext` | off | Build a per-page inverted term index at `.tzip/pdf-pages.v1`. Drives `tzip pdf-search` and lets `tzip grep` on PDF entries prune non-matching pages before decoding. Needs the `pdf-metadata` feature at build to extract text. On `tzip u`, appends a `.segN` segment instead of rebuilding. See [#182](https://github.com/twitzelbos/tzip/issues/182). |
| `--pdf-recompress` | off | Decode each PDF's inner `FlateDecode` streams, re-deflate at your `-x` level, store under tzip-native method 65533 (`METHOD_TZIP_PDF_PREFLATE`). Extract is byte-identical. Typical whole-archive shrink 8–15% on PDF-heavy corpora; non-tzip readers reject the entry. Requires the `pdf-preflate` Cargo feature. See [#181](https://github.com/twitzelbos/tzip/issues/181). |
| `--pdf-allow-truncated` | off | Tolerate PDF inner streams whose final DEFLATE block omits the end-of-block symbol / `BFINAL=1` (RFC-1951 violation emitted by Fonet, Ghostscript ≤ 9.06, PDFlib PLOP 2.x, Antenna House ≤ 7). Requires `--pdf-recompress`. Only enable if your corpus is dominated by one of those producers — see [docs/scenarios/pdf-preflate-recompress.md](docs/scenarios/pdf-preflate-recompress.md) for the measured tradeoff. |
| `--content-addressed` | off | Entries with the same SHA-256 body share a single LFH offset in the archive. On `tzip u`, deduplicates new entries against **kept + new**. Works on `s3://` targets too (shared-offset composition on the server). See [#183](https://github.com/twitzelbos/tzip/issues/183). |

**Update subcommand (ZIP only; `tzip u`)**

| flag | default | meaning |
|---|---|---|
| `--delete <GLOB>` | | Repeatable. Delete archive entries matching this glob. |
| `--atomic` | off | Force rebuild-to-temp + atomic rename. Without it, pure-add updates are applied in place via truncate-append + an on-disk undo file. |
| `--resume-upload-id <ID>` | | **`s3://` target only.** Resume an interrupted multipart upload by the `UploadId` printed in tzip's prior failure message. Queries `ListParts`, skips parts already uploaded, resumes from the next part number. Inputs MUST match the original run byte-for-byte or the composed object will be corrupt — pair with `--verify-resume` to check. |
| `--verify-resume` | off | **With `--resume-upload-id` only.** MD5-checks each resumed Phase-B tail part by regenerating its bytes locally and comparing to the `ListParts`-reported ETag. Any mismatch aborts before `CompleteMultipartUpload`, so a resume against drifted inputs (edited new-entry file, different `-m`) fails loudly instead of silently composing garbage. SSE-C / SSE-KMS encrypted parts can't be verified this way yet (ETag isn't MD5 there); future work tracks under [#123](https://github.com/twitzelbos/tzip/issues/123). |
| `--content-addressed` | off | Same semantics as on `create`, but the dedup pool spans kept + new entries. Works against `s3://` targets (CompleteMPU + If-Match). |
| `--pdf-fulltext` | off | Appends a per-page full-text segment for the newly added PDFs. Existing segments stay in place; a reader merges them transparently. |

See [Update mode](#update-mode) for the two-mode design (append vs rebuild) and the crash-recovery story.

**Progress**

| flag | default | meaning |
|---|---|---|
| `-q, --quiet` | off | No progress bar |
| `-v, --verbose` | off | Print each added file to stderr |
| `--tui` | off | Ratatui dashboard (per-worker MB/s, overall gauge, `q`/Esc to cancel) when stdout is a TTY |

Full help: `tzip --help`.

---

## Compression methods

All write-side methods compose orthogonally with AES-256.

| method | ZIP ID | r/w | crate | notes |
|---|---|:-:|---|---|
| `store` | 0 | r+w | — | Uncompressed. Fast; use for pre-compressed data (JPEGs, MP4, `.gz`) |
| `shrink` | 1 | r | `compcol` | PKZIP 1.x LZW variant (9-13 bit, partial clear). Vintage archives only |
| `reduce` | 2-5 | r | `compcol` | PKZIP 1.x LZ + Huffman, factors 1-4. Vintage archives only |
| `implode` | 6 | r | `compcol` | PKZIP 1.x Shannon-Fano + 4/8 KiB window. The dominant pre-Deflate method |
| `deflate` | 8 | r+w | `libdeflater` | Default. 30-40% faster than flate2. Levels 0-12; 12 ≈ zopfli-lite |
| `deflate64` | 9 | r | `compcol` | PKWARE's 64 KiB-window variant. Common in Windows-produced ZIPs (WinZip, `.NET` ZipArchive on large entries) |
| `bzip2` | 12 | r+w | `bzip2` | 5-10% better than DEFLATE on text; ~4× slower |
| `lzma` | 14 | r+w | `xz2` (LZMA1) | Better ratio than DEFLATE; ZIP consumers need LZMA support |
| `xz` | 95 | r+w | `xz2` (LZMA2) | Same LZMA2 as `.7z`, but per-file inside a ZIP |
| `zstd` | 93 | r+w | `zstd` | Great ratio + speed. Recipient needs zstd-aware unzipper |
| `ppmd` | 98 | r+w | `compcol` (r) / `ppmd-rust` (w) | PPMd variant Ir1 (context-modelling entropy coder). Great ratio on text and source code; slow, CPU-bound, needs 4-192 MB model arena per concurrent entry (scales with `--level`). Recipient needs a PPMd-aware unzipper (7-Zip, WinZip, Info-ZIP builds with PPMd) |

Shrink / Reduce / Implode / Deflate64 are read-only — modern tooling
(Info-ZIP, libarchive, miniz, `zip` crate) all dropped encoder support
decades ago and there's no reason to produce new archives in those
formats. tzip still opens them so a 1990-era PKZIP 1.x archive is
readable. See [Reading archives](#reading-archives) for the subcommands.

#### When to pick PPMd

PPMd (method 98) is tzip's highest-ratio write-side method on text
corpora: in a 250 MiB word-list benchmark it landed at **23% of the
original** (deflate was 30.5%, zstd 30.8%, bzip2 34%). It's
noticeably slower than DEFLATE — per-entry CPU-bound range coding —
so pair it with `-m ppmd` for backup-style workloads where the
write happens once and the ratio pays dividends on every read.

The `--level` knob trades RAM + CPU for ratio by picking a PPMd
`(model_order, memory_MB)` pair:

| level | order | memory | notes |
|---|---:|---:|---|
| 1 | 4 | 4 MB | fast, tiny arena |
| 3 | 6 | 16 MB | compcol / 7-Zip default |
| 6 (default) | 12 | 96 MB | strong ratio, modest arena |
| 9 | 16 | 192 MB | ratio to the hilt — full order, near-max arena |

**RAM note**: the per-entry arena is allocated per concurrent
compression worker. On an N-core machine building a ppmd archive at
level 9, peak RAM is ~192 MB × N. `-j` caps that if it matters.
AES, `--sort`, and every other tzip flag work with `-m ppmd`
unchanged.

### Compatibility matrix (method + AES-256 → who can read it)

| combination | 7-Zip | Keka | WinZip | macOS AU | Windows Explorer | `unzip` |
|---|:-:|:-:|:-:|:-:|:-:|:-:|
| STORE / DEFLATE + AES | yes | yes | yes | no | no | no (patched builds only) |
| BZIP2 + AES | yes | yes | yes | no | no | no |
| LZMA / XZ + AES | yes | yes | partial | no | no | no |
| Zstd + AES | fork | yes | partial | no | no | no |
| `.7z` + AES | yes | yes | yes | no | no | no |

macOS Archive Utility and stock Windows Explorer never handle AES ZIP —
recipients always need a real unzipper.

---

## AES-256 encryption

tzip implements WinZIP AES-256 (spec 6.3.0 §7.2, AE-2 variant):

- Compress-then-encrypt
- Salt: 16 random bytes per entry
- KDF: PBKDF2-HMAC-SHA1, 1000 iterations, derives 32 (enc) + 32 (mac) + 2 (verify) bytes
- Cipher: AES-256-CTR with a 128-bit little-endian counter starting at 1
- MAC: HMAC-SHA1 over the ciphertext, truncated to 10 bytes
- Extra field: `0x9901` with vendor ID `AE`, strength byte `0x03` (AES-256), version `0x0002` (AE-2)
- AE-2 stores CRC-32 = 0 in the wire header per spec; tzip still computes it internally

The archive body layout for each encrypted entry:

```
[ salt(16) | pw_verify(2) | compressed+encrypted body | HMAC-SHA1(body)[..10] ]
```

Password sourcing (in precedence order):
- `--password-file` (first line of file)
- `--password -` (interactive tty prompt)
- `--password <pw>` (arg, visible in process list; prefer `--password-file` in scripts)

### Multi-disk (spanned) archives

tzip reads archives split across `base.z01`, `base.z02`, ...,
`base.zip` — the format Info-ZIP's `zip -s`, and ancient PKZIP for
floppy spanning, produce. Point tzip at the last disk (`.zip`) and
it opens the siblings automatically:

```
tzip ls      bigarchive.zip                    # lists across all disks
tzip cat     bigarchive.zip path/entry.log     # even if the body spans disks
tzip x       bigarchive.zip --to ./extracted   # parallel workers open their own stitched views
```

Local files only — the sibling disks must live in the same
directory as the `.zip`. HTTP and S3 multi-disk aren't supported;
no standard cloud layout addresses them anyway.

### Reading ZipCrypto-encrypted archives (vintage password protection)

tzip also **reads** entries encrypted with traditional PKZIP
encryption ("ZipCrypto") — the format `zip -e`, PKZIP 2.x, and most
"password-protected ZIP" dialogs produce. Pass the password the same
way as for AES. ZipCrypto is cryptographically broken (a known-
plaintext attack recovers the key in seconds); tzip supports reading
it only to open vintage archives. New encryption always goes through
AES-256.

Detection is automatic — tzip reads GP bit 0 + method ID to tell
ZipCrypto apart from AES. Wrong-password detection relies on the
format's single-byte header check (1/256 false-pass rate per the
spec); downstream decompression usually fails noisily if a wrong
password happens to pass the check.

---

## `.7z` solid archives

`--solid` (or archive extension `.7z`) switches to `sevenz-rust` and emits an
LZMA2 solid stream:

- Substantially better ratio on similar-file corpora (logs, source
  trees, JSON dumps) — the dictionary spans all files
- With a password, header encryption is enabled (filenames are hidden)
- **Single-threaded**: sevenz-rust 0.6 does not expose multi-threaded LZMA2
  (`-mmt=on` in p7zip). `--jobs` is ignored for `.7z` output.

Workarounds if speed matters more than ratio on `.7z`:
- Use `-m xz` inside a `.zip` (still per-file parallel across files)
- Shell out to system `p7zip` with `7z a -mmt=on -m0=lzma2`

---

## Update mode

`tzip u` modifies an existing `.zip` in place without re-reading or
re-compressing the entries that are being kept. It's the analog of
`7z u archive.zip files...`. ZIP only — `.7z` solid archives can't be
edited in place and tzip rejects `u` on them up front.

```
# Add c.txt to an existing archive
tzip u out.zip c.txt

# Replace an entry by providing a matching input
tzip u out.zip a.txt             # if a.txt is already in the archive, it is replaced

# Remove entries by glob
tzip u --delete '*.log' out.zip

# Mixed: delete some, add some
tzip u --delete b.txt out.zip d.txt

# Force the safer path (see below) even for pure adds
tzip u --atomic out.zip c.txt
```

### Two paths, chosen automatically

tzip picks between two paths for every update, based on what the operation
actually needs to do. `-v` prints the chosen mode (`append` / `rebuild`)
and a `(add N, replace N, delete N, keep N)` breakdown.

| path | when | what happens |
|---|---|---|
| **append** | pure add with no name collisions, no `--delete`, no `--sort`, no `--atomic` | The old central directory is truncated off the end of the archive. New LFHs + bodies are written starting at the old CDR's offset. A fresh CDR covering (old entries + new entries) is written at the end. **Zero bytes of existing data are rewritten.** |
| **rebuild** | `--delete`, replace, `--sort`, or `--atomic` | Write the full new archive to `<archive>.tzip-tmp-<pid>`; kept entries are byte-copied LFH + body (no decrypt, no decompress); new entries flow through the normal parallel pipeline; `sync_all`; atomic `rename()` over the original. |

Both paths skip re-compression and re-encryption of kept entries. The
difference is append-mode avoids rewriting the kept bytes at all.

### Crash safety

Append mode writes `<archive>.tzip-undo` before touching the archive. The
undo file holds the original central-directory + EOCD bytes and a header
recording the archive's original size. On success the undo file is
deleted; on crash, the next `tzip -u` invocation detects the undo file,
compares the archive's size to the recorded "original" size, and either:

- silently removes the undo (archive is intact; a successful prior run
  failed to clean up), or
- truncates the archive back to the pre-append offset, writes the saved
  CDR + EOCD bytes, syncs, and prints `tzip: recovered ... from
  interrupted update` before proceeding.

Rebuild mode is inherently atomic — the temp file either lands via
`rename()` or is removed on error; the original archive is never modified.

### What is preserved

- WinZIP AES-256 envelopes on kept entries: salt, PBKDF2-derived verifier,
  ciphertext, and HMAC tag are copied byte-for-byte. No password is
  required to update an AES archive when only adding or carrying entries.
- ZIP64 entries (including `lfh_offset ≥ 4 GiB` and files `≥ 4 GiB`).
- UTF-8 filenames (GP bit 11) and the raw name bytes.
- LFH extra fields — extended timestamps (`0x5455`), Unix uid/gid
  (`0x7875`), and any other extras — because the entire LFH is copied
  verbatim. (Unknown central-directory extras are not preserved; the CDR
  is reconstructed from parsed fields.)

### Updating an `s3://` archive

`tzip u s3://bucket/key.zip ...` adds (and now deletes) entries in a ZIP
living in S3 without staging the whole object locally. The append mode's
truncate-at-cd_offset trick doesn't translate to S3 directly (objects
are immutable), so tzip does the morally-equivalent dance via
multipart upload with server-side part-copy:

1. `CreateMultipartUpload` opens a staging slot; the live object is
   untouched.
2. `UploadPartCopy` ranges copy the archive's kept bytes into the
   staging upload server-side — no bytes transit your machine. For
   pure append this is a single range `0 .. cd_offset`; for delete
   it's one range per surviving contiguous span.
3. `UploadPart` streams the new LFH+body records plus the rebuilt
   central directory into the final parts.
4. `CompleteMultipartUpload` with `If-Match: <original-etag>` atomically
   swaps staging → live. A lost-update race turns into a clean
   HTTP 412 rather than a corrupted object; any error before step 4
   triggers `AbortMultipartUpload`, and a bucket lifecycle rule
   (`AbortIncompleteMultipartUpload`, standard setup) GCs any orphan.

Dispatch is keyed on the **composed object's total size** — not just
the existing object size — so a tiny seed plus a large append body
reaches for multipart (and stays reliable over real networks) rather
than falling through to a single multi-dozen-MB `PutObject` that
real-world TCP routinely interrupts. See [#112](https://github.com/twitzelbos/tzip/issues/112)
for the specific broken-pipe failure mode this avoids.

```
tzip u s3://bucket/key.zip new-file.txt         # append
tzip u --delete 'old-*.log' s3://bucket/key.zip # delete by glob
tzip u --delete gone.txt s3://bucket/key.zip \
    added.txt                                   # delete + add in one call
```

The delete path rewrites the CDR with each kept entry's `lfh_offset`
shifted down by the total bytes deleted before it; the composed object
is `[kept bytes][new entries][new CDR]`. Large keep-ranges (≥ 5 MiB)
ride `UploadPartCopy` server-side; small keep-ranges fall back to a
client-side Range GET and get bundled into a buffered `UploadPart`.

Still rejected: `--sort`, `--atomic`, name-collision with a **kept**
existing entry (in-place replace isn't supported — delete + add
under the same name is the pattern). Deleting *every* entry is
refused up front; `aws s3 rm` the object and `tzip create` is the
right flow there.

**Recovering an interrupted upload.** If a network hiccup (or
transient 500 / 503) interrupts a multipart append or delete before
`CompleteMultipartUpload`, tzip prints the `UploadId` in its error
output plus the exact `aws s3api abort-multipart-upload` command for
manual cleanup. For a RESUME instead of abort, re-run with
`--resume-upload-id <ID>` — tzip queries `ListParts`, keeps every
part that already landed, and uploads only the rest. Inputs must
match the original run byte-for-byte; pair with `--verify-resume`
to spot-check Phase-B tail parts against the server-reported ETags
(MD5s) so a drifted-input resume fails loudly instead of composing
garbage:

```
tzip u --resume-upload-id mockupload-00000000 \
       --verify-resume \
       s3://bucket/key.zip new-file.txt
```

If the auto-abort on initial failure ALSO fails (compound outage,
IAM strip, transient 500 on the abort itself), tzip surfaces an
ORPHAN WARNING to stderr naming the `UploadId` and the cleanup
command, so the billable multipart doesn't quietly linger on the
bucket until lifecycle GC catches it.

### Known limits

- `.7z` is rejected; rebuild it from source if you need to change its
  contents.
- Concurrent writers are not supported — two `tzip u` runs on the same
  archive will race. The undo file's exclusive-create catches the simple
  overlap case (the second run fails with a clear "undo already exists"
  error).
- Case-sensitive name collision detection. Two entries differing only in
  case will both exist.

## Reading archives

Three read subcommands — `ls`, `cat`, `x` — work against a local file,
an `http(s)://` URL, or an `s3://bucket/key.zip` URL. Remote archives
use Range GETs through the HTTP/S3 reader stack described in
[Reading remote archives](#reading-remote-archives-http--s3) below; the
same archives also serve as the backing store for
[`tzip mount`](#mounting-archives-as-a-filesystem-tzip-mount).

```
# List entries. `*` marks AES-encrypted entries.
tzip ls out.zip

# Stream one entry to stdout. Works with any method tzip can write
# (store / deflate / bzip2 / lzma / xz / zstd), plus AES-256 AE-2.
tzip cat out.zip src/main.rs > main.rs
tzip cat out.zip secret.txt -p 'hunter2'

# Extract. Default destination is the current directory.
tzip x out.zip --to ./extracted
tzip x out.zip a.txt nested/c.txt --to ./extracted     # selected entries only
tzip x aes.zip --to ./extracted -p 'hunter2'

# Parallel extraction (default -P 8). Each worker holds its own
# backing source, so HTTP/S3 Range GETs and decompression overlap.
tzip x out.zip --to ./extracted -P 16
tzip x s3://bucket/huge.zip --to ./extracted -P 32 --connections 16
```

Extraction rejects *zip-slip* entries (any archive entry whose name
contains `..`, is absolute, or looks like a Windows drive/UNC path)
before touching the filesystem. Partial writes on error are deleted.
Typo'd entry names fail fast before anything is written.

`-P N` controls concurrent entries in flight (default 8); each worker
opens its own backing source (its own fd for local archives, its own
HTTP/S3 client for remote). On HTTP/S3 this is the big win — many
Range GETs overlap instead of serialising through one connection.
`--connections N` caps worker count below `-P` if you need a smaller
HTTP pool; it is a no-op on local archives.

Wrong password on a `cat` fails *before* any plaintext hits stdout —
the AES-256 verifier mismatch is checked before the CTR stream starts.
Corrupted/tampered ciphertext passes through the stream (CTR is
malleable at the byte level) and fails at the end with
`AES-256 HMAC mismatch — archive is tampered or corrupted`; downstream
should treat whatever bytes made it to disk/stdout as untrusted.

## Reading remote archives (HTTP / S3)

`tzip ls`, `tzip cat`, and `tzip x` accept URLs in place of the local
path. The HTTP(S) and S3 code paths use `Range` requests to pull just the
bytes they need — one GET for the EOCD (~65 KiB at the tail), one for
the central directory, one more per entry you actually `cat` or extract.

HttpSource opens with a single **suffix-range probe** (`Range:
bytes=-65536`) that collapses the EOCD + ZIP64 locator + CDR tail into
one GET when the CDR fits. Falls back to HEAD + explicit range if the
origin doesn't honour suffix ranges. See
[#206](https://github.com/twitzelbos/tzip/issues/206).

```
# List the entries in a ZIP sitting at a URL.
tzip ls https://example.com/releases/archive.zip

# Stream one file out of it — only the bytes for that entry transit.
tzip cat https://example.com/releases/archive.zip LICENSE

# Same against an S3 object. Virtual-hosted-style URL under the hood.
tzip ls s3://my-bucket/path/to/archive.zip
tzip cat s3://my-bucket/path/to/archive.zip README.md

# AES-encrypted entries work exactly the same — decrypt happens locally.
tzip cat s3://my-bucket/vault.zip secrets/api-key.txt -p 'hunter2'
```

Why this matters: `tzip cat s3://bucket/huge.zip one-file.txt` pulls
~200 KiB over the wire regardless of whether `huge.zip` is 100 MB or
100 GB. No staging, no full download.

`tzip create` is **local-only** by design — passing a URL target
fails fast with a clear error. `tzip u` accepts `s3://` targets (pure
append only, atomic via multipart-upload-with-server-side-part-copy —
see [Updating an `s3://` archive](#updating-an-s3-archive)); plain
HTTP(S) targets stay read-only because the protocol has no atomic
append primitive.

### HTTP(S) requirements

The server must support `Accept-Ranges: bytes` and return `206 Partial
Content` on Range requests. `python3 -m http.server` doesn't (it
ignores Range); any production static-file server (nginx, S3, GCS,
Cloudflare R2, GitHub raw, etc.) does, and so does
[`tzip serve`](#serving-an-archive-over-http-tzip-serve).

### Snapshot consistency

Every remote read tzip performs — CDR, EOCD, entry bodies, term /
facet / columnar sidecar bytes, parquet footer + row-group fetches
during `tzip query` — **pins to the ETag (or `Last-Modified`)
captured when the archive was opened**. Each Range GET then carries
`If-Match` (strong ETag) or `If-Unmodified-Since` (fallback), so a
mid-run replace of the object — someone running `tzip u --atomic`
against the same `s3://…` or a writer flipping the archive under
you — surfaces as HTTP 412 with a `remote snapshot changed mid-run`
error.

The alternative (unpinned Range GETs that silently stitch bytes from
two different archive versions) would corrupt results without
erroring, and single-pane-of-truth archives of record make this
catastrophic. The pin is uniform across `tzip ls / cat / x / grep /
jq / hash / query / find / diff / tail` — adding any new remote
reader must propagate the hint. See `src/cmd/reader.rs::SourceHint`.

### S3 credentials

tzip reads credentials in this order:

1. `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` env vars (+ optional
   `AWS_SESSION_TOKEN` for STS / role-chain temporary creds).
2. `~/.aws/credentials` — INI file with `[default]` (or `[<profile>]`
   selected via `AWS_PROFILE`) containing `aws_access_key_id` /
   `aws_secret_access_key` / optional `aws_session_token`.

Region: `AWS_REGION` → `AWS_DEFAULT_REGION` → `~/.aws/config` for the
chosen profile → fallback `us-east-1`.

**MinIO / LocalStack / S3-compatible endpoints**: set `AWS_ENDPOINT_URL`
to override the default `https://<bucket>.s3.<region>.amazonaws.com`
host. Path-style URLs (`http://host:port/<bucket>/<key>`) are used
automatically when the endpoint override is in effect.

Not supported in this release: SSO, IAM instance metadata (IMDSv2),
AssumeRole chains. If you need these, drop temporary creds into
`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`/`AWS_SESSION_TOKEN` via
whatever tool you already use (`aws sso login`, `aws-vault exec`, etc.)
and tzip will pick them up.

## Serving an archive over HTTP (`tzip serve`)

`tzip serve` exposes one local archive over HTTP. The server speaks
one or more **wire protocols**, opted in via the repeatable
`--serve-protocol` flag — each protocol gates BOTH the read and
write verbs it defines. At least one `--serve-protocol` is required.

| Protocol | Reads | Writes |
|---|---|---|
| `tzip-v1` | Raw archive bytes (Range + ETag) + `/<archive>/<entry>` decompressed per-entry endpoint. This is what `tzip ls/cat/x/grep/mount http://…` expects. | — (RO) |
| `s3-subset` | Archive-as-S3-object: GET/HEAD `/<key>` with Range + `If-Match`. No per-entry endpoint. | `PutObject` with `If-Match` CAS for atomic replace; full multipart (`CreateMultipartUpload`, `UploadPart`, `UploadPartCopy`, `CompleteMultipartUpload`, `AbortMultipartUpload`, `ListParts`) for efficient large-archive edits without client-side round-tripping. |
| `tzip-mpu-v1` | — (writes only; pair with tzip-v1 or s3-subset for reads). | Tzip-native entry verbs: `POST /<archive>/_entries/<name>` adds one entry, `DELETE /<archive>/_entries/<name>` removes one. Server handles the CDR work — a client doing a small mount commit (add 1-2 files) skips the CDR-parse-and-re-encode work s3-subset forces. Supports `If-Match` and `If-None-Match: *`. ALSO: resumable chunked uploads under `/<archive>/_resumable[/<id>[/complete]]` — POST start, PATCH append with `Content-Range`, GET committed-offset, DELETE abort, POST `/complete` with `X-Tzip-Entry-Name`. Lets clients upload one big entry in chunks and resume after a mid-stream crash. Client (`tzip u URL file`) auto-adopts this path for single-file adds ≥ 16 MiB (`TZIP_CLIENT_RESUMABLE_MIN_BYTES` overrides). |
| `webdav-v1` | `OPTIONS` advertises `DAV: 1, 2`; `PROPFIND` (Depth: 0 or 1) returns Multi-Status XML listings. GET continues to serve entry bodies, so Finder / davfs2 / Cyberduck can mount a tzip archive and browse it. | `PUT /<archive>/<entry>` adds/replaces (201); `DELETE /<archive>/<entry>` removes (204); `MKCOL /<archive>/<dir>/` writes a persistent ZIP directory-marker entry (201 + ETag; 405 if the collection already exists). `LOCK` / `UNLOCK` grant and release advisory exclusive write locks (RFC 4918 §9.10–9.11; enforcement scoped to WebDAV verbs only, 1 h default timeout; opaque `<lockdiscovery>` response + `Lock-Token` header; concurrent writes on locked paths fail with 423 unless the `If: (<opaquelocktoken:…>)` header matches). `COPY`/`MOVE` return 501. |

```
tzip serve ./huge.zip --serve-protocol tzip-v1          # #159 shape
# tzip serve: http://127.0.0.1:41234/huge.zip (read-only via [tzip-v1]; Ctrl-C to stop)

tzip serve ./huge.zip --serve-protocol tzip-v1 --listen 0.0.0.0:8080
tzip serve ./vault.zip --serve-protocol tzip-v1 -p 'hunter2'

# Stack: tzip-native reads for your own clients + an S3 PutObject
# endpoint for anything that speaks S3.
tzip serve ./huge.zip --serve-protocol tzip-v1 --serve-protocol s3-subset
# tzip serve: http://…/huge.zip (read-write via [tzip-v1, s3-subset]; …)
```

Under `tzip-v1`, two kinds of URL, both `GET` + `HEAD`, both Range-capable:

| URL | Body |
|---|---|
| `/huge.zip` (also `/`) | The archive's raw bytes. This is what `tzip ls/cat/x/grep/mount http://…/huge.zip` reads. |
| `/huge.zip/<entry>` (also `/<entry>`) | One entry, decrypted + decompressed. Percent-encode spaces etc. |

```
tzip ls    http://127.0.0.1:41234/huge.zip
tzip mount http://127.0.0.1:41234/huge.zip /mnt/huge
curl -r 0-1023 http://127.0.0.1:41234/huge.zip/logs/2026-12-01.jsonl
```

Behaviour worth knowing:

- **Archive replaced on disk** (e.g. by an atomic `tzip u`, or by an
  `s3-subset` PUT): the next request sees the new file. Its `ETag`
  changes, so a reader pinned to the old one gets `412` instead of a
  mix of old and new bytes.
- **Entry Ranges**: stored entries are served straight from the file.
  Compressed / encrypted entries are decoded from the start of the
  entry on each request, discarding bytes before the range, so memory
  stays bounded but a deep Range into a big compressed entry costs a
  decode of everything before it.
- **Encrypted entries**: without `-p` / `--password-file`, entry URLs
  return `403`. The raw archive is always served as-is (still
  encrypted), so clients holding the password can decrypt it
  themselves (`tzip cat http://… name -p …`).
- **Not included**: auth, directory listings, multi-range responses
  (they get a plain `200`). For auth and TLS, put something in front,
  e.g. `tailscale serve --https=443 http://localhost:8080` makes the
  archive reachable as `https://<machine>.<tailnet>.ts.net/huge.zip`
  from anywhere on your tailnet — see
  [docs/scenarios/tailscale.md](docs/scenarios/tailscale.md) for
  patterns covering public distribution (`tailscale funnel`),
  stacked RW protocols, mount-and-reshare via `tailscale drive`,
  and a no-tailnet-at-all `tailcat` variant.

| Flag | Default | Meaning |
|---|---|---|
| `--serve-protocol NAME` | **required** | Repeatable; known: `tzip-v1`, `s3-subset`. |
| `--read-only` | off | Force every write-capable protocol to RO. No-op for `tzip-v1`. |
| `--listen ADDR` | `127.0.0.1:0` | Bind address; port `0` picks a free port (printed at startup). |
| `-p`, `--password` / `--password-file` | — | Decrypt AES / ZipCrypto entries on entry URLs. |
| `-j`, `--threads N` | `8` | Concurrent requests. |
| `-v` / `-q` | — | Log every request / hide the startup URL. |

### Health endpoint (`GET /healthz`)

Always on, regardless of `--serve-protocol`. Returns 200 + JSON when
the archive snapshot opens, 503 + JSON error otherwise — orchestrators
wire the status code into out-of-pool actions ([#190
phase 2](https://github.com/twitzelbos/tzip/issues/190)):

```json
// 200 OK
{"status":"ok","archive":"huge.zip","uptime_seconds":4817,"protocols":["tzip-v1","s3-subset"],"read_only":false}

// 503 Service Unavailable
{"status":"unhealthy","archive":"huge.zip","uptime_seconds":4817,"protocols":["tzip-v1"],"read_only":true,"error":"opening archive /srv/mirror/current.zip: No such file or directory"}
```

HAProxy / NGINX / Kubernetes probe this and pull the node out of
rotation on 503. For a full fleet pattern (systemd unit, HAProxy
config, blue/green rotation), see
[docs/scenarios/tzipd-fleet-serving.md](docs/scenarios/tzipd-fleet-serving.md).

## Searching across many archives (`tzip grep`)

`tzip grep PATTERN <archive>...` fans a regex search out across many
ZIPs in parallel — local, HTTP(S), or S3. CDR-side filters skip
entries at the directory without ever fetching their bodies; the
Range-GET primitive means only matching entries' bytes transit.
Checkpoint/resume keeps multi-hour jobs recoverable.

```
# One archive, basic grep.
tzip grep ERROR out.zip

# Fan-out across many; parallelism knobs tuned for S3's soft limits.
tzip grep ERROR s3://my-bucket/logs/*.zip -P 64 --inner-jobs 8

# CDR filters: skip entries that can't match before fetching bodies.
tzip grep ERROR s3://bucket/*.zip \
    --include '*.log' --since 2026-11-01 --min-size 1024

# Checkpoint + resume: a multi-hour job survives a Ctrl-C / SIGKILL.
tzip grep ERROR s3://bucket/logs/*.zip --checkpoint run.ck
# ... Ctrl-C ...
tzip grep ERROR s3://bucket/logs/*.zip --checkpoint run.ck --resume

# Delegate matching-entry output to ripgrep for its full feature set
# (PCRE2, context lines, color, --json).
tzip grep ERROR s3://bucket/*.zip \
    --exec 'rg -C 3 --color=always {}'

# Structured output for pipelining.
tzip grep ERROR s3://bucket/*.zip --json | jq '.'
```

### What tzip owns vs. what it reuses

Orchestration is tzip's job: fan-out, CDR-side filtering (so you
never pay for bytes that can't match), remote sources via the
existing HTTP/S3 reader stack, and checkpoint/resume. The actual
regex engine is the **`regex` crate** — the exact engine ripgrep
ships, factored as a reusable library. You get rg's regex syntax and
speed without the "reinvented a regex engine" footgun.

For features the regex crate doesn't cover (PCRE2, `-C/--context`,
colored output, `--json` match context), `--exec CMD` writes each
matched entry to a tempfile and runs `CMD` with `{}` → path. Only
entries that passed tzip's regex are forwarded, so the external
command acts as an rg pre-filter.

### Parallelism knobs

| flag | default | meaning |
|---|---|---|
| `-P, --parallel <N>` | 32 | Concurrent archives in flight. |
| `--inner-jobs <N>` | 8 | Concurrent entries scanned within one archive. Each inner worker opens its own backing source so Range GETs overlap. |
| `--connections <N>` | `P × inner` capped at 256 | Shared HTTP/S3 connection pool cap. |

Defaults are tuned for S3's documented per-prefix soft limits
(~5,500 GET/s per prefix historically). Override per workload.

### Password + index cache

| flag | meaning |
|---|---|
| `-p, --password <PW>` / `--password-file <FILE>` | Needed to grep AES-encrypted entries. The encrypted sentinel entries (`.tzip/terms.v1`, `.tzip/facets.v1/<f>`, `.tzip/columnar.v1.parquet`) are decrypted locally too — tzip attaches the password to the reader so the index path still narrows candidates on encrypted archives. |
| `--cache-dir <DIR>` | Phase-6 disk cache for the CDR + term posting lists keyed on `(url, ETag)`. Repeat greps across the same remote archives skip the CDR + term-index Range GETs. Mirrors `tzip query`'s flag. |
| `--cache-size-mb <MB>` | Disk-cache byte cap (default 256). |
| `--cache-ram-mb <MB>` | Phase-6b RAM-tier cap (`0` = disk-only; omitted = 64 MB default). |

### Grep correctness: indexed vs. unindexed equivalence

`tzip grep` on an archive built with `--index-terms` returns the
**same hit set** as grep on the same archive without an index. The
term index is a narrowing optimization, never a filter that can
silently drop matches.

The guarantee has one explicit carve-out: if you indexed only a
glob (`--index-terms '*.json'`), entries that don't match that glob
weren't fed to the index and are handled via full body scan. That's
the only reason the two paths can diverge, and it's deliberate.

What this costs: a query token like `errBad` that doesn't appear as
a whole-word token in any body still has to narrow against every
index term whose bytes *contain* `errBad` as a substring, so the
posting-list lookup is O(n_terms · query_len) rather than O(1).
On corpora up to millions of terms this is still microseconds; it
is not the dominant cost in any realistic grep. See `#185`.

### CDR-side filters

All applied at the central directory before any body fetch — on S3,
every skipped entry is a saved Range GET.

| flag | meaning |
|---|---|
| `--include GLOB` | Only scan entries matching the glob. Repeatable. |
| `--exclude GLOB` | Skip entries matching the glob. Repeatable. |
| `--min-size BYTES` | Skip entries smaller than this. |
| `--max-size BYTES` | Skip entries larger than this. |
| `--since YYYY-MM-DD` | Skip entries with mtime before the given UTC date. |
| `--until YYYY-MM-DD` | Skip entries with mtime after the given UTC date. |

### Checkpoint and resume

`--checkpoint FILE` writes a JSONL file with:

- **Header line** — the query (pattern, filters, archive set).
- **One line per completed `(archive, entry)`** with match count + timestamp.

`--resume` re-opens the same file, validates the header matches the
current invocation (refuses with a clear error if pattern or filters
changed), and skips `(archive, entry)` pairs already present. Output
isn't duplicated on resume.

Granularity is per-entry, not per-byte. An entry interrupted mid-scan
restarts at byte 0 of that entry on resume — worst case ~one entry
per worker is re-scanned. For log-archive workloads where entries are
distinct files, this is essentially free; byte-offset resume would
need deterministic match positions across decompression or format-
specific restart markers, neither of which pay for themselves.

Tune `--checkpoint-every N` (default 1) up if your corpus is many
tiny entries and per-entry `fdatasync` dominates.

### Output

Default is grep-style, one line per match:

```
s3://bucket/logs/2026-11-22.zip:api/access.log:4521:[2026-11-22T14:05:11Z] ERROR connection refused
```

`--files-only` collapses to `archive:entry` once per entry with any
match. `--json` emits `{"archive", "entry", "line", "match"}` one per
match. Lines are written under a shared stdout lock so parallel
workers don't interleave mid-line.

### S3 bucket globbing

`s3://bucket/prefix/*.zip` and friends are expanded via
ListObjectsV2 (paginated) before fan-out. Everything before the first
`*` or `?` becomes the S3 prefix passed to the API, so you don't
list the whole bucket just to filter one subtree. Local file globs
are still handled by your shell.

### Known limits

- **Per-entry memory is bounded by the longest line.** The scanner is
  streaming: decompressed output is scanned chunk-by-chunk, only the
  trailing partial line stays in memory. A 10 GB log of normal-length
  lines costs well under a megabyte in the scanner. `--exec` tees
  decompress output straight to a tempfile as it comes out, so the
  external-command path is also bounded now. (AES-encrypted entries
  still materialise the plaintext at the AES layer before decompress —
  see the AES comment below.)
- **AES entries materialise plaintext**: AES-256 AE-2 decryption
  verifies HMAC over the whole ciphertext, so the plaintext must be
  held in memory at the AES layer. The scanner is still streaming on
  top, so you save the uncompressed body but not the compressed one.
- **`--exec` process spawn overhead** (~1-10 ms per spawn on Linux,
  ~5-20 ms on macOS). Fine for typical workloads; defer to the
  built-in matcher if you have many small matched entries per
  archive.
- **Output ordering is non-deterministic** with parallel workers.
  Use `-P 1 --inner-jobs 1` for stable order, or pipe through
  `--json | jq -s 'sort_by(.archive, .entry, .line)'`.

## Aggregations over facet indices (`tzip aggregate`)

`tzip aggregate --by FIELD archive.zip` returns a sorted
count-by-value table in milliseconds — no body decode. Works
against `.tzip/facets.v1/<field>` entries written by
`tzip create --facet '.field'`. Multiple archives are UNION'd
(Phase 7 shard fan-out), and Phase 4 segments (`.segN`) are summed
transparently across appends.

```
$ tzip aggregate --by status_code s3://logs/shards/*.zip
         1,443,921  200
             9,811  404
               912  500
-- 3 distinct value(s), 1,454,644 total entries across 48 shards --

$ tzip aggregate --fields logs.zip        # list indexed fields
status_code
user
event.kind
```

Flags: `--top N` for top-N by count, `--json` for one JSON object
per line, `--cache-dir DIR` / `--cache-size-mb` / `--cache-ram-mb` for
client-side index caching (mirrors `tzip query`), `-p / --password` so
encrypted facet sentinels still decrypt against AES archives.

### Incomplete-result reporting

If some shards in the fan-out don't carry the requested facet,
`tzip aggregate` runs to completion over the shards that do. By
default that emits a one-line `incomplete — N of M shards skipped
(first: <path> — <reason>)` summary to stderr so the operator
sees the fact that the result is partial. In `--json` mode the
same information arrives as a trailing `{"report":
{"complete": false, ...}}` object on stdout, joining whatever
JSONL the aggregation already produced. Pass `--strict` to make
the same skip exit non-zero instead — the no-tolerance mode for
compliance / analytical pipelines where a plausible-looking
incomplete answer is worse than an explicit failure. Same
semantics as `tzip grep` / `tzip jq`. See #186.

---

## Streamed JSON filtering (`tzip jq`)

`tzip jq FILTER <archive>...` compiles a jq filter via embedded
jaq and runs it against every JSON entry in every passed archive.
Same ergonomics as piping `tzip cat ... | jq` but one command,
filter compiled once across all entries, no sidecar required.

```
$ tzip jq -r '.user' logs.zip               # raw string output (-r)
alice
bob
carol

$ tzip jq 'select(.status_code == 500) | {ts, path}' s3://logs/*.zip
{"ts":"2026-11-25T03:12:04Z","path":"/api/checkout"}
{"ts":"2026-11-25T03:12:05Z","path":"/api/pay"}
```

Flags: `-r/--raw-output`, `--entry-prefix` (tag every line with
`archive:entry\t`), `--include GLOB` (default `*.json` +
`*.jsonl`), `--cache-dir DIR`, `-p/--password`.

Use `jq` for ad-hoc exploration; use `query` when you want SQL
aggregates or joins — see [Picking the right verb](#picking-the-right-verb).

---

## SQL via the DuckDB CLI (`tzip query`)

`tzip query -s "SELECT ..." archive.zip` dispatches to the system
`duckdb` CLI with the archive's `.tzip/columnar.v1.parquet`
sidecar registered as a view named `tzip`. DuckDB handles
grouping, histograms via `date_trunc`, percentiles, joins across
multiple shard sidecars (via `read_parquet([...])`), and every
other OLAP pattern Elastic/ClickHouse users expect. Phase 5b
columnar segments (`.tzip/columnar.v1.parquet.segN`) UNION in
automatically for archives built with incremental appends.

```
$ tzip query -s "SELECT status_code, COUNT(*) FROM tzip GROUP BY status_code" logs.zip
┌─────────────┬──────────────┐
│ status_code │ count_star() │
├─────────────┼──────────────┤
│ 200         │ 1,443,921    │
│ 404         │ 9,811        │
│ 500         │ 912          │
└─────────────┴──────────────┘

$ tzip query --format csv \
    -s "SELECT path, AVG(latency_ms) AS p50 FROM tzip
        WHERE status_code BETWEEN 500 AND 599 GROUP BY path ORDER BY p50 DESC LIMIT 5" \
    s3://logs/shards/*.zip --cache-dir ~/.cache/tzip
path,p50
/api/checkout,842.1
/api/pay,712.4
...
```

Requires `duckdb` on PATH (`brew install duckdb` /
`apt install duckdb`). The design doc for why it's not bundled:
[docs/design/elastic-feature-parity.md](docs/design/elastic-feature-parity.md).

Flags: `--format box|json|csv`, `--cache-dir DIR`,
`--cache-size-mb MB`, `-p/--password`.

---

## Finding entries across archives (`tzip find`)

`tzip find <archive>...` lists entries that match CDR-side filters
(name glob, size range, mtime range) without ever fetching an entry
body. For remote archives that's a single HEAD + one CDR fetch per
archive, then pure in-memory filtering — orders of magnitude cheaper
than `grep` when you only need "which entries are in here."

```
# Everything in a local archive (tabular: archive, mtime, size, name).
tzip find out.zip

# Just entry names (good for piping into xargs).
tzip find out.zip --names-only

# Across 1000 S3 archives in parallel, filtered to .log files
# bigger than 1 MiB modified since 2026-01-01.
tzip find s3://bucket/logs/*.zip -P 64 \
  --include '*.log' --min-size 1048576 --since 2026-01-01

# JSON for jq / downstream tooling.
tzip find s3://bucket/*.zip --json | jq -s 'map(.size) | add'
```

Flags:

| Flag | What it does |
| --- | --- |
| `-P N` | Concurrent archives in flight. Default 32. |
| `--include GLOB` | Only entries matching GLOB (repeatable). |
| `--exclude GLOB` | Skip entries matching GLOB (repeatable). |
| `--min-size N` / `--max-size N` | Uncompressed-size range, bytes. |
| `--since DATE` / `--until DATE` | mtime range, `YYYY-MM-DD` (UTC). |
| `--names-only` | One `archive:entry` per line, nothing else. |
| `--json` | JSONL with `archive`, `entry`, `size`, `compressed_size`, `method`, `encrypted`, `mtime`, `crc32`. |
| `--duplicates` | Group entries by shared **LFH offset** and report clusters of 2+ entries pointing at the same body. Surfaces the on-disk savings from a prior `--content-addressed` build; `shared_body_bytes = comp_size × (copies − 1)` per cluster. Sentinel `.tzip/` entries are skipped so the report leads with real payload. Does NOT independently hash bodies — a plain-ZIP archive with no content-addressing will report no duplicates, by design. |

S3 bucket-globbing is the same as `tzip grep`: prefix expansion via
ListObjectsV2. Local shell globs are handled by your shell. `find` has
no body-fetching inner loop, so it skips `grep`'s `--inner-jobs` /
`--connections` / `--checkpoint` / `--exec` flags.

## Diffing archives (`tzip diff`)

`tzip diff a.zip b.zip` compares two archives at the CDR level.
Body-free — never fetches any entry content — so it's near-free
on HTTP/S3 sources too.

```
tzip diff old.zip new.zip                       # tabular
tzip diff old.zip new.zip --names-only          # one `status entry` per line
tzip diff old.zip new.zip --json | jq           # JSONL
tzip diff --include '*.log' old.zip new.zip     # filter to a subset
tzip diff --mtime old.zip new.zip               # also report entries that differ only in mtime
```

Classification:

| status | marker | meaning |
| --- | :---: | --- |
| added   | `+` | entry name in `b` only |
| removed | `-` | entry name in `a` only |
| changed | `~` | same name, different size or crc32 |
| mtime-only | `T` | same name + size + crc32, different mtime. Suppressed by default (noisy on repackaged archives); surface with `--mtime` |

Exit status follows the `diff` convention: **0** = identical, **1**
= differed, **2** = error. Suitable for shell pipelines:

```
if ! tzip diff releases/v1.zip releases/v2.zip --names-only > /dev/null; then
  echo "release content changed, running smoke tests"
fi
```

---

## Checking an archive (`tzip verify`)

`tzip verify ARCHIVE` cross-checks the archive's **v2 index
manifest** (`.tzip/manifest.v2.json`) against the real central
directory. The v2 manifest records every tzip-owned sidecar
(names, terms, facets, columnar) with its CDR index, LFH byte
offset, compressed/uncompressed size, plaintext-body SHA-256, and
a monotonic archive generation counter. `verify` reports:

- **MISSING**: the manifest claims a segment the archive doesn't
  contain (stale manifest from an in-place edit that didn't
  refresh it).
- **EXTRA**: the archive has a `.tzip/*` sentinel the manifest
  doesn't mention (manifest predates the segment).
- **MOVED**: both carry the segment, but offsets or sizes
  disagree (segment was rewritten; manifest wasn't).
- **HASH_MISMATCH**: segment body on disk doesn't hash to the
  manifest's claim — catches in-place byte-level tampering that
  didn't move offsets. Pass `--fast` to skip the hash pass.

Exit status: 0 OK, 1 any disagreement, 2 error. Archives built
before the v2 manifest existed verify as a no-op (0 OK) — the
command is additive, not a hard gate. See #188.

```
$ tzip verify out.zip
tzip verify: OK — 3 segment(s) accounted for, generation 0.

$ tzip verify --fast s3://big/archive.zip  # offsets only, no hash
```

This is the current state of the unified manifest work (phase 1:
schema + verify; phase 2: generation bumps on `tzip u` rebuild;
phase 3: SHA-256 hash check). `--strict` validity classification
and per-reader manifest consultation remain as #188 follow-ups.

---

## PDF pipeline (`tzip ingest`, `tzip pdf-search`)

tzip ships a focused PDF-corpus pipeline that bundles metadata
extraction, per-page full-text indexing, inner-stream preflate
recompression, and content-addressed dedup — all driven off the
same `.tzip/*` sidecar sentinels the rest of the read surface
already understands.

### `tzip ingest` — one-command corpus build

Walks the input paths, extracts PDF metadata into a columnar
sidecar, builds the per-page full-text index, re-compresses PDF
inner streams, and content-addressed-dedups bodies — in one pass.
Append-mode when the archive already exists.

```
tzip ingest corpus.zip ./papers/ --dedup -x 9
```

With the `pdf-metadata` and `pdf-preflate` features built (release
binaries ship with both), the defaults are:

- **Metadata** → `.tzip/columnar.v1.parquet` (`pdf_paper` schema:
  DOI, title, authors, year, venue, abstract).
- **Full-text** → `.tzip/pdf-pages.v1` per-page inverted index.
- **Preflate** → inner `FlateDecode` streams re-deflated at `-x`,
  stored under tzip-native method 65533; extract is byte-identical.
- **Dedup** (`--dedup`) → entries with the same SHA-256 body share
  one LFH offset.

Opt out per-run with `--no-pdf-recompress`, `--no-pdf-fulltext`,
or drop `--dedup`. The same flags are available independently on
`tzip create` and `tzip u` for integration with existing pipelines
([PDF + dedup indexing](#pdf--dedup-indexing)).

### `tzip pdf-search` — per-page full-text

Searches the `.tzip/pdf-pages.v1` index built by
`--pdf-fulltext`. Prints one line per hit:

```
tzip pdf-search "gradient boosting" corpus.zip
# → papers/2019-friedman.pdf page 3
#   papers/2019-friedman.pdf page 17
#   papers/2023-chen-xgboost.pdf page 1
```

### `tzip grep` on PDFs — page pruning

When an entry carries `.tzip/pdf-pages.v1`, `tzip grep` on that
entry **prunes** non-matching pages before decoding. A regex with
a literal token is restricted to pages whose term index lists it;
a page-less entry is skipped entirely. Output carries a `page N:`
tag per hit. Regexes without literal tokens fall back to full
scan.

### Combining

```
# Metadata + full-text query over the corpus — body-free
tzip query corpus.zip -s "SELECT year, COUNT(*) FROM pdf_paper GROUP BY year"
tzip jq 'select(.year > 2023 and .venue == "NeurIPS") | .entry' corpus.zip
tzip pdf-search "gradient boosting" corpus.zip

# Only 2024 Acme-counterparty filings matching a term
# (jq picks the entries; --include globs restrict grep to that subset)
for p in $(tzip jq 'select(.counterparty == "Acme" and .year == 2024) | .entry' corpus.zip); do
  tzip grep --include "$p" 'material adverse change' corpus.zip
done
```

See [docs/scenarios/pdf-corpus-ingest.md](docs/scenarios/pdf-corpus-ingest.md),
[docs/scenarios/pdf-grep-page-pruning.md](docs/scenarios/pdf-grep-page-pruning.md),
and [docs/scenarios/pdf-preflate-recompress.md](docs/scenarios/pdf-preflate-recompress.md)
for end-to-end stories.

**Caveats.** Scanned (image-only) PDFs contribute no full-text
pages — run OCR first if they must be searchable. Preflate
(method 65533) is byte-identical on extract but unknown to
non-tzip readers; serve through `tzip serve` or extract first
when handing the archive to a plain `unzip`-only consumer.

---

## Running tzipd (`tzip daemon`)

`tzip daemon` is the long-lived supervisor around `tzip serve`.
Phase 1 of [#190](https://github.com/twitzelbos/tzip/issues/190):
JSON config file + PID file; a reference systemd unit ships in
`scripts/tzipd.service`.

```
tzip daemon --config /etc/tzipd/config.json --pid-file /run/tzipd.pid
```

### Config schema

Default path `~/.config/tzipd/config.json`, overridable with
`--config`. `serde(deny_unknown_fields)` — a typo errors loud.

```json
{
  "listen": "0.0.0.0:7008",
  "archives": [
    { "path": "/srv/mirror/current.zip" }
  ],
  "protocols": ["tzip-v1", "s3-subset"],
  "threads": 16,
  "read_only": true
}
```

| Key | Default | Meaning |
|---|---|---|
| `listen` | `127.0.0.1:0` | Bind address. `port = 0` picks a free port, printed to stderr. |
| `archives[]` | **required** | List of `{ "path": "...", "password": "..." }`. Phase 1 serves only the first entry; multi-archive URL dispatch is a follow-up. |
| `protocols[]` | `["tzip-v1", "s3-subset"]` | Wire protocols to enable. See [Serving an archive over HTTP](#serving-an-archive-over-http-tzip-serve). |
| `threads` | `8` | Worker thread count. |
| `read_only` | `false` | Force every protocol RO (reject writes). |

### PID file + supervision

`--pid-file <PATH>` writes the daemon PID on startup (refuses to
clobber an existing one) and removes it on clean exit via RAII.
Pairs with systemd's `PIDFile=`, with Synology container
healthchecks, or with a plain `pkill $(cat /run/tzipd.pid)`
teardown.

### Health endpoint

`GET /healthz` on the serve port is always on — see
[Serving an archive over HTTP](#serving-an-archive-over-http-tzip-serve)
for the response shape. Load balancers pull a node out of
rotation when `/healthz` returns 503 (archive missing, snapshot
unopenable, etc.).

For a fleet pattern (HAProxy, blue/green rotation, operator
runbook), see
[docs/scenarios/tzipd-fleet-serving.md](docs/scenarios/tzipd-fleet-serving.md).

**Not yet.** Multi-archive URL dispatch, watch-folder ingestion
from `tzip ingest`, and graceful SIGTERM drain are called out in
`src/cmd/daemon.rs` as follow-ups to #190 phase 1.

---

## Post-quantum cryptography (`tzip keygen`, `tzip sign`)

tzip ships two independent PQ features behind `tzip keygen`:
**hybrid recipient keypairs** (ML-KEM-768 + X25519 + HKDF-SHA256 →
AES-256-GCM — the primitives for recipient encryption) and
**ML-DSA-65 signing keypairs** (FIPS 204, for archive signing).
AES-256 (which `-p` / `--password` already uses) is itself
considered PQ-safe for confidentiality — Grover's algorithm halves
it to 128 bits — so the gap this closes is the *public-key* side.

See [`docs/scenarios/pqc-release-signing.md`](docs/scenarios/pqc-release-signing.md)
for a multi-signer OSS-release walkthrough.

### Signing archives (shipping now)

```
# One-time: each maintainer generates an ML-DSA-65 keypair.
# The private key file is written mode 0600 on Unix.
tzip keygen --sign ml-dsa ./alice.pub ./alice.key
tzip keygen --sign ml-dsa ./bob.pub   ./bob.key

# Per release: each maintainer appends their signature.
# Repeatable --identity on a single run also works for multi-sign.
tzip sign release-v1.2.0.zip --identity ./alice.key
tzip sign release-v1.2.0.zip --identity ./bob.key

# Consumer side: verify. Passes when `.tzip/sig.v1` carries at
# least one signature validating under any supplied public key.
tzip verify release-v1.2.0.zip \
  --signer alice.pub --signer bob.pub
```

Signatures live inside the archive at a sentinel entry
`.tzip/sig.v1` — a small JSON payload:

```json
{
  "version": 1,
  "algorithm": "ml-dsa-65",
  "root_hash": "<hex sha256 over sorted (name, crc32, uncomp_size) + CDR offset+size>",
  "signatures": [
    { "signer_fingerprint": "<8-byte hex>", "signature": "<base64>" }
  ]
}
```

The root hash covers logical content (entries + CDR layout), not
compressed bytes — recompression at a different `-x` level or
round-tripping through `tzip u` keeps the signature valid as long
as every entry's `(name, crc32, uncomp_size)` stays put. Mutating
one entry's content fails verification.

Signing is a **truncate-then-append** rewrite: existing LFHs +
entry bodies stay at their original offsets; only the CDR + EOCD
is re-serialised and the fresh sentinel LFH + body appended. Fast
on large archives — proportional to CDR size, not archive size.

`tzip verify` without `--signer` only checks the v2 manifest
(#188). With `--signer`, both the manifest check and the
signature check must pass for exit 0.

### Recipient encryption

Encrypt once, decrypt with any one of N recipient keys — no shared
passphrase. Primitives, wire format (method `65532`, extra ID
`0x7A69` / `TZIP_PQ_WRAP_EXTRA_ID` in `src/zip/zipformat.rs`), and
the CLI are all in main.

Generate a keypair:

```
tzip keygen --pq-hybrid ./bob.pub ./bob.key
```

Encrypt an archive to one or more recipients:

```
tzip create secret.zip docs/ \
  --recipient alice.pub --recipient bob.pub
```

Decrypt as any listed recipient:

```
tzip cat   secret.zip docs/plan.md --identity bob.key
tzip x     secret.zip --to out/    --identity bob.key
tzip grep  'TODO' secret.zip       --identity bob.key
tzip mount secret.zip /mnt/secret  --identity bob.key    # read-only
```

The per-entry CEK is AES-256-GCM, wrapped per recipient via
ML-KEM-768 + X25519 → HKDF-SHA256. `--recipient` and
`--password` are mutually exclusive on `create`.

Writable PQC mount — pass a mount-time recipient set:

```
tzip mount --write --identity bob.key --recipient bob.pub \
    secret.zip /mnt/secret
```

On unmount, every touched entry is re-wrapped for the
mount-time `--recipient` keys (repeatable; one `--recipient` is
the minimum). Untouched entries pass through the carry path with
their original wrap preserved. This is a *replacement* semantic:
a dirty entry's new wrap is exactly the mount-time recipient set,
even if the original wrap was for a different (super)set. Without
`--recipient`, `--write --identity` is refused up front so a
touched entry can never land back on disk as plaintext Deflate.

macOS FSKit mount with `--identity` is still deferred; use
Linux/FUSE3 or `tzip x --identity` on macOS.

### Cross-tool compatibility

| Reader | Behaviour on a signed archive |
|---|---|
| `tzip verify --signer` | Validates signatures, exit 0/1 |
| `tzip ls` / `tzip cat` / `tzip x` | `.tzip/sig.v1` listed as a normal entry; extraction unchanged |
| `unzip -l` / 7-Zip / macOS Archive Utility | Lists everything; extracts the sentinel as a regular JSON file (ignore it) |

The archive stays spec-conformant. PQ-unaware consumers get the
same archive they would have gotten without signing; PQ-aware
consumers get verification. No fork in the release artifact.

### Crates

Pure RustCrypto, no `liboqs` FFI:

- [`ml-kem`](https://docs.rs/ml-kem) — FIPS 203 KEM primitives (used by the hybrid KEM)
- [`ml-dsa`](https://docs.rs/ml-dsa) — FIPS 204 signing primitives
- [`x25519-dalek`](https://docs.rs/x25519-dalek) — classical half of the hybrid KEM
- [`aes-gcm`](https://docs.rs/aes-gcm), [`hkdf`](https://docs.rs/hkdf), [`sha2`](https://docs.rs/sha2)

Lives under `src/zip/pqc/{mod,kem,sig,keys}.rs` (physically under
`src/zip/` to keep `src/` under deslop-please's `wide-directory`
cap; imported as `crate::pqc::*`).

### Per-entry recipient preservation on writable PQC mounts (#242)

A writable PQC mount (`tzip mount --write --identity`) re-wraps
each dirty entry for the SAME recipient set its original carried,
rather than collapsing every dirty entry to the mount-time
`--recipient` list (the #240 replacement semantics).

Wire format bump: every wrap extra now stores a 16-byte
SHA-256-truncated fingerprint per recipient (v2 format;
readers still accept v1 for pre-#242 archives).

Operator flow:

```bash
# Fingerprints the recipient pubkey + stores it in the system
# keyring (macOS Keychain, Linux Secret Service, Windows Cred Mgr).
tzip keyring import alice.pub
tzip keyring import bob.pub
tzip keyring import carol.pub

# Mount writable. tzip resolves each entry's wrap fingerprints
# against the keyring; on commit, every dirty entry re-wraps for
# its ORIGINAL set.
tzip mount archive.zip /mnt/arch --write --identity alice.key
```

Operators without a system keyring daemon (CI, headless servers)
can still pass `--recipient PUB.pem` explicitly. If any
fingerprint is unresolved, the mount refuses to open and names
the first missing fingerprint — pass `--allow-recipient-narrowing`
to deliberately fall back to the mount-level `--recipient` set
for those entries (narrows per-entry access on commit).

**Legacy v1-format archives.** Archives produced between [#237][pr-237]
and [#243][pr-243] use a v1 wrap format that predates per-recipient
fingerprints. Writable PQC mounts on these archives bail at open
time unless `--allow-recipient-narrowing` is passed, since per-entry
preservation needs v2 metadata. Migrate in-place with:

```
tzip u ARCHIVE --rewrap --identity ME.priv --recipient ALICE.pub [--recipient BOB.pub ...]
```

Body ciphertext is preserved (no decrypt / recompress / re-encrypt);
the CEK is decapsulated with your identity and re-wrapped under the
supplied recipients with v2 framing. Drops any existing archive
signature and `.tzip/*` sidecars (both would go stale — the wrap
extras get new fingerprint bytes, shifting every entry's position).
Re-sign with `tzip sign --algo mldsa-65` after rewrapping if the
archive needs a signature. See the [PQC recipient-encryption
scenario doc](docs/scenarios/pqc-recipient-encryption.md#migrating-v1-archives-to-v2)
for a walked example. S3 / HTTP rewrap is a planned follow-up
([#254][issue-254]).

[pr-237]: https://github.com/twitzelbos/tzip/pull/237
[pr-243]: https://github.com/twitzelbos/tzip/pull/243
[issue-254]: https://github.com/twitzelbos/tzip/issues/254

### Not yet shipped

Called out so operators know what the follow-up PRs will bring:

- **macOS FSKit `--identity`.** Writable PQC mount ships on
  Linux/FUSE3; the FSKit adapter still refuses `--identity`.
- **`slh-dsa`** (FIPS 205, hash-based) behind a feature flag — for
  threat models that dismiss lattice assumptions.
- **HSM** key storage. Hybrid identity keys still live as files
  on disk; the system keyring only stores recipient PUBLIC keys
  (#242). Private key material in TPM / YubiKey / cloud HSM is a
  future PR.
- **X-Wing** adoption. The CFRG X-Wing draft is still at -11 and
  not wire-stable; we're hand-composing ML-KEM + X25519 → HKDF
  ourselves until the RFC finalizes, then swapping in [RustCrypto's
  `x-wing` crate](https://docs.rs/x-wing).

---

## RAG foundation (`tzip chunk`, `tzip resolve`, `tzip embed`, `tzip graphrag`, `tzip ask`)

**Increments 1-4** of a 5-step ladder toward using a tzip archive
as the authoritative, byte-addressable source of truth for
RAG / knowledge-graph pipelines:

- **`tzip://` URI scheme** — citations like
  `tzip://ca:<sha256>#entry=doc.txt&bytes=0-255&line=1-4` name an
  exact byte range in an exact (hash-identified) archive. Round-trips
  through parse + emit; see
  [`tzip-rag/src/uri.rs`](tzip-rag/src/uri.rs).
- **`tzip chunk`** — walks an archive, chunks text / PDF (per-page or
  concat) / code (character), emits deterministic JSONL where every
  line carries `{id, source, text, bytes, line, meta}`. With
  `--with-manifest` the sidecar lands as `.tzip/chunks.v1.jsonl`
  inside the archive via the same atomic `tzip u` path.
- **`tzip resolve`** — given a `tzip://` URI and an `--archive`, hands
  back exactly the bytes it names. Verifies the archive's SHA-256
  against the URI's `ca:` form and verifies `.tzip/sig.v1` root-hash
  integrity + optional `--signer` fingerprint, all skippable under
  `--no-verify`.
- **`tzip embed`** (increment 2) — walks an archive's chunks, produces
  384-dim vectors via a `MockEmbedder` (BLAKE3-seeded, deterministic,
  default) or an OpenAI-compatible API endpoint (any of OpenAI, Together,
  DeepInfra, LM Studio, vLLM, Ollama's `/v1/embeddings` compat path),
  writes a canonical `.tzip/vectors.v1.parquet` sidecar with per-row
  `tzip://` citations. `--with-manifest` injects the parquet into the
  archive; `-o PATH` writes it externally. Opt-in sub-features
  `rag-local-embed` (candle + BGE-small-en-v1.5) and `rag-lancedb`
  (external ANN) are carved out behind feature flags for later.
- **`tzip graphrag ingest`** (increment 3) — bolt-on wrapper around
  Microsoft's open-source Python GraphRAG CLI (`pip install graphrag`
  — not a tzip build dep). Stages chunks under a tempdir, shells out
  to `graphrag index`, rewrites the output `text_units` parquet to
  carry a `source` tzip:// URI column, and injects the six artifacts
  as `.tzip/graphrag/<name>.v1.parquet` sidecars. LLM cost warning:
  GraphRAG burns a lot of tokens; start small.
- **`tzip ask`** (increment 4) — hybrid retrieval over the sidecars
  from increments 2 and 3. Three modes: `vector` (brute-force cosine
  over the in-memory vector slab), `graph` (BFS ego-net around
  substring-matched entities), `hybrid` (union-dedup by URI with
  `--graph-boost` applied to chunks surfaced by both paths). Verifies
  `.tzip/sig.v1` before reading sidecar bytes; cross-checks the chosen
  embedder's model identifier against the vectors sidecar's to refuse
  mismatched combinations. Text and JSONL output; ANSI colors
  auto-strip when piped. Named `ask` because `tzip query` is already
  the inverted-index subcommand.

End-to-end walkthroughs:
[rag-foundation.md](docs/scenarios/rag-foundation.md) (chunk/resolve),
[rag-embeddings.md](docs/scenarios/rag-embeddings.md) (embed),
[rag-lancedb-mirror.md](docs/scenarios/rag-lancedb-mirror.md) (lancedb),
[rag-classify-cluster.md](docs/scenarios/rag-classify-cluster.md) (themes),
[rag-graphrag-ingest.md](docs/scenarios/rag-graphrag-ingest.md) (graph),
[rag-hybrid-query.md](docs/scenarios/rag-hybrid-query.md) (ask),
[rag-incremental-reindex.md](docs/scenarios/rag-incremental-reindex.md)
(re-index only what changed).

```bash
tzip chunk archive.zip --with-manifest
tzip embed archive.zip --with-manifest       # mock backend, no network
tzip embed archive.zip -o vectors.parquet \
    --embedder api --api-url https://api.openai.com/v1/embeddings \
    --api-model text-embedding-3-small --api-key-env OPENAI_API_KEY
tzip graphrag ingest archive.zip \
    --llm-url https://api.openai.com/v1 --llm-model gpt-4o-mini
tzip ask archive.zip "what did Alice write about memory safety"
tzip resolve 'tzip://ca:<sha>#entry=doc.txt&bytes=120-240' --archive archive.zip

# Increment 5: --incremental on all three write paths.
# Idempotent re-runs cost zero LLM credits; drift bails with a clear
# "re-run without --incremental" message on graphrag.
tzip chunk    archive.zip --with-manifest --incremental
tzip embed    archive.zip --with-manifest --incremental
tzip graphrag ingest archive.zip --incremental \
    --llm-url https://api.openai.com/v1 --llm-model gpt-4o-mini
```

All five subcommands live behind the default-on `rag` feature; the
pure-algorithms crate is `tzip-rag/` (workspace member, no tzip-core
dependency). The chunk-set diff primitive is in
`tzip_rag::incremental`; the design and the fast-path semantics for
each `--incremental` flag are documented in the
[design doc](docs/design/tzip-rag-foundation.md).

---

## Mounting archives as a filesystem (`tzip mount`)

`tzip mount <archive> <mountpoint>` serves any ZIP as a read-only
filesystem via FUSE3. Every shell tool — `cat`, `grep`, `ripgrep`,
`vim`, `find`, `git` — works against the mount transparently. Combined
with the S3 reader, you can mount a 100 GB archive from S3 locally and
read individual files out of it without staging anything:

```
mkdir /tmp/mnt
tzip mount s3://my-bucket/huge.zip /tmp/mnt &
cat /tmp/mnt/path/to/entry.log           # Range GETs only the needed bytes
rg PATTERN /tmp/mnt/                     # same, bodies decrypted on access
fusermount3 -u /tmp/mnt                  # unmount (or Ctrl-C the tzip mount)
```

Also works on local files and HTTP URLs:

```
tzip mount out.zip /tmp/mnt &
tzip mount https://example.com/release.zip /tmp/mnt &
```

### Flags

| flag | default | meaning |
|---|---|---|
| `--cache-mb <N>` | 256 | Memory budget for the per-entry decompressed-body LRU cache. Soft limit — one oversized entry won't force a thrash, just briefly exceeds the budget. |
| `--allow-other` | off | Add the `allow_other` FUSE option so other users on the host can read the mount. Needs `user_allow_other` in `/etc/fuse.conf`. |
| `--write` | off | Open the mount read-write. Works on Linux FUSE3 and macOS FSKit (15.4+). See *Writable mounts* below. |
| `-p, --password <PW>` | | AES password for encrypted entries. `--password-file` reads from file. |
| `--no-journal` | off | **Writable Linux mounts only.** Disable the on-disk write-journal that `--write` normally auto-attaches. Opting out gives up Phase-2 crash recovery — a mount that dies before unmount loses its pending edits. |
| `--checkpoint-every <SEC>` | 300 | **Writable Linux mounts only.** Periodic-checkpoint interval in seconds. A background thread auto-commits pending edits every N seconds and rotates the write-journal, so a crash replays at most `N` seconds of work instead of everything since mount. `0` disables (unmount-only commit); values below 10 clamp up to 10. |
| `--read-cache-mb <MIB>` | 1024 | **Writable Linux mounts only.** Size budget for the disk-backed read cache under the session dir — decompressed entry bodies land on disk alongside the journal so repeat reads on large archives skip decompression without thrashing the `--cache-mb` RAM LRU. `0` disables (RAM-only reads). GCs with the session dir on clean unmount. |
| `--replay-journal <DIR>` | | **Recovery mode.** Doesn't mount — reads the write-journal at `<DIR>` and reapplies the recorded mutations against the archive, committing via `tzip u --atomic`. The archive path is read from the journal header; override with `--archive` on the positional slot if you've moved the file. Session dir is deleted on successful commit. |
| `--identity <SK.pem>` | | **PQC decryption.** Hybrid PQC identity key(s) used to decrypt method-65532 entries on read. Repeatable. Combining with `--write` also requires `--recipient` (see below). |
| `--recipient <PUB.pem>` | | **PQC commit re-wrap.** Hybrid PQC recipient public key(s). On a writable PQC mount, used (alongside the system keyring and per-entry preservation from #242) to resolve each entry's original recipient fingerprints so dirty entries re-wrap for their original recipient sets. Pass explicit files here when the keyring daemon isn't available (CI, headless servers). Ignored on read-only mounts and non-PQC archives. |
| `--allow-recipient-narrowing` | off | **Writable PQC mount only (#242).** Opt in to the #240 replacement semantics for any entry whose original wrap carried a recipient fingerprint that couldn't be resolved against `--recipient` files or the system keyring — dirty entries for those slots re-wrap for the mount-level `--recipient` set only, narrowing per-entry access on commit. Without this flag the mount refuses to open when any fingerprint is unresolved. |

### Semantics

- **Default is read-only.** Writes fail with `EROFS` unless you
  pass `--write`.
- **First access decompresses.** The first read of an entry decompresses
  the whole body into RAM; subsequent reads (same entry, any offset) are
  RAM-speed memcpy. The LRU evicts cold entries to stay under `--cache-mb`.
- **AES decryption happens on access** — the password stays in-process
  for the life of the mount. Only entries you actually read get
  decrypted.
- **Unmount** via Ctrl-C on the foreground `tzip mount` or
  `fusermount3 -u <mountpoint>` from another shell.

### Writable mounts (`--write`)

Works on **Linux FUSE3** and **macOS FSKit (15.4+)** with the same
semantics. Opt in with `--write`:

```
tzip mount out.zip /tmp/mnt --write &
echo "edit through the mount" > /tmp/mnt/notes/new.md
rm /tmp/mnt/stale-logs/*.log
mkdir /tmp/mnt/fresh-dir
# Unmount via Ctrl-C on the `tzip mount`, or:
fusermount3 -u /tmp/mnt    # Linux
umount /tmp/mnt            # macOS
```

Semantics (same on both platforms):

- **Single writer per archive (local writable mounts).** On
  `--write` against a local file, tzip takes an exclusive `flock`
  on `<archive>.tzip-mount.lock` **before** opening the archive —
  a second concurrent `tzip mount --write` on the same file fails
  fast instead of racing the journal + commit path. S3 and HTTP
  writable mounts rely on `If-Match` CAS instead (atomic
  server-side swap on commit). Read-only mounts have no shared
  mutable state and take no lock. See
  [#128](https://github.com/twitzelbos/tzip/issues/128).
- **Edits buffer in RAM + persist to an on-disk write-journal.**
  `create`, `write`, `unlink`, `mkdir`, `rmdir`, and `truncate`
  modify an in-RAM dirty set AND append a record to a journal under
  `~/.cache/tzip/mounts/<archive>-<pid>-<ns>-<seq>/` (Linux FUSE3
  only — macOS FSKit stays RAM-only for now). The on-disk archive
  is untouched until commit.
- **Commit happens on unmount AND periodically.** When the session
  ends, the dirty set is replayed through `tzip u` with the backend
  that matches the archive URL: for a local file, atomic rebuild +
  rename (`--atomic`); for `s3://bucket/key.zip`, multipart upload +
  `CompleteMultipartUpload` with `If-Match` CAS for an atomic
  server-side swap. Partial commits can't happen either way. On
  Linux, a background checkpoint thread also auto-commits every 5
  minutes by default (configurable via `--checkpoint-every`), so a
  long-running mount flushes continuously instead of batching
  everything to unmount.
- **A crash before unmount is recoverable.** The journal's session
  dir survives the crash (its `.committed` sentinel wasn't set). Run
  `tzip mount --replay-journal <session-dir>` to reapply the recorded
  ops against the archive and commit. The replay driver prints the
  recover command alongside the session path at mount startup — copy
  it from the terminal history. Opting out with `--no-journal`
  reverts to the RAM-only pre-#128 behaviour (crash loses edits).
- **Supported ops**: create, write, unlink, mkdir, rmdir, truncate,
  **rename** (files, dirs including whole-subtree moves, cross-
  directory), **chmod** (persisted via `external_attr`), and
  **setting mtime** (persisted via DOS date/time). `touch`,
  `cp -p`, `install -m`, and `mv` all do the right thing and
  round-trip through commit.
- **Still not supported**: chown (UID/GID — ZIP has extra fields
  for this but tzip ignores them for now), symbolic links, hard
  links. `chown` is accepted silently so `cp -p` doesn't error,
  but the ownership change doesn't persist.
- **Writable targets:** local files, and `s3://bucket/key.zip` on
  Linux FUSE3 (commit routes through the S3 writer's multipart
  upload + `If-Match` CAS — the live object is swapped atomically
  server-side). `http(s)://host/archive.zip` targets are writable
  when the server is `tzip serve --serve-protocol s3-subset`:
  commit routes through `update_http::run_update_http_serve`
  (download → local update → PUT with `If-Match`; 412 on
  concurrent modification). Phase 3b will add MPU-optimized
  commits so large archives don't need to round-trip every byte.

### Platform support

- **Linux (FUSE3)** — fully working. Install `fuse3` via your package
  manager (`apt install fuse3`, `dnf install fuse3`, etc.).
- **macOS (FSKit, macOS 15.4+)** — fully working after a one-time
  setup. The host build needs Xcode CLI tools (`swiftc`, `codesign`)
  and `--features fskit`. One-time setup:

  ```
  cargo build --release --features fskit
  scripts/build-fskit-bundle.sh                # builds + signs tzip.fs
  ./target/release/tzip mount --install         # approve in System Settings
  ```

  Then day-to-day:

  ```
  tzip mount s3://my-bucket/archive.zip /tmp/mnt &
  rg PATTERN /tmp/mnt/
  umount /tmp/mnt                                # or Ctrl-C the tzip mount
  ```

  **One OS policy gate**. On stock SIP-enabled macOS,
  `OSSystemExtensionManager` only accepts activation requests whose
  host binary is signed with a Developer ID (and whose extension
  bundle is notarized). For local dev without a $99/year Developer
  Program account, enable developer mode:

  ```
  csrutil disable                # from Recovery mode (one-time)
  sudo systemextensionsctl developer on
  ```

  Then ad-hoc-signed builds install. A properly signed + notarized
  distribution build that works on stock macOS is a packaging
  follow-up — not a code change.

### Known limits

- **Inode numbers are stable within one mount session but not across
  remounts.** Shell tools that rely on persistent inodes (very rare)
  will get confused.
- **Concurrent reads of different entries serialise** through a single
  archive-source mutex. A follow-up can pool sources per-mount for
  parallel Range GETs (mirroring `tzip grep --inner-jobs`).
- **Symlinks** aren't surfaced as symlinks (ZIP writer doesn't emit
  them yet). Follow-up.

## TUI mode

`--tui` when stdout is a TTY enables a ratatui alternate-screen
dashboard: overall progress, a live throughput sparkline with peak
MB/s and active-worker count, and one line per compressor worker
showing the file currently being encoded and its instantaneous rate.

```
┌ tzip ─────────────────────────────────────────────────────────────────┐
│ 2.3 GB / 9.1 GB  •  38k / 143k files  •  412 MB/s  •  ETA 0m17s       │
│ [===============================>............................] 25%   │
├ throughput  •  peak 620 MB/s  •  workers 8/10 ────────────────────────┤
│ ▁▂▄▇█▇▆▆▆▆▇▇█▇▆▆▆▅▄▄▃▃▂▂▂▃▄▅▆▆▇▇██▇▇▆▆▆▆▆▅▅▄▄▃▃▂▂▁▁▁▁▁▁▁▁▁▁▁         │
└───────────────────────────────────────────────────────────────────────┘
┌ workers ──────────────────────────────────────────────────────────────┐
│ worker  0: ▶ .../subdir-a/file-001.dat                       511 MB/s │
│ worker  1: ▶ .../subdir-b/file-023.dat                       489 MB/s │
│ worker  2: · idle                                              0 MB/s │
│ ...                                                                   │
└───────────────────────────────────────────────────────────────────────┘
```

In streaming mode the walker doesn't know the total upfront, so the
top row switches to `1.4 GB written • 10k files • 341 MB/s •
discovering…` and the gauge stays at 0% until the walker finishes —
the sparkline and worker rows still show live activity.

Keys: `q` or Esc to signal cancel. Cancel is currently cooperative
— the pipeline finishes in-flight items before exiting.

---

## Benchmarks (`tzip bench`)

`tzip bench` measures tzip against system `7z`, `zip`, and `unzip`
on a reproducible corpus. Three benchmarks: **create**, **extract**,
**list**. External tools that aren't on PATH are skipped (noted in
the header line).

```
# Default: ~50 MB synthetic corpus, 3 iterations, human-readable table.
tzip bench

# ~5 MB corpus, 1 iteration — CI-time sanity check.
tzip bench --quick

# Against your own directory (any contents).
tzip bench --corpus ./my-code -n 5

# JSON lines for scripting / charting.
tzip bench --json | jq -r 'select(.benchmark=="create") | [.tool, .throughput_mib_per_s] | @tsv'

# Just one section.
tzip bench --only extract

# Compare tzip's internal compression methods against each other
# (store / deflate / zstd) on your own corpus. External-tool rows
# are suppressed in this mode.
tzip bench --corpus ./pdfs --methods store,deflate,zstd
```

Output includes **median**, **min**, **max** wall time, **throughput
(MiB/s)**, and for the create section also **output size** and
**compression ratio**. Each tool runs against its own
self-created archive so the extract column reflects the real
end-to-end pipeline, not just the decompressor. The synthetic
corpus is deterministic (seeded PRNG, fixed layout) — rerunning on
the same host gives repeatable numbers.

### What compression to use for PDF archives

`--methods` was added for #180 to get real numbers on the
conventional wisdom "PDFs are already compressed, just use Store."
Numbers from a 36 MiB, 30-file corpus of mixed technical PDFs
(datasheets, manuals, research papers; each ≥100 KiB, ≤5 MiB):

| Method    | Ratio   | Create (median) | Extract (median) |
|-----------|---------|-----------------|------------------|
| `store`   | 100.0 % |          75 ms  |           100 ms |
| `deflate` |  86.1 % |          85 ms  |            82 ms |
| `zstd`    |  85.2 % |          52 ms  |            70 ms |

**Zstd wins on every dimension** — smaller output AND faster create
AND faster extract. The conventional wisdom (`store` for PDFs) was
wrong for this corpus. Deflate adds 1 % of ratio over Zstd but is
~60 % slower on create. For a production PDF archive, prefer
`-m zstd`.

Run on your own PDFs before changing defaults for a project; the
13-15 % extracted savings mostly come from PDF cross-stream
metadata and uncompressed object streams — corpora dominated by
JBIG2-scanned monochrome documents or heavily-DCT-compressed
image PDFs may compress less. #181 explores whether reversible
DEFLATE recompression via `preflate-rs` can push ratio further.

**Caveat on tiny corpora**: `--quick`'s ~5 MB input is below the
regime where tzip's fan-out architecture pays for its thread-pool
startup. Use the default (~50 MB) or `--corpus <big dir>` to see
realistic numbers. CI uses `--quick` as a correctness smoke test,
not a perf claim.

---

## Performance

### Design summary

- **Output preallocation.** At archive open, tzip reserves extents on
  disk via `F_PREALLOCATE` (macOS) / `fallocate(FALLOC_FL_KEEP_SIZE)`
  (Linux) sized to `1.05 × uncompressed_bytes` in batch mode, or 256 MiB
  in streaming mode. Unused tail is trimmed via `ftruncate` at finish.
  Big win on exFAT (single-extent output vs fragmented growth).
- **FS-aware writer buffer.** `BufWriter` capacity defaults to 4 MiB but
  scales up to 16 MiB on exFAT/msdos to align with large clusters, and
  scales with `f_iosize` on other filesystems.
- **Per-file parallelism.** Rayon-sized pool of CPU workers (default =
  physical core count). Each worker owns a `Scratch` with a reusable
  DEFLATE output buffer and cached `libdeflater::Compressor` (no
  per-file allocation).
- **Split reader/CPU pool.** Reader threads (default 2) own the disk;
  CPU threads (default = physical cores) own compression + AES. Bounded
  crossbeam channels backpressure the readers if the CPU or writer
  stalls.
- **Streaming walk.** The directory walker runs on a background thread
  and pipes discovered files into the pipeline as soon as they're found.
  The reader pool starts pulling files before the walk finishes — no
  "sit and wait 5 minutes on cold external cache" phase.
- **Zero-copy for large files.** Files ≥ 1 MiB are `mmap`'d and passed
  as `&[u8]` directly into the compressor. No heap allocation, no
  memcpy through a `Vec`.
- **Single-alloc AES envelope.** The compressed body's `Vec` is grown
  in-place with room for salt+verify prefix and mac suffix; encryption
  happens in-place. One allocation total per encrypted file.
- **Parallel-block DEFLATE for large single-file inputs.** When the
  input is a single file ≥ 8 MiB, tzip auto-splits it into 1 MiB
  chunks, compresses them in parallel via flate2 (zlib-ng backend)
  with `Z_SYNC_FLUSH` between chunks, concatenates. Same trick as
  pigz. Turns a wall-clock single-core bottleneck into an N-core one.
- **AES-CTR counter=1 init.** Skips the dummy-block hack; first
  plaintext block uses counter=1 directly. One fewer AES op per file.
- **Hardware crypto.** `aes` and `sha1` crates dispatch to ARMv8
  crypto extensions on Apple Silicon and to AES-NI + SHA-NI on x86_64
  at runtime via `cpufeatures`. `target-cpu=native` in the release
  profile ensures the accelerated code paths are inlined.
- **`--read-jobs auto`.** Opt-in scaling to `min(cpu_jobs, 8)` when
  the source is on internal NVMe. Default stays at `2` — safe on
  external USB drives where fanning out would just stall.

### Benchmark numbers

M1 Max (10 P-cores), macOS, source and archive on internal APFS SSD:

| workload | baseline | after all opts | speedup |
|---|---|---|---|
| 500 files / 124 MB / DEFLATE default (`--read-jobs 2`) | 0.27s / 263% CPU | 0.30s / 230% | ≈ noise |
| 500 files / 124 MB / DEFLATE (`--read-jobs auto`) | 0.27s | **0.18s / 400%** | **1.5×** |
| 500 files / 124 MB / DEFLATE+AES (`--read-jobs auto`) | 0.47s / 298% | **0.24s / 588%** | **2.0×** |
| 122 MB single file / DEFLATE (parallel-block) | 1.20s / 88% | **0.33s / 540%** | **3.6×** |

Reference: `7z a -tzip -mx=9` on the same 500-file corpus completes in
~2.5s. On DEFLATE+AES with `--read-jobs auto`, tzip is **~10× faster**
than p7zip's wall time on the same hardware.

**`--raw-block` on APFS-on-USB** (M1 Max, USB SSD, large archive with
many small files):

| workload | default VFS | `--raw-block` | speedup |
|---|---|---|---|
| 79 K files / 11.7 GB → 3.3 GB / DEFLATE+AES | 2:52 | **1:26** | **2.0×** |
| 11 K files / 1.7 GB (aged data) / `-m store` | 2:15 | **0:22** | **6.1×** |
| 11 K files / 1.7 GB (fresh copy) / `-m store` | 2:22 | **0:17** | **8.2×** |

Byte-verified byte-identical to the default path via
`scripts/verify-raw-block.sh`. See
[`docs/RAW_BLOCK.md`](docs/RAW_BLOCK.md) for the architecture that
unlocked this (whole-tree metadata prefetch + sharded block cache +
parallel bulk reader with sequential extent-order preads).

### Method-throughput matrix

Same 124 MB / 500-file corpus:

| method | wall time | CPU util | output size |
|---|---|---|---|
| store | 0.59s | 18% | 129 MB |
| deflate `-x 6` | 0.31s | 229% | 51.4 MB |
| bzip2 `-x 6` | 1.71s | 728% | 51.6 MB |
| lzma `-x 6` | 1.27s | 726% | 52.0 MB |
| xz `-x 6` | 1.27s | 742% | 51.3 MB |
| zstd `-x 6` | 0.22s | 68% | 51.3 MB |
| `.7z` solid `-x 6` | 13.04s | 89% | 51.2 MB |

---

## Auto-tuned defaults

At startup tzip probes each source path and the output archive's parent
directory. If any of them lives on **APFS-over-USB** it picks the best
available combo:

- **Running as root + `raw-apfs` feature compiled:** `raw_block=on` +
  `read_jobs=8`. Uses the raw APFS parser to bypass the VFS entirely
  (2-8× faster; see benchmarks above).
- **Otherwise:** the safe VFS combo — `keep_cache=on`, `dispatch_io=on`,
  `read_jobs=4`.

If any path lives on **NTFS-on-macOS** it enables `keep_cache=on`. Any
flag you set explicitly on the command line is left alone.

On **Linux**, tzip checks the block device backing the source (via
`/sys/dev/block/<maj>:<min>`). If it's **rotational or removable** and the
filesystem supports FIEMAP, it enables the extent-order reader
(`raw_block=on`) and drops to `read_jobs=1` for a single clean forward
sweep. On NVMe the reorder is neutral, so it's left off (pass
`--raw-block` to force it). See [`docs/LINUX.md`](docs/LINUX.md).

```
$ sudo tzip out.zip /Volumes/BadDrive/src/
tzip: auto-tuned defaults for APFS-on-USB source (
    keep_cache=on, raw_block=on (root+APFS-on-USB), read_jobs=8).
[...]

$ tzip out.zip /mnt/usb-hdd/src/         # Linux, USB spinning disk
tzip: auto-tuned defaults for Linux source (
    raw_block=on (removable media), read_jobs=1).
[...]
```

Suppress the notice with `-q`. See [Known limitations](#known-limitations)
for what auto-tune does and doesn't cover.

## External-drive tuning

Design goal: never make an external drive worse. The heuristics:

- Reader pool is small by default (2 threads) so multiple threads don't
  contend for the drive's read head or command queue.
- `F_NOCACHE` (macOS) and `POSIX_FADV_DONTNEED` (Linux) applied to file
  reads by default so a multi-GB archive pass doesn't evict the user's
  working set from the page cache. **Disable with `--keep-cache` when
  the drive itself is slow — the page cache is what saves you.**
- Walker sorts entries by path before processing for directory-locality
  reads.
- Streaming walk starts the reader pool immediately — no "walk to
  completion first" phase.

### Recipes

**Internal NVMe SSD (fastest case):**
```
tzip out.zip src/ --read-jobs auto
```

**External USB with exfat filesystem (traditional external drives):**
```
tzip out.zip src/                    # defaults are already right (2 readers)
```

**External USB with APFS filesystem (see warning below):**
```
tzip out.zip src/ --keep-cache --read-jobs 1 --dispatch-io
```

**Network share (SMB, AFP, NFS):**
```
tzip out.zip /Volumes/share/src/ --read-jobs 1 --keep-cache
```

**Deep directory trees with many small files:**
```
tzip out.zip /path/to/trees/ --read-jobs auto --walk-jobs 8
# on macOS the getattrlistbulk walker + openat run automatically
```

---

## macOS-specific fast paths

Enabled by default on `target_os = "macos"`; each can be disabled with the
paired flag for debugging or fallback.

### `getattrlistbulk` bulk walker (`bulk_walker.rs`)

Instead of `readdir` + `stat` per entry, tzip calls
`getattrlistbulk(dirfd, ...)` to retrieve dozens of entries with their
attributes (name, objtype, size) in one syscall. On APFS this collapses
many B-tree lookups into a single kernel call and is what `find(1)` and
Finder use internally.

- Reduces syscall count 10-30× on wide directories
- Preserves the dirfd for the openat path
- Disabled with `--classic-walk` (falls back to jwalk)
- Parses `ATTR_CMN_MODTIME` from the bulk-attribute buffer, so entries
  carry real source-file mtimes end-to-end

### `openat(dirfd, basename)` reader

WorkItems from the bulk walker carry an `Arc<OwnedDirFd>` pointing at the
parent directory. The reader uses `openat(dirfd, basename, O_RDONLY)`
instead of `open(full_path)`, which skips per-component path resolution.
On deep directory trees (5-6 levels) this saves 5-6 metadata lookups
per file open.

### `F_RDADVISE` prefetch hint

After each `open`/`openat`, tzip issues
`fcntl(fd, F_RDADVISE, {ra_offset:0, ra_count:file_size})` to hint the
kernel to prefetch the whole file into the page cache. Fire-and-forget;
failures are ignored. Overlaps read latency with the mmap/compress
setup that follows.

### `dispatch_io_read` alternative reader (`--dispatch-io`)

Small files (<1 MiB) route through GCD's `dispatch_io_read` instead of
POSIX `read()`. The channel takes ownership of the fd, GCD manages the
submission to the I/O worker pool, and the shim (`src/dispatch_shim.c`)
blocks on a `dispatch_semaphore_t` until the read completes. Large files
still use mmap.

The primary win is on USB-MSC transports where GCD can pipeline more
requests to the drive than N blocking threads can. Requires macOS.

### `F_NOCACHE` page-cache bypass

Default on for `read()`-path small files. Blocks read via this fd don't
enter the unified buffer cache, so archiving 10 GB doesn't evict your
working-set data. Disable with `--keep-cache` on slow filesystems where
you'd rather benefit from readahead caching.

### `--raw-block` — raw APFS parser (`raw_apfs.rs`, feature `raw-apfs`)

Bypasses the VFS entirely: opens `/dev/rdiskN` as a block device and
parses the APFS on-disk format directly (via the vendored
[`apfs`](vendor/apfs) crate). File `open()` never happens as far as
the kernel is concerned, so on-access AV hooks
(Sophos/CrowdStrike/SentinelOne/etc.) that intercept via Endpoint
Security see nothing.

Architecture (see [`docs/RAW_BLOCK.md`](docs/RAW_BLOCK.md) for the
full story):

1. **Whole-tree metadata prefetch.** One sequential B-tree walk at
   source open, populates global `oid → InodeVal` and
   `private_id → extents` HashMaps. Every subsequent per-file lookup
   is a hashmap hit — no B-tree work per file.
2. **Sharded 64 MiB block cache** across all reader threads (16
   shards, `parking_lot::Mutex<HashMap>`) so interior B-tree nodes
   are read once and served from RAM.
3. **Bulk reader with sequential extent-order preads.** Reader threads
   split the item list into walker-order chunks, sort each chunk's
   extents by disk offset, coalesce adjacent extents, and pread each
   run in one syscall.
4. **Parallel bulk readers** (default 8 threads). Each has its own
   `ApfsVolume` handle on `/dev/rdiskN` for independent USB queue
   slots.

Access requirements: `/dev/rdisk*` is `root:operator 0640` — run
`sudo tzip …` or add yourself to the `operator` group.

Not supported: FileVault-encrypted volumes (raw reads return
ciphertext). Detected upfront; falls back cleanly to the default VFS
reader with a one-line message.

Auto-enabled when: `raw-apfs` feature compiled + macOS + APFS-on-USB
source + running as root + user didn't explicitly pass
`--raw-block=false`.

---

## Linux-specific fast paths

The compression, AES-256, SHA-1 and CRC paths already accelerate on Linux
through the same runtime CPU-feature dispatch as macOS (AES-NI + SSE4.2 on
x86_64, ARMv8 crypto on aarch64). The `posix_fadvise` /
`FALLOC_FL_KEEP_SIZE` hints in `platform.rs` are the Linux analogs of the
macOS `F_NOCACHE` / `F_PREALLOCATE` calls. On top of that Linux gets two
I/O fast paths. For picking a filesystem for an external USB drive, see
[`docs/USB_FILESYSTEMS.md`](docs/USB_FILESYSTEMS.md).

### `--raw-block` — FIEMAP extent-order reader (`linux_raw.rs`)

The Linux analog to the macOS raw-APFS reader, but no filesystem parser is
needed: the kernel already exposes each file's physical block layout via the
`FS_IOC_FIEMAP` ioctl (`fiemap.rs`). Works on ext4, xfs, btrfs and f2fs.

1. **Probe.** For each file in a window (256 files) tzip issues one FIEMAP
   ioctl to learn its first physical block offset.
2. **Sort.** The window is sorted into ascending disk order.
3. **Sweep.** Files are read in that order through the normal VFS, with
   kernel readahead issued a few files ahead so the drive stays busy.

The result is a monotonic forward sweep of the platters / flash instead of
the seek storm you get from directory-enumeration order. The payoff is on
media where seeks cost — spinning disks and USB-attached drives — exactly
where the macOS `--raw-block` path pays off. On NVMe it's roughly neutral,
so auto-tune only engages it on rotational/removable media.

Unlike the macOS raw-device path, this still reads through the VFS, so it
does **not** bypass `fanotify`-based on-access AV. Defeating enterprise AV
on Linux is a separate problem — get a per-process exclusion. See
[`docs/LINUX.md`](docs/LINUX.md).

### `--io-uring` — deep-queue async reader (`io_uring_src.rs`, feature `io-uring`)

Orthogonal to FIEMAP. The default reader issues one blocking `read()` per
reader thread, so each thread has at most one read outstanding — fine for
spinning media (the extent sweep already serializes it) but it leaves fast
NVMe idle waiting on completions. With `--io-uring` a single reader thread
submits up to 128 reads at once and reaps completions as they land, keeping
the device queue full and saturating NVMe (7 GB/s+).

It composes with `--raw-block`: the window is still sorted into physical
disk order, then submitted to the ring in that order. Requires the
`io-uring` Cargo feature and kernel ≥ 5.6.

```
cargo build --release --features io-uring
tzip out.zip /data/nvme/src --raw-block --io-uring
```

### `--apfs-device` — read an APFS volume with no mount (`raw_apfs.rs`, feature `raw-apfs`)

The same raw-APFS parser that powers macOS `--raw-block` also runs on Linux.
Because the parser reads the on-disk format itself, it needs **no mount and no
Linux APFS driver** — just read access to the device. This is the way to
archive an APFS drive (e.g. a Mac-formatted USB disk) on a Linux box that
can't mount APFS at all.

```
cargo build --release --features raw-apfs
# whole volume:
sudo tzip mac-backup.zip --apfs-device /dev/sda1
# a subtree (in-volume paths):
sudo tzip subset.zip --apfs-device /dev/sda1 /Users/me/Documents
```

- **Whole-volume walk + read come from the parser** (catalog B-tree +
  extents), so directory enumeration works without a mount.
- **FIEMAP does not apply here** — FIEMAP needs a mounted filesystem whose
  kernel driver services the ioctl; an unmounted device (or one mounted via
  read-only apfs-fuse, which doesn't implement fiemap) has nothing to answer
  it. The raw parser is the right tool, and it's also faster (one sequential
  catalog scan up front, then hashmap lookups per file).
- **Access:** the device node is `root:disk 0660`. Run under `sudo`, join the
  `disk` group (`sudo usermod -aG disk $USER`, persistent), or grant a
  temporary ACL (`sudo setfacl -m u:$USER:r /dev/sda1` — note udev can reset
  this when the node is re-created).
- **Not supported:** FileVault / block-layer-encrypted volumes — catalog pages
  are ciphertext at the block layer, so parsing fails up front with a clear
  message.

---

## APFS-on-USB

**tl;dr:** APFS-on-USB *used* to be catastrophically slow for
archivers, because APFS's small-random-metadata pattern hits the
per-command USB-MSC round-trip latency on every B-tree read. With
`--raw-block` (auto-enabled under sudo on macOS builds with the
`raw-apfs` feature), tzip **beats the VFS path by 2-8×** on the same
drive by pre-reading the whole catalog B-tree in one sequential
pass and doing all subsequent lookups from RAM — see the benchmarks
above.

If you can't use `--raw-block` (no sudo, or on FileVault-encrypted
volumes), the safe fallback is auto-tuned by tzip:
`--keep-cache --read-jobs 4 --dispatch-io`. This takes the edge off
but doesn't match `--raw-block` speed.

The classical failure mode when neither is available:
- `dd if=<file> of=/dev/null bs=1m count=200` on an APFS-USB volume
  runs at 3-10 MB/s where exfat on the same hardware runs at
  50-150 MB/s
- `readdir` of a directory with a few thousand files takes 30+ seconds
- Any archiver (p7zip, ditto, WinZip) appears "hung"; the archiver
  isn't the bottleneck, the driver stack + APFS metadata pattern is

Manual override on the fallback path:

```
tzip out.zip src/ --keep-cache --read-jobs 1 --dispatch-io
```

### If you can reformat

Before `--raw-block` existed, we'd have suggested exfat here. With
`--raw-block` in place, staying on APFS is now the better choice on
macOS. Only reformat if you also need to use the drive from
Windows / older systems that can't read APFS.

For Windows-compatibility case: Disk Utility → *physical disk* →
Erase → Format `ExFAT` → Allocation Unit Size `32 KB`. GUID Partition
Map. Then rsync your data back.

---

## Known limitations

- **`.7z` solid is single-threaded** — sevenz-rust 0.6 does not expose
  multi-threaded LZMA2. Use `-m xz` inside a `.zip` for parallelism.
- **Symlinks are not preserved as links** — the ZIP writer has no
  symlink-entry support, so a symbolic link is archived as a *regular
  file whose contents are the link target path* rather than a symlink.
  On extraction you get a small regular file, not a link. This is most
  visible on Unix source trees (and APFS volumes via `--apfs-device`),
  where symlinks are common. Storing proper symlink entries (unix mode
  `S_IFLNK` in the external-attributes field) is a planned follow-up.
- **Cancel is cooperative** — TUI `q` sets a flag; the pipeline
  finishes in-flight work before exiting.
- **`--sort` + AES is not byte-identical** across runs — the random
  salt per entry differs. Deterministic AES output would require
  keying the salt from a stable hash.
- **Windows build is untested** — the macOS fast paths are compiled
  out, but the Windows read path itself hasn't been exercised on a
  real Windows host.
- **No streaming input** — the writer needs a seekable output file
  (patches the local file header sizes; ZIP data descriptors are
  planned but not yet wired via `--streaming`).

---

## Architecture

```
                    ┌──────────────────┐
                    │  Walker          │  jwalk OR getattrlistbulk (macOS)
                    │  (bg thread)     │  streams WorkItems as discovered
                    └────────┬─────────┘
                             │  crossbeam-channel
                             ▼
                    ┌──────────────────┐
                    │  Reader pool     │  default 2 threads
                    │  LocalFsSource   │  posix read | mmap | dispatch_io
                    │  or Dispatch...  │
                    └────────┬─────────┘
                             │  bounded channel (2 × read_jobs)
                             ▼
                    ┌──────────────────┐
                    │  CPU pool        │  N = physical cores
                    │  compress +      │  libdeflater / xz2 / bzip2 / zstd
                    │  AES-256 encrypt │  per-worker Scratch (reused bufs)
                    └────────┬─────────┘
                             │  bounded channel (2 × cpu_jobs)
                             ▼
                    ┌──────────────────┐
                    │  Writer thread   │  single; hand-rolled ZIP writer
                    │  LFH + CDR +     │  ZIP64 fallback; AE-2 extra field
                    │  EOCD (+ ZIP64)  │  UTF-8 name bit; Unix mode
                    └──────────────────┘
```

### Module map

```
src/
├── main.rs             CLI entrypoint (binary shim)
├── lib.rs              re-exports every module so the FSKit cdylib
│                       and integration tests share one tree
├── cli.rs              clap args + per-subcommand Options structs
├── options.rs          CreateOptions & shared flag bag
├── method.rs           compression-method enum + level clamping
├── pipeline.rs         reader/CPU/writer orchestration + Source trait
├── sevenz.rs           .7z solid via sevenz-rust
├── io/                 walker, bulk_walker (macOS), source, progress, tui
├── platform/           F_NOCACHE/F_RDADVISE, dispatch_io, raw_apfs,
│                       linux_raw + fiemap, io_uring_src, dirfd_cache
├── zip/                hand-rolled writer + reader + dos_time + crypto
│                       (AE-2 AES-256 + ZipCrypto) + sentinel + decompress
├── cmd/                read subcommands: ls/cat/x (reader), find, tail,
│                       diff, hash, grep, jq, bench
├── index/              archive-as-database stack: nameidx, termidx,
│                       facets + aggregate, columnar + parquet_prune,
│                       shards, indexcache (Phase 6 disk+RAM LRU),
│                       cdr_cache, query (DuckDB dispatch)
├── update/             local append/rebuild + s3 (multipart append)
├── sources/            remote readers: http, s3, sigv4, s3_list,
│                       s3_write (multipart), multidisk
└── mount/              FUSE3 (Linux) + FSKit (macOS 15.4+) runtime,
                        shared VFS, Keychain integration
```

### `Source` trait

The read path is abstracted:

```rust
pub trait Source: Send + Sync {
    fn read(&self, item: &WorkItem) -> Result<platform::ReadBuf>;
}
```

Write-pipeline implementations today: `LocalFsSource`,
`DispatchIoSource`, `RawApfsSource`, `LinuxRawSource`, `IoUringSource`.
Archive readers (HTTP / S3 Range GETs) live under `src/sources/` and
expose the `Read + Seek` surface the ZIP reader consumes — same seam,
different direction.

---

## Building from source

Standard:

```
cargo build --release
```

The release profile in `Cargo.toml`:
- `opt-level = 3`
- `lto = "thin"`
- `codegen-units = 1`
- `panic = "abort"`
- `strip = "symbols"`

`.cargo/config.toml` sets `-C target-cpu=native` so hardware crypto
instructions (ARMv8 SHA1/AES, x86_64 SHA-NI/AES-NI/AVX2) inline into the
build. Rebuild after moving to a different CPU generation.

macOS-only artifacts:
- `build.rs` compiles `src/dispatch_shim.c` with `-fblocks` and links
  `libSystem` (blocks + libdispatch are built in on Apple)
- `bulk_walker` compiled only on `target_os = "macos"`

Cross-compilation targets have not been exercised. Contributions welcome.

---

## Testing

```
cargo test                    # debug build tests
cargo test --release          # release build tests (recommended pre-commit)
```

Integration tests live under `tests/`, grouped by subsystem:

- `tests/zip/` — `roundtrip`, `update` (append + rebuild, AES
  preservation, crash recovery), `extract_parallel`, `mount`,
  `multidisk`, `zipcrypto`, `hash`.
- `tests/cmd/` — one file per read subcommand: `reader` (ls / cat / x
  across every compression method, zip-slip rejection, AES), `find`,
  `grep` (CDR-side filters, checkpoint/resume, `--exec`, JSON output),
  `jq`, `diff`, `tail`, `bench`.
- `tests/index/` — the archive-as-database index path: `nameidx`,
  `termidx`, `facets` via `aggregate`, `columnar` + autoinfer +
  per-segment, `shards`, `indexcache`, `index_segments`, `cdr_cache`.
- `tests/remote/` — HTTP + S3 Range-GET readers against an in-process
  `tiny_http` mock, plus the `writer_s3` suite that exercises
  multipart-append end-to-end (`tzip u s3://...`).

Roughly 223 tests across 28 files. CI runs them on ubuntu-latest and
macos-latest (see `.github/workflows/ci.yml`).

---

## Design docs

Deeper proposals and in-progress designs live under [`docs/design/`](docs/design/):

- [Elasticsearch feature parity](docs/design/elastic-feature-parity.md) — the roadmap for closing the Elastic-vs-tzip comparison, all phases shipped.
- [tzip-rag foundation](docs/design/tzip-rag-foundation.md) — `tzip://` URI scheme + `tzip chunk` JSONL; shared foundation for the planned vector + knowledge-graph layer.

---

## Attribution & wire-format references

- PKWARE APPNOTE.TXT v6.3.10 (ZIP format)
- WinZIP AES specification (`0x9901` extra field, AE-2 variant)
- `getattrlistbulk(2)` — Apple developer documentation
- Grand Central Dispatch `dispatch_io_read` — Apple developer documentation
- pigz — reference for parallel-block DEFLATE with `Z_SYNC_FLUSH`

---

## License

BSD-3-Clause. See [LICENSE](LICENSE).
