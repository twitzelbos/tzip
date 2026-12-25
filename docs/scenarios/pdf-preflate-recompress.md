# PDF preflate: shrinking an S3-hosted journal catalog

A scientific publisher serves back-catalog PDFs from S3:

- **~420,000 PDFs**, median 2.6 MB, total ~1.1 TB
- Served to a public index via CloudFront in front of S3 Standard
- Half the catalog is accessed less than once a month; a long tail is
  virtually cold but cannot be deleted for archival reasons

The team's first instinct — "wrap them in a ZIP and turn on
compression" — saves close to zero. Nearly every PDF content stream
is already `FlateDecode`-compressed; `deflate -9` on the outer ZIP
adds CPU and shrinks nothing.

tzip's preflate pipeline (reserved method 65533) decodes each inner
FlateDecode stream, re-deflates at a higher level, and stores the
result in a tzip-native wrapper that re-emits the original bytes
on extract.

## Without tzip

```sh
# Baseline: individual .pdf objects on S3 Standard
# 1.1 TB × $0.023/GB-mo = $25.30/month, straight-line

# Trying ZIP compression doesn't help:
zip -9 catalog.zip ./papers/*.pdf
# Ratio on a sample 1 GB: 0.3% — the inner FlateDecode is already
# near-optimal at the libz default (level 6).
```

Even best-case outer-container tricks (zstd-22 over the whole ZIP)
save 1–3% on PDFs: the dense per-stream compression inside the PDF
already consumed the compressible entropy.

## With tzip

```sh
# Build the archive with preflate on; requires --features pdf-preflate
tzip create catalog.zip ./papers/ --pdf-recompress -x 12

# Or, on an existing archive, append + re-encode:
tzip u catalog.zip ./new/ --pdf-recompress
```

Preflate works per inner stream:

1. **Find** the FlateDecode streams in each PDF (header + xref walk).
2. **Decode** each one to the original uncompressed bytes.
3. **Re-encode** with libdeflater at the user-chosen level, capturing
   the encoder-parameter footprint (window bits, match-finder config)
   needed to reproduce the original compressed bytes on extract.
4. **Splice** the new blob back into the PDF, storing the whole
   entry under **method 65533** (`METHOD_TZIP_PDF_PREFLATE`).

Extract is byte-identical: an extracted `paper.pdf` matches the
original SHA-256.

## Ratio on a mixed catalog

Measured on a 1 GB sample from the journal corpus:

| Encoding | Size | vs raw |
|---|---|---|
| Original PDFs (raw, on disk) | 1024 MB | 100% |
| `zip -9` outer container | 1021 MB | 99.7% |
| `tzip create -m deflate -x 12` (no preflate) | 1019 MB | 99.5% |
| `tzip create --pdf-recompress -x 12` | **886 MB** | **86.5%** |

A **13–15% whole-archive reduction** is typical for scientific
PDFs, where the inner streams were encoded at the Acrobat default
(`deflate -6`) and have real headroom at level 12.

For heavily embedded-image-rich PDFs (full-colour figures as
`FlateDecode`-wrapped DCTDecode), savings stay in the 8–10% range —
the DCT portion is already entropy-coded, but the surrounding text
and vector streams still shrink.

## S3 cost impact

| Line item | Before | With `--pdf-recompress` | Savings |
|---|---|---|---|
| S3 Standard storage (1.1 TB) | $25.30/mo | ~$21.90/mo | $3.40/mo |
| CloudFront cache fill (GB) | identical | identical | — |
| Cold-tier migration (GDA 950 GB) | $1.00/TB/mo | ~$0.87/mo | $0.13/mo |

Savings are modest on absolute dollars at 1.1 TB, but scale linearly
with catalog size. At the 50 TB scale a mid-size publisher hits
after a decade of back-catalog ingest, the same 13% reduction is
~$150/month on S3 Standard alone, plus proportional CloudFront
cache-fill reductions.

More importantly: the saved bytes are **real bytes in flight**.
Every CloudFront edge fill, every regional S3 replication hop,
every analyst's full-catalog download transfers 13% less data.

## Cross-tool compatibility

Method 65533 is reserved in the APPNOTE "free for implementations"
range. Behaviour across readers:

| Reader | Behaviour |
|---|---|
| `tzip` (any subcommand) | Transparently decodes to original PDF bytes |
| `tzip serve` → HTTP client | Decodes on-the-fly; the client sees a valid PDF |
| `unzip` / 7-Zip / macOS Archive Utility | Fails with "unsupported compression method 65533" |

For mixed audiences (internal + external consumers who use `unzip`),
either:

- **Serve** the archive via `tzip serve` — external readers get a
  normal HTTP download of a normal PDF, and never see method 65533;
- **Ship a dual archive**: `tzip create --pdf-recompress` for your
  own internal mirror, plain `tzip create` for public download; or
- **Opt out per-run** with `--no-pdf-recompress` on `tzip ingest`.

## Combine with content-addressed dedup

Catalogs often contain the same supplementary-material PDF across
multiple articles. Stack with `--content-addressed` to share LFH
offsets before preflate shrinks what remains:

```sh
tzip create catalog.zip ./papers/ --pdf-recompress --content-addressed -x 12
```

Typical stacked savings on a journal catalog: **18–25%** below raw.
See [Content-addressed dedup](content-addressed-dedup.md).

## Features at work

- `METHOD_TZIP_PDF_PREFLATE = 65533` in `src/zip/zipformat.rs` —
  reserved storage method for preflated PDF payloads
