# Editing an S3-hosted archive like a local filesystem

A team maintains a 120 GB tzip archive of production assets sitting in
S3 (`s3://company-assets/catalog-v4.zip`). It's the single source of
truth for an asset-management pipeline; production readers always pull
from there. The ops lead wants to edit it like any other directory —
swap a few stale media files, drop renamed items, add fresh exports —
and have the changes land atomically with no half-written state
visible to any live reader.

## Without tzip

The usual S3 editing shape:

```sh
aws s3 cp s3://company-assets/catalog-v4.zip ./local.zip   # ~20 min
unzip local.zip -d ./work                                   # another 10 min
# ... hours of editing ...
cd ./work && zip -r0 ../new.zip .                           # ~40 min
aws s3 cp ../new.zip s3://company-assets/catalog-v4.zip    # ~25 min
```

Add it up:
- **~90 minutes of transfer time per edit cycle.** Pull 120 GB down,
  push it back up — repeatedly, if you realise you missed a file.
- **No concurrency control.** Two engineers editing the archive at
  the same time will lose each other's changes; the second `cp`
  overwrites the first.
- **Transient inconsistency during upload.** A reader that catches
  the archive mid-upload gets a broken ZIP. S3's `PutObject` is
  atomic for small objects but not for multipart uploads, so
  anything over 32 MiB is exposed.
- **No crash safety on the local editing tree.** If the laptop
  dies three hours in, the scratch directory is intact but the
  recovery process is "start the diff from scratch."

## With tzip

`tzip mount s3://… --write` on Linux surfaces the S3-hosted archive
as a regular writable filesystem. Edits route through the existing
S3 writer at commit time — which already does
`CompleteMultipartUpload` + `If-Match: <etag>` for atomic
server-side swap, plus `UploadPartCopy` so kept bytes never cross
your laptop.

```sh
mkdir /mnt/catalog
tzip mount s3://company-assets/catalog-v4.zip /mnt/catalog --write &
# Session banner:
#   tzip mount: write-journal session /home/you/.cache/tzip/mounts/
#     catalog-v4.zip-12345-...
#     (recover via `tzip mount --replay-journal /home/you/.cache/...`)

# Any shell tool works — kernel sees a real FS.
rm /mnt/catalog/legacy/*.heic
cp ./fresh-renders/*.png /mnt/catalog/2026-q4/
mv /mnt/catalog/drafts/v3-rejected.psd /mnt/catalog/trash/
jupyter notebook /mnt/catalog/notebooks/analysis.ipynb

fusermount3 -u /mnt/catalog     # commits via run_update_s3
```

Four things that didn't exist pre-#128 make this safe for an S3
archive specifically:

### 1. Atomic server-side swap on commit

`vfs.commit()` detects the `s3://` archive path and routes to
`update::run_update_s3` instead of the local atomic-rename. That
code already does:

- `CreateMultipartUpload` opens a staging upload id; the live
  object is untouched.
- `UploadPartCopy` ranges copy the kept bytes server-side — never
  cross the laptop.
- `UploadPart` streams new entry bodies and the rebuilt central
  directory.
- `CompleteMultipartUpload` with `If-Match: <original-etag>`
  atomically swaps staging → live. Any race with a concurrent
  writer turns into a clean 412 Precondition Failed; the live
  object is never half-written.

A reader on the production pipeline never sees a mid-edit state.

### 2. Write-journal under the mount session dir

Every mutation (create, write, unlink, mkdir, rmdir, truncate,
chmod, rename) is journaled to
`~/.cache/tzip/mounts/<archive>-<pid>-<ns>-<seq>/journal.v1.jsonl`
with body sidecars for writes. Flushed per-op. A crash loses at
most the in-flight op.

### 3. Periodic checkpoint flushes mid-run

Default every 5 minutes (`--checkpoint-every`), a background thread
does the full staging + `UploadPartCopy` + multipart dance against
the live S3 object. A crash 2h59m into a 3-hour session replays at
most 5 minutes of work on recovery, not the full three hours.

### 4. Resume for interrupted multipart uploads

If the periodic-checkpoint commit itself hits a network hiccup
mid-upload, tzip prints the `UploadId` + the exact
`aws s3api abort-multipart-upload` command for manual cleanup. For
a RESUME instead of abort, grab the `UploadId` from the error
output and re-run the commit externally with
`tzip u --resume-upload-id <ID> --verify-resume s3://…` — see
[`s3-resume-flaky-upload.md`](s3-resume-flaky-upload.md).

## Trade-offs

- **Linux FUSE3 only for writes.** macOS FSKit mount works for
  reads on `s3://` and writes on local paths, but the FSKit
  writable path over S3 is still gated; a follow-up.
- **No HTTP(S) RW.** HTTP has no atomic-swap or If-Match semantics
  in tzip's reader, so `tzip mount https://… --write` still falls
  through to read-only with a stderr warning. Future work tracks a
  `tzip serve` wire protocol ([#126](https://github.com/twitzelbos/tzip/issues/126)).
- **Each checkpoint is a full multipart upload.** Phase 3.2's
  "dirty since last commit" tracking skips idle checkpoints, so
  stalled sessions don't re-upload unchanged bytes. But an active
  session with lots of writes IS doing a real S3 archive rewrite
  every 5 minutes — AWS API call volume and data-transfer egress
  scale with edit rate. Tune `--checkpoint-every` higher for
  bursty workloads.
- **Concurrent mounts on the same archive still race.** The
  `If-Match` CAS catches concurrent commits (second writer gets
  412), but the first writer may have already flushed partial
  work. v1 assumes one writable mount per archive. Use separate
  archives or a coordination layer.

## Features at work

- `src/mount/fuse3.rs` — the writable FUSE3 adapter, now accepting
  `s3://` targets.
- `src/mount/vfs.rs::commit_internal` — scheme-dispatches to
  `update::run_update_s3` for S3 archives.
- `src/mount/journal.rs` + `src/mount/replay.rs` — the write-
  journal and `tzip mount --replay-journal` recovery path, both
  already generalised to carry s3:// URLs in the header.
- `src/update/s3.rs` — the multipart-upload + If-Match CAS commit
  (existing code; mount just routes to it).

## When this DOESN'T fit

- **Live transaction logs.** The periodic checkpoint uploads a
  new composed archive every interval; for workloads with
  thousands of writes per minute, the API call rate and transfer
  volume dwarf what a bare S3 object write would cost.
- **Concurrent writers.** See trade-off #4 above; v1 assumes a
  single `--write` mount per archive.
- **Latency-sensitive reads during a commit.** The checkpoint
  interval briefly stalls FUSE ops while `HashSet::drain` + dirty-
  body clones land; a commit that hits a slow S3 region adds
  seconds of elevated p99 even though reads still return correct
  bytes.

## Rough rule

> If you'd edit the archive for 15+ minutes at a time and want the
> live S3 object to stay readable throughout, use
> `tzip mount s3://… --write`. Atomic server-side swap, journal +
> replay for crash safety, periodic checkpoint to bound crash
> exposure.
