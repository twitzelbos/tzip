# Field researcher syncing a 50 GB archive between laptop and lab

## Scenario

A field researcher gathers data in the field (field recordings, instrument
dumps, GPS tracks, scanned PDFs, Jupyter notebooks). It lives in a single
`corpus.zip` on their laptop, ~50 GB and growing by 1–3 files a day.

The lab server at the university runs the analysis side: nightly
pre-processing jobs, a dashboard that scans the archive for new entries,
and a few collaborators who need read access.

The requirement:
- Collaborators and the analysis job must always see the latest version of
  the archive.
- The researcher wants edits (add a notebook, delete a draft, update a
  measurement CSV) to show up on the lab side within seconds, not "after I
  remember to upload."
- No open inbound ports on the laptop (it's on hotel Wi-Fi / cellular).
- No duplicate copy of the 50 GB sitting idle on the lab side.

## Without tzip + Tailscale

Three options, all bad:

### Option A: `rsync` or `scp` the whole archive after every edit cycle

```sh
rsync -avz corpus.zip researcher@lab.university.edu:/data/
```

50 GB over typical hotel Wi-Fi (~3 Mbyte/s effective upload): ~4 h 40 m.
Over a hotel-grade symmetric gigabit (rare): ~8 min, but you still pushed
the entire corpus to change 200 KB.

Partial `rsync --inplace` helps for small edits, but ZIP's CDR lives at
the end so a one-file append shifts the CDR → `rsync` re-pushes the whole
CDR region (modest savings, not game-changing).

Weekly data volume for a daily editing cadence: **~350 GB uploaded / week**
to transfer **maybe 5 GB of actual change**.

### Option B: put the archive on an S3-backed shared bucket

```sh
aws s3 sync . s3://lab-datasets/corpus/
```

The collaborators read via `aws s3 cp`, the analysis job reads via boto3.
Works, but:

- Every collaborator needs scoped IAM credentials. The researcher becomes
  the IAM admin.
- S3 egress bills: analysis-job scans at ~300 GB/month inside the region
  are free; collaborators reading from laptops outside AWS pay $0.09/GB.
  For a 10 GB corpus scan from a home laptop, **$0.90 per scan** — not
  outrageous, but a surprise when it shows up on the lab's AWS bill after
  the grad students spin it 50× while debugging.
- Edit latency: round-trip to S3 + `aws s3 sync` is ≥30 s even for a small
  file change.

### Option C: Dropbox / Google Drive

50 GB is above the free tier of both, so plan on $10–20/month in storage.
Also both platforms occasionally rename files behind sync and are unfit
for anything programmatic — the analysis job can't `glob` the current
directory shape reliably because Drive's local sync is lazy.

## With tzip + Tailscale (Pattern 1, stacked RW protocols)

Three commands on the researcher's laptop:

```sh
# Join the tailnet (one-time; takes 30 seconds).
tailscale up

# Run tzip serve with all three write-capable protocols.
tzip serve ./corpus.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 \
    --serve-protocol tzip-mpu-v1 \
    --serve-protocol s3-subset &

# Attach Tailscale's HTTPS front end to it.
tailscale serve --https=443 --set-path=/corpus.zip http://localhost:8080
```

On the lab server:

```sh
# Read from the researcher's laptop at full tunnel speed.
tzip ls    https://laptop.your-tailnet.ts.net/corpus.zip
tzip cat   https://laptop.your-tailnet.ts.net/corpus.zip measurements/2026-12-07.csv
tzip grep  https://laptop.your-tailnet.ts.net/corpus.zip -e "anomaly"

# Mount it as a writable filesystem for the analysis job.
tzip mount https://laptop.your-tailnet.ts.net/corpus.zip /data/corpus --write
```

Collaborators (also on the tailnet):

```sh
tzip mount https://laptop.your-tailnet.ts.net/corpus.zip ~/corpus
# Finder / explorer / `ls /data/corpus` shows everything live.
```

### What this costs

| Operation | Bytes moved (approx) | Latency |
|---|---|---|
| `tzip cat` of one 200 KB entry | ~200 KB + CDR (cached after first call) | 1–2 RTTs |
| `tzip grep` across 1,000 JSON entries | ~scan of CDR + bodies that match name glob | O(matches), not O(archive) |
| Researcher edits + saves one notebook via writable mount | 1 tzip-mpu-v1 POST over tunnel (~5 MB for a notebook with embedded images) | Seconds |
| Collaborator reads an updated entry | 1 Range GET (~entry size) | 1 RTT |

**Net: ~5 MB on the wire for the single-notebook edit, vs ~50 GB with
`rsync`, and the lab sees it within seconds of the save.**

### Writes get the fastest protocol per request

The tzip client picks per request:
- **1 file edit → `tzip-mpu-v1` POST**, single round-trip (added in #167).
- **A file ≥ 16 MiB** (long measurement CSV, notebook with embedded data)
  → **resumable chunked upload** (added in #174), so a Wi-Fi drop
  mid-upload picks back up where it left off.
- **A multi-file commit** (unusual for this workflow) → s3-subset MPU
  with server-side UploadPartCopy, so kept bytes never cross the tunnel.

### Crash safety

If the researcher's laptop goes to sleep mid-upload or loses Wi-Fi, the
resumable path's client state (committed offset) is server-side. Reopen
the laptop, resume automatically — no re-upload of bytes the server
already committed.

### No IAM, no credentials

Access to the archive is gated by the tailnet ACL. Add a collaborator:
one line in `tailscale acl.hujson`. Remove them: delete the line.
No AWS keys, no SSH keys, no revocation lists.

## When this doesn't fit

- **Analysis job needs sub-millisecond read latency** (e.g. training a
  model that iterates 100k entries/sec). WireGuard's tunnel adds 5–15 ms
  on home Wi-Fi; dedicate a S3/Lustre layer for the hot loop and use
  Tailscale for the "edit it" path.
- **Researcher's laptop goes offline for weeks.** Collaborators lose
  access for the duration. A hybrid — `tzip serve` on the laptop and a
  periodic `tzip u s3://…` push to a warm-tier S3 bucket from cron —
  gives the best of both.
- **Collaborator count > 50.** Tailscale's free tier covers 100 devices;
  above that budget for a Personal Pro ($10/month) plan.

## Commands at a glance

```sh
# Setup, one-time, on the researcher's laptop
tailscale up
tzip serve ./corpus.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 \
    --serve-protocol tzip-mpu-v1 \
    --serve-protocol s3-subset &
tailscale serve --https=443 --set-path=/corpus.zip http://localhost:8080

# Collaborator reads
tzip ls https://laptop.your-tailnet.ts.net/corpus.zip
tzip cat https://laptop.your-tailnet.ts.net/corpus.zip measurements/2026-12-07.csv

# Lab-side analysis-job mount
tzip mount https://laptop.your-tailnet.ts.net/corpus.zip /data/corpus --write

# Researcher edits a file
vim /data/corpus/notebooks/analysis.ipynb
# → tzip-mpu-v1 POST pushes the one changed file; ~5 MB on the wire
```

## See also

- [Tailscale cookbook](tailscale.md) — reference for the three wire
  protocols stacked here.
- [Writable mounts: editing an archive over a long session](writable-mount-crash-safe.md) — the journal/checkpoint story behind mount `--write`.
