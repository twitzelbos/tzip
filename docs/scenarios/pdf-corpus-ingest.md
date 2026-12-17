# PDF corpus: 50,000 research papers in one command

A research group has a decade of literature downloads piled up:

- **~50,000 PDFs**, median 1.4 MB, total ~70 GB
- Mix of arXiv preprints, journal reprints, scanned older papers, and
  conference proceedings on a group NAS
- Duplicates are everywhere — the same DOI has been pulled under
  different filenames by different grad students over the years
- The group wants to **query** the corpus: by year, by venue, by
  author, by keyword in the body text — without standing up Elastic.

The standard answer — "rsync + `pdftotext | grep` + a spreadsheet of
metadata" — takes a weekend to run and a Monday to debug. `tzip
ingest` does the whole pipeline in one command.

## Without tzip

```sh
# One-off metadata harvest
find papers/ -name '*.pdf' -print0 | \
  xargs -0 -n1 -P8 pdfinfo | tee metadata.txt

# Full-text extraction for search
find papers/ -name '*.pdf' -print0 | \
  xargs -0 -n1 -P8 sh -c 'pdftotext "$1" "${1%.pdf}.txt"' _

# Dedup — by hand, with `fdupes` or a custom SHA-256 script
fdupes -r papers/ > dupes.txt

# Search — grep the extracted text tree
grep -rln 'gradient boosting' papers/
```

- `pdfinfo` + `pdftotext` on 50k PDFs: ~4–6 hours wall-clock at 8-way
  parallel on a modern laptop, with ~70 GB of intermediate `.txt`
  files littering the source tree.
- Dedup catches duplicate **files** but not duplicate PDFs stored
  under different filenames (very common with arXiv vs journal
  versions of the same paper — same content, different wrapper
  metadata).
- Search is a full `grep -r` every time — minutes per query, no
  page-level results.
- Nothing is portable: moving the corpus to a colleague's laptop means
  re-running the whole pipeline.

## With tzip

`tzip ingest` walks the input paths, extracts PDF metadata into a
columnar sidecar, builds the per-page full-text index, re-compresses
PDF inner streams (preflate), and content-addressed-dedups bodies —
in one pass:

```sh
tzip ingest corpus.zip ./papers/ --dedup -x 9
# Default-on with the pdf-metadata / pdf-preflate features built:
#   - PDF metadata → .tzip/columnar.v1.parquet (DOI, title, authors, year)
#   - PDF full-text → .tzip/pdf-pages.v1  (per-page term index)
#   - PDF preflate  → inner FlateDecode streams re-deflated at level 9
#     and stored under tzip-native method 65533 (byte-identical extract)
#   - --dedup       → same-SHA256 bodies share one LFH offset (#183)
```

The archive is self-describing: metadata, search index, and bodies
all live inside `corpus.zip`. Hand it to a colleague on a USB drive
and every query below works on their laptop too.

### Query by metadata — body-free

```sh
# What's in the corpus?
tzip query corpus.zip -s "SELECT year, COUNT(*) FROM pdf_paper GROUP BY year"

# Papers from a given venue since 2023
tzip jq 'select(.year > 2023 and .venue == "NeurIPS")' corpus.zip

# How many authors?
tzip aggregate --by authors corpus.zip
```

None of these commands decode a single PDF body — they read the
columnar sidecar. Query latency: tens of milliseconds, independent
of corpus size.

### Full-text search with page-level hits

```sh
# Terms in which papers, on which pages
tzip pdf-search "gradient boosting" corpus.zip
# → papers/2019-friedman.pdf page 3
#   papers/2019-friedman.pdf page 17
#   papers/2023-chen-xgboost.pdf page 1
#   ...

# Cross-check with regex grep, pruned to only the matching pages
tzip grep 'gradient[- ]boosted trees?' corpus.zip
# emits `file.pdf page N: <match>` using .tzip/pdf-pages.v1 to skip
# pages that can't contain the term — whole-corpus regex scans go
# from minutes to seconds.
```

### Dedup savings

After an ingest pass with `--dedup`, `tzip find --duplicates` lists
the clusters that share one LFH offset (i.e. one on-disk body
materialised as N logical entries). In a corpus pulled by multiple
people over a decade, 15–25% body-byte savings is routine, before
preflate:

```sh
tzip find --duplicates corpus.zip
# lfh=0x0003_a7e0 copies=3 shared=4.1MB:
#   papers/arxiv/1906.02762.pdf
#   papers/journal-reprints/jmlr-2019-vaswani.pdf
#   papers/mirrors/attention-is-all-you-need.pdf
```

### Preflate ratio

Most PDFs are already FlateDecode internally, so a naive ZIP wrapper
saves ~0–2%. tzip's preflate (reserved method 65533) decodes each
inner stream, re-deflates at the user-chosen level, and stashes the
original encoder-parameter footprint so extract is byte-identical.
Typical savings on a mixed academic corpus: **8–15% total archive
size**, on top of dedup. See `docs/scenarios/pdf-preflate-recompress.md`
for the economics.

## Scale

| Corpus | Loose files on NAS | `tzip ingest` once + queries |
|---|---|---|
| 50k PDFs, 70 GB raw | ~70 GB + ~70 GB intermediate `.txt` | ~52 GB `corpus.zip` (dedup 15% + preflate 10%) |
| First metadata harvest | 4–6 h (pdfinfo + pdftotext fan-out) | one pass ingest, ~45 min on a laptop SSD |
| "Which 2024 papers mention X?" | `grep -r` across 70 GB | `tzip pdf-search` + `tzip jq` — seconds |
| Share with a colleague | rsync 140 GB + re-run pipeline | `scp corpus.zip` — queries work on arrival |

## Append over time

`tzip ingest` is append-mode when the archive exists, so a monthly
cron adds new papers without rebuilding:

```sh
tzip ingest corpus.zip ./inbox/2026-12/ --dedup -x 9
# existing PDFs skipped by content hash; new ones extend the metadata
# + full-text indexes in place.
```

## Features at work

- `src/cmd/ingest.rs` — one-command walk + extract + index + dedup (#184)
- `src/pdf/metadata.rs` + `schemas/pdf-paper.json` — extractor + schema
- `.tzip/pdf-pages.v1` — per-page full-text segment; drives `pdf-search`
  and `grep` page pruning (#182)
- `.tzip/columnar.v1.parquet` — queryable metadata, read by
  `tzip query` / `tzip jq` / `tzip aggregate`
- `METHOD_TZIP_PDF_PREFLATE = 65533` in `src/zip/zipformat.rs` — the
  reserved storage method for preflated PDF streams (#181)
- Content-addressed dedup via shared LFH offsets (#183)

## Caveats

- `--features pdf-metadata` and `--features pdf-preflate` must be
  built in. Prebuilt release binaries ship with both.
- Preflate is byte-identical on extract; readers that don't know
  method 65533 will refuse the entry with a clear error. Serve
  through `tzip serve` (or extract first) when handing the archive to
  a plain `unzip`-only consumer.
- Scanned (image-only) PDFs contribute no full-text pages. The
  sidecar skips them; `pdf-search` won't hit them. Run an OCR pass
  first if those papers must be searchable.

## Related

- [PDF grep with page pruning](pdf-grep-page-pruning.md) — the grep-side detail
- [Preflate recompression economics](pdf-preflate-recompress.md) — storage math
- [Content-addressed dedup across kept + new entries](content-addressed-dedup.md)
- [The archive IS the database](elastic-replacement.md) — broader pattern
