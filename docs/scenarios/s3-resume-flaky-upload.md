# Resuming an interrupted `tzip u s3://` over a flaky network

A field engineer is uploading a 10 GB corpus of sensor data to an
S3-hosted tzip archive from a coffee shop. Their MacBook is on
spotty cafe wifi; the uplink drops for 45 seconds somewhere during
the 2 GB UploadPart #27 of the multipart append. The TCP connection
times out and tzip errors out with a partial upload.

## Without tzip

With the usual S3 upload tools, an interrupted multipart upload leaves
you with two choices:

1. **Re-run the whole `s3 cp` from scratch.** 2 GB of wasted bandwidth
   on the parts that already landed, another 10 minutes of upload
   time, potentially another drop mid-flight. Repeat until lucky.
2. **Hand-stitch the upload via raw CLI calls.** `aws s3api list-parts`
   to see what's there, `upload-part` each missing part by number,
   then `complete-multipart-upload` with a hand-crafted part list. Hope
   you compute part boundaries identically to the first run or S3
   rejects the Complete with an opaque `InvalidPart` error.

And in both cases, if you forget about the multipart entirely, the
orphaned parts rack up S3 storage charges silently until a lifecycle
rule catches them.

## With tzip

tzip's `s3://` writer tracks every multipart upload it starts. On
failure, it tries `AbortMultipartUpload` to GC the orphan — AND it
prints the `UploadId` + the exact `aws s3api abort-multipart-upload`
command to stderr so you see it even if auto-abort also fails
(transient 500, IAM strip, etc.).

```
$ tzip u s3://bucket/archive.zip ./big-corpus/
tzip: s3 append — object s3://bucket/archive.zip (12345678 bytes, etag "...") ...
tzip: multipart upload mockupload-ab12cd34 started
tzip: upload-part #1 16 MiB (new tail)
tzip: upload-part #2 16 MiB (new tail)
...
tzip: upload-part #27  — hit network timeout
tzip: aborting multipart upload (upload_id=mockupload-ab12cd34)
tzip: WARNING — AbortMultipartUpload ALSO failed: ...
tzip: orphaned multipart upload on s3://bucket/archive.zip (upload_id=mockupload-ab12cd34)
tzip: S3 will bill for the orphan's part storage until you manually abort it; e.g.
tzip:   aws s3api abort-multipart-upload \
tzip:     --bucket bucket --key archive.zip --upload-id mockupload-ab12cd34
tzip: (or let the bucket's AbortIncompleteMultipartUpload lifecycle rule GC it)
```

Grab the `UploadId` from that message and resume from the next part:

```
tzip u s3://bucket/archive.zip ./big-corpus/ \
    --resume-upload-id mockupload-ab12cd34
```

tzip calls `ListParts(mockupload-ab12cd34)`, sees that parts 1-26 are
already present on the server, and only uploads parts 27-N. If the
network drops again mid-resume, do it again — `--resume-upload-id`
is idempotent as long as the inputs don't change.

## The sharp edge: drifted inputs

A resume is only safe if the LOCAL regeneration of each part would
produce the same bytes S3 already has. Two common ways that invariant
breaks:

- You edited one of the files being added between the first attempt
  and the resume.
- You changed `-m deflate` to `-m zstd` (or any other compression
  / level flag) between runs.

tzip trusts ETags by default. `--verify-resume` adds a spot-check:
for each resumed Phase-B tail part, tzip regenerates the slice
locally, MD5s it, and compares to the ETag `ListParts` reported.
A mismatch aborts BEFORE `CompleteMultipartUpload`, so a drifted
resume fails loudly instead of silently composing a corrupt archive:

```
tzip u s3://bucket/archive.zip ./big-corpus/ \
    --resume-upload-id mockupload-ab12cd34 \
    --verify-resume
```

If verify succeeds, `CompleteMultipartUpload` runs and the archive
is live with no bytes re-uploaded. If it fails, the `UploadId`
sticks around (abort is suppressed on verify-failure specifically
so an operator can investigate) and the error message names the
part number + both MD5s.

## When drift-detection can't help

- **SSE-C / SSE-KMS encrypted buckets.** The server-side ETag is no
  longer `MD5(body)`; it's an opaque identifier tied to the encryption
  key. `--verify-resume` can't compare local MD5 to server ETag in
  that case. Tracked under
  [#123](https://github.com/twitzelbos/tzip/issues/123) — a future
  revision will use the Nov-2026 `GetPart` API to compare raw bytes
  instead of ETags.
- **Phase-A `UploadPartCopy` parts** (server-side copies of the kept
  prefix). These use a different ETag scheme; drift here is already
  caught by the source-ETag `If-Match` guard that runs at session
  open, so `--verify-resume` doesn't re-check.

## Features at work

- `src/update/s3.rs::multipart_append` (also `multipart_rebuild_with_deletes`)
  — the multipart upload driver; passes `resume_upload_id: Option<&str>`
  through to the dispatch.
- `src/update/s3.rs::report_failed_multipart` — surfaces the
  `UploadId` + cleanup command when the auto-abort can't clean up
  the orphan itself.
- `src/sources/s3_write.rs::list_parts` — queries S3 for the parts
  landed under the resuming upload.
- `src/update/s3.rs::verify_tail_part_md5` — the `--verify-resume`
  spot-checker.

## When this DOESN'T fit

- **Single-PUT path (small archives).** `--resume-upload-id` only
  applies to the multipart dispatch. Archives small enough to fit
  in a single `PutObject` (<= 32 MiB composed total) take a
  different code path that doesn't fragment into parts — a failure
  there just re-tries the whole PUT, which is fast anyway.
- **Delete-and-add with a drifted archive.** `--resume-upload-id`
  resumes PHASE-B tail uploads (new entries) only. If the original
  archive changed server-side between the first run's open and the
  resume, the Phase-A `UploadPartCopy` ranges would reference stale
  bytes — tzip's `If-Match: <source-etag>` guard catches that at
  session open and refuses to resume.

## Rough rule

> If you've burned more than one minute uploading parts before an
> interruption, resume with `--resume-upload-id`. Add `--verify-resume`
> if ANYTHING about the input files or compression flags might have
> changed between runs. Save the `aws s3api abort-multipart-upload`
> line tzip printed in case you give up on the resume.
