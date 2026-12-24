# Content-addressed dedup: daily snapshots that don't grow linearly

A product-analytics team snapshots per-customer blob exports daily:

- **~140,000 blobs per snapshot**, ~55 GB per day
- ~95% of yesterday's bytes reappear in today's snapshot unchanged
  (same customer, same model artifact, same cached thumbnail)
- Snapshots are kept for 90 days for rollback and audit
- Target: one archive per day on S3 (one object per snapshot keeps
  lifecycle rules simple)

Naive: 55 GB × 90 days = **~5 TB on S3 Standard = $115/month** —
and climbing. Nearly every byte is a duplicate of a byte already on
S3 somewhere.

## Without tzip

Options the team tried:

- **Per-day ZIPs, no dedup.** Simplest; most expensive. $115+/mo
  and growing.
- **Server-side dedup (block-level S3-compatible store).** Requires
  moving off plain S3, or paying for a commercial CAS layer. New
  vendor.
- **Incremental snapshot formats (restic / borg).** Great dedup
  (90%+), but the repository is an opaque chunk store; `aws s3 cp`
  / `aws s3 ls` / Glacier lifecycle don't understand it. Breaks the
  "one snapshot = one object" simplicity.

## With tzip

`--content-addressed` makes entries with the **same SHA-256 body**
share a single Local File Header offset in the archive. On
`tzip u` (append), new entries are deduped against **kept + new**
entries in one pass.

```sh
# Day 1: baseline snapshot
tzip create snap-2026-12-14.zip ./dump-2026-12-14/ \
  --content-addressed --write-sha256

aws s3 cp snap-2026-12-14.zip s3://analytics-snapshots/

# Day 2+: snapshot the fresh dump into the archive from day 1
# (append-mode deduplicates new entries against the ones already there)
cp snap-2026-12-14.zip snap-2026-12-15.zip
tzip u snap-2026-12-15.zip ./dump-2026-12-15/ --content-addressed

aws s3 cp snap-2026-12-15.zip s3://analytics-snapshots/
```

Or, to keep each day as its own archive without per-day duplication
*within* a snapshot:

```sh
tzip create snap-2026-12-15.zip ./dump-2026-12-15/ \
  --content-addressed
```

### S3-side dedup on append

The same pattern works directly against S3, with no local staging:

```sh
tzip u s3://analytics-snapshots/running.zip ./dump-2026-12-15/ \
  --content-addressed
```