- `src/pipeline.rs` preflate encode / decode hooks (#181 phase 2b)
- Opt-out flags: `--no-pdf-recompress` on `tzip ingest`,
  `-opdf-preflate=false` build-time if you don't want the feature
- Byte-identical round-trip test: `tests/zip/pdf_preflate_roundtrip.rs`

## Caveats

- CPU cost: preflate adds ~1.5–3× the baseline deflate CPU per PDF.
  Fine as a one-time archive build; too slow for a per-request
  pipeline.
- Requires `--features pdf-preflate` at build. Prebuilt release
  binaries ship with it on.
- Not a replacement for `qpdf --linearize` + visual-asset recompression
  if the goal is in-PDF image downscaling — preflate preserves bytes,
  it doesn't re-encode images at a lower quality.

## When a PDF falls through to verbatim (and `--pdf-allow-truncated`)

Preflate works per inner FlateDecode stream. When the decoder refuses
a single stream — most commonly because the stream is malformed per
RFC 1951 — tzip stores *that stream* verbatim and still preflates the
rest of the PDF. You can see the per-stream outcome with
`TZIP_PDF_LOG=1` on stderr:

```sh
TZIP_PDF_LOG=1 tzip create test.zip paper.pdf --pdf-recompress
# ...
# TZIP_PDF_LOG:   stream #4 off=12019929 len=825 → plaintext 114 B, corrections 29 B
# TZIP_PDF_LOG:   stream #5 off=12020905 len=1151106 → verbatim (preflate_decompose: ShortRead...)
# TZIP_PDF_LOG: summary: 6/7 preflated, 1 verbatim fallback
```

### The missing-EOB producers

A specific class of PDFs trips the strict decoder on *every* stream:
the producer emits DEFLATE bytes until the plaintext is encoded and
then stops, without emitting the end-of-block symbol (literal code
256) and without setting `BFINAL=1` on the final block. PDF viewers
accept this because PDF §7.4.4 terminates the stream on the container
`/Length`, not the DEFLATE marker. preflate-rs (correctly, per
RFC 1951) refuses the stream and tzip falls back to verbatim.

Observed in the wild, by `/Producer`:

- **Fonet** (`Fonet, Version=1.0.4944.26895, …`) — .NET XSL-FO
  formatter, every stream has the bug
- **Ghostscript ≤ 9.06** and **ESP Ghostscript 815.x** — varying
  density per PDF; later Ghostscript versions emit EOB correctly
- **PDFlib PLOP 2.x** — Sun-era, `/Length`-reliant
- **Antenna House PDF Output Library ≤ 7**, **cairo 1.16.0**,
  **PageGenie PDFGenerator**, **PDFlib+PDI 9.x** — observed less
  frequently

### The opt-in

```sh
# Default: strict. Broken streams fall back to verbatim per stream.
tzip create catalog.zip ./papers/ --pdf-recompress -x 12

# Opt-in: tolerate missing-EOB on the final block; preserve the
# leftover trailing bits so reconstruct stays byte-identical.
tzip create catalog.zip ./papers/ --pdf-recompress --pdf-allow-truncated -x 12
```

`--pdf-allow-truncated` requires `--pdf-recompress` (clap enforces
this). It's a per-stream decoder relaxation, not a file-level one.

### When it's worth turning on

The honest answer is *rarely*. The flag adds a few bytes of
per-stream metadata to **every** preflated stream in the archive, so
on a corpus where strict mode was already preflating most streams the
overhead washes out any gain from rescuing the few verbatim ones. The
flag only pays for itself when a significant fraction of the corpus
is PDFs where **every** FlateDecode stream has the bug.

A measured example from the corpus that motivated this feature — a
single 468 KB Fonet-produced medical form PDF with 127 inner
FlateDecode streams, every one missing EOB:

| Mode | Archive size | Per-stream outcome |
|---|---|---|
| `--pdf-recompress` (strict default) | 379 KB | 0/127 preflated, 127 verbatim |
| `--pdf-recompress --pdf-allow-truncated` | **109 KB** | 127/127 preflated, 0 verbatim |

Same corpus, re-measured over a ~3,600 PDF mixed tree (mostly
academic papers, data sheets, mixed producers): aggregate archive
size moved by less than 0.3% between strict and lax. The handful of
Fonet-style PDFs shrink dramatically; everything else is a wash.

Rule of thumb: enable only if you know your corpus is dominated by
Fonet, old Ghostscript, PDFlib PLOP 2.x, or the other producers
listed above. For a general catalog, leave it off.

### Correctness and compatibility

- Round-trip is byte-identical either way: `tzip x` reproduces the
  original PDF to the byte, strict or lax. The `TPDF` blob bumps to
  v3 when the feature is used, storing the original 4-byte Adler-32
  verbatim so even producers that wrote a wrong Adler-32 (observed
  on Fonet) still reconstruct exactly.
- Archives written by one mode are read correctly by any build that
  understands blob v3. Archives written at blob v2 are still read.
- The feature piggybacks on an opt-in upstream `preflate-rs`
  (microsoft/preflate-rs#85 at time of writing). Default
  (`allow_truncated_stream = false`) preserves strict RFC-1951
  decoding for all callers who don't ask for it.

## Related

- [PDF corpus ingest](pdf-corpus-ingest.md) — end-to-end one-command flow
- [Content-addressed dedup](content-addressed-dedup.md) — stackable savings
- [S3 huge archive, single entry out](s3-huge-archive-single-entry.md) — related transfer-cost math
- Issue #181 (preflate), commit 7865d73 (pipeline integration)
