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

## Related

- [PDF corpus ingest](pdf-corpus-ingest.md) — end-to-end one-command flow
- [Content-addressed dedup](content-addressed-dedup.md) — stackable savings
- [S3 huge archive, single entry out](s3-huge-archive-single-entry.md) — related transfer-cost math
- Issue #181 (preflate), commit 7865d73 (pipeline integration)