`tzip u s3://` does a CompleteMultipartUpload with `If-Match` guard
+ `--content-addressed` shares LFH offsets across kept + new entries
in one pass (#183 follow-up, commit 9df2d4c).

## Dedup clusters, visualised

`tzip find --duplicates` groups entries by **shared LFH offset** —
i.e. it surfaces the clusters the `--content-addressed` build pass
already collapsed. It does NOT independently hash bodies, so a
plain archive with no prior content-addressing reports zero
duplicates by design. Useful for sanity-checking a build and for
spotting unexpected cross-tenant sharing.

```sh
tzip find --duplicates snap-2026-12-15.zip
# lfh=0x0001_b2ac copies=120 shared=1.8GB:
#   tenants/acme/thumbnails/u-00001.webp
#   tenants/acme/thumbnails/u-00002.webp
#   ...
# lfh=0x7fa2_e018 copies=2 shared=940MB:
#   artifacts/model-v12.safetensors
#   artifacts/snapshot-latest.safetensors
```

`shared_body_bytes = comp_size × (copies − 1)` per cluster. JSON
output (`--json`) emits `archive`, `lfh_offset`, `copies`,
`comp_size`, `shared_body_bytes`, `entries`.

## Scale numbers

Same 55-GB/day workload, 90-day retention:

| Scheme | S3 Standard storage | Monthly cost | Notes |
|---|---|---|---|
| Per-day ZIP, no dedup | ~5.0 TB | $115.00 | Linear growth |
| Per-day ZIP, `--content-addressed` (within a day) | ~2.6 TB | $59.80 | Collapses intra-day blob duplication |
| Rolling archive, append daily with `--content-addressed` | ~110 GB | $2.53 | The 95% unchanged bytes share LFH offsets across all 90 days |

The rolling-archive pattern pays off most. Lifecycle rules can
still migrate it to Infrequent Access or GDA like any other S3
object — the archive is still a plain ZIP; readers see a normal
CDR and normal entries (just with repeated LFH offsets, which the
spec permits).

## Reader compatibility

Content-addressed sharing uses standard CDR entries pointing at
shared LFH offsets. Behaviour:

| Reader | Behaviour |
|---|---|
| `tzip` | Fully supported; dedup is transparent |
| `unzip -l` / 7-Zip | Lists every entry correctly |
| `unzip` extract | Works; shared bodies are extracted multiple times to the FS |
| Zip streaming consumers | Same — the LFH is read once per entry reference |

The archive is spec-conformant. Other tools don't know about the
dedup but handle the result fine.

## Features at work

- `src/cmd/create.rs` — `--content-addressed` on create (#183, commit 49ee925)
- `src/cmd/update.rs` — `--content-addressed` on `tzip u` against kept+new (commit 65bf0c5)
- `src/cmd/update_s3.rs` — same semantics against `s3://` targets (commit 9df2d4c)
- `src/cmd/find.rs` `--duplicates` — reports content-addressed clusters (commit d82ce20)
- `src/cmd/ingest.rs` `--dedup` — same mechanism inside the PDF-corpus pipeline

## Caveats

- Sharing is **per archive**. Two separate archives can't share LFH
  offsets with each other — if you shard snapshots into multiple
  files, dedup only happens within each shard.
- If a downstream consumer **rewrites** the archive without passing
  `--content-addressed`, the shared offsets are expanded and the
  dedup is lost. Preserve the flag through any `tzip u` / `tzip
  create` rebuild step in the pipeline.
- SHA-256 collision risk is dismissed by the usual arguments. If
  the deployment context requires cryptographic rigor against a
  motivated collision attack, pair with `--write-sha256` and verify
  on extract rather than trusting the dedup alone.

## Dedup an existing archive in place (#283)

If you already have an archive built without `--content-addressed` —
a scraped PDF corpus, say, where many files are byte-identical under
different paths — `tzip u <archive> --content-addressed` with no new
entries rebuilds the archive with same-SHA256 bodies collapsed.

```sh
tzip u pdfs.zip --content-addressed
# tzip: update mode = rebuild (add 0, replace 0, delete 0, keep 3579)
# tzip u --content-addressed: hashing 3579 kept entries (no --write-sha256 digest in CDR) …
# tzip u: content-addressed dedup saved 2.4 GB (rebuild)
```

- Archives built without `--write-sha256` get their kept entries
  stream-hashed on the fly. For a multi-GB archive this is CPU-bound
  but single-pass: minutes, not hours.
- Archives already carrying SHA-256 extras skip the hash pass and
  go straight to the rebuild.
- Works against `s3://` and `http(s)://` archives too:
  `tzip u s3://bucket/key.zip --content-addressed`. The pre-hash
  pass streams each entry's body over Range GETs (CPU-local, no
  disk spill), then the rebuild is a hybrid
  `UploadPartCopy` + `UploadPart` — consecutive kept bodies copy
  server-side (zero egress), small kept ranges are client-buffered
  and uploaded. The composed object lands atomically via
  `CompleteMultipartUpload`.
- Idempotent: a second `tzip u --content-addressed` against an
  already-deduped archive detects the non-monotonic CDR left by
  the prior rebuild and no-ops rather than attempting a redundant
  (and previously destructive) rebuild.
- Preview before committing: add `--dedup-dry-run` to get the
  "would collapse N bodies" summary without actually rewriting
  anything. Works on the local and s3 paths; useful when you
  want to see egress cost before paying it.

## Related

- [PDF corpus ingest](pdf-corpus-ingest.md) — uses `--dedup` for same effect
- [Writable mount editing](writable-mount-crash-safe.md) — dedup survives checkpoint rewrites
- [S3 resume flaky upload](s3-resume-flaky-upload.md) — append semantics
- Issue #183 (content-addressed dedup), #283 (in-place CAS rebuild)
