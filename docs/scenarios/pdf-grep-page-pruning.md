# PDF grep: regulated-industry review across a decade of filings

A compliance team at a mid-cap company holds every quarterly filing,
contract, and regulator letter from the last decade:

- **~180,000 PDFs**, median 320 KB, total ~210 GB
- Stored as a flat directory on a Windows file share, mirrored nightly
  to S3 for audit retention
- Legal asks every few weeks: "Find every document from the Acme
  deal where the phrase 'material adverse change' appears, with the
  page number cited." The team's standard tool is `pdfgrep`.

`pdfgrep` works, but at this scale it re-decodes every PDF on every
query. One review cycle = one coffee, then one lunch, then a long
afternoon waiting.

## Without tzip

```sh
# Full-corpus review on the file share
pdfgrep -r -n -H 'material adverse change' /mnt/filings/ > hits.txt
```

- `pdfgrep` opens each PDF, parses the xref, decodes every content
  stream, runs regex, and emits `file:page:line`. Internally:
  180,000 PDFs × average 18 pages × FlateDecode per page.
- On a 2 GB/s SSD, typical throughput is **150–250 MB/s of PDF
  text-extract** — the content-stream decode is CPU-bound, not
  I/O-bound. Wall-clock for 210 GB: **~20 minutes per query**.
- Over the S3 mirror (`s3fs` or a `pdfgrep` wrapper that `aws s3 cp`s
  each file): add network round-trip per file, 2–4 hours per query.
- Every query redoes the entire scan — no reuse across the week's
  25 related searches.

## With tzip

Build the archive **once** with per-page full-text indexed. Every
future `grep` consults `.tzip/pdf-pages.v1` first and only decodes
pages where the term could appear.

```sh
# One-time build (or `tzip u --pdf-fulltext` to backfill an existing one)
tzip create filings.zip ./filings/ --pdf-fulltext -x 9

# Every subsequent query
tzip grep 'material adverse change' filings.zip
# emits:  filings/2019-Q3/acme-amendment.pdf page 14: ...material adverse change...
#         filings/2020-Q1/acme-side-letter.pdf page 3: ...no material adverse change...
```

### How page pruning works

`.tzip/pdf-pages.v1` is a per-page inverted term index — for each
PDF, which terms appear on which page number. `tzip grep` on a PDF
entry:

1. Looks up the literal tokens of the regex in the sidecar.
2. For each entry, computes the set of **pages** that could match.
   An entry whose 18 pages reduce to 0 matching pages is skipped
   entirely — no body decode, no FlateDecode, no PDF parse.
3. For surviving pages, Range-fetches only those pages' content
   streams and runs the regex.

Regexes without literal tokens (`.*`-only) fall back to full scan;
anything with a literal phrase gets pruned.

### Numbers

Same corpus, same query (`'material adverse change'`):

| Approach | PDFs opened | Pages decoded | Wall clock (local SSD) |
|---|---|---|---|
| `pdfgrep -r` | 180,000 | ~3.2M (every page) | ~20 min |
| `tzip grep` on archive built with `--pdf-fulltext` | ~2,400 (sidecar hits) | ~5,100 (candidate pages only) | **~6 s** |

Three orders of magnitude on the typical query. The sidecar itself
is a few percent of archive size (empirically 2–4% for mixed
contract / filing corpora).

### Over S3 / HTTPS

The same `tzip grep` works against a remote archive — the sidecar is
fetched with one Range GET, and only candidate-page body bytes are
fetched after that. Replacing `pdfgrep` + `s3fs` across the mirror:

| Approach | Network bytes pulled | Wall clock (us-east-1 → laptop) |
|---|---|---|
| `s3fs` + `pdfgrep -r` | ~210 GB | hours |
| `tzip grep s3://bucket/filings.zip` | <200 MB (sidecar + candidate pages) | **tens of seconds** |

### Cross-reference with metadata

Combine with the columnar sidecar (`--pdf-metadata` at create time)
for pre-filtering by date / counterparty before the full-text hit:

```sh
# Only 2019-Q3 Acme-era filings, with term hits
# (jq picks the entries; --include globs restrict grep to that subset)
for p in $(tzip jq 'select(.counterparty == "Acme" and .quarter == "2019-Q3") | .entry' filings.zip); do
  tzip grep --include "$p" 'material adverse change' filings.zip
done
```

## Features at work

- `src/cmd/grep.rs` — regex scan; consults `.tzip/pdf-pages.v1` for
  page pruning on PDF entries (#182 follow-up, commit 002d69b)
- `src/pdf/fulltext.rs` — per-page tokenizer + inverted index
  writer; invoked by `tzip create --pdf-fulltext` or `tzip u
  --pdf-fulltext` (#182)
- The `page N:` output tag is emitted when the sidecar is present
  and skipped on index-less archives (graceful fallback).

## When this DOESN'T help

- **Image-only scanned PDFs.** No extractable text = no sidecar
  entries = no pruning. Run OCR first (then re-ingest).
- **Regexes with no literal token.** `.{1,5}X.{1,5}` can't be
  pruned; falls back to full-body scan. Rewriting to anchor on a
  literal phrase restores the speedup.
- **One-off searches on tiny corpora.** Under ~5,000 PDFs the
  `pdfgrep` wall clock is already a minute or two — the index-build
  cost of `--pdf-fulltext` doesn't pay back.

## Related

- [PDF corpus ingest](pdf-corpus-ingest.md) — building the archive in the first place
- [Log archive grep](log-archive-grep.md) — same idea, non-PDF
- Issue #182 (per-page full-text), commit cde4ccb (grep page pruning)
