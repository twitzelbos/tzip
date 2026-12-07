# Sharing an S3 dataset with analysts who shouldn't see AWS keys

## Scenario

A small data team hosts a 200 GB tzip corpus on S3 at
`s3://company-datasets/corpus-v4.zip`. The archive gets updated
~weekly (production pipeline re-runs it). Six analysts need read access
to run ad-hoc queries, build dashboards, and pull slices into their
notebooks.

The hard constraint: analysts **cannot** have AWS credentials.

- Security policy: scoped IAM roles for employees are approved
  individually and take a week each. The analysts are a mix of contractors
  and new hires; the IAM-approval backlog alone means half of them
  wouldn't have access for a sprint.
- Audit requirement: the team must produce a quarterly "who accessed
  which S3 object when" report. Doing that per-analyst with IAM is a
  CloudTrail-query nightmare.
- Rotation risk: an analyst's laptop gets stolen; the data team now
  has to rotate credentials on short notice.

## Without tzip + Tailscale

Three options, each with real cost:

### Option A: scoped IAM roles per analyst

Each analyst gets a read-only IAM role bound to the corpus prefix. AWS
charges nothing for the role itself but:

- **Onboarding: one week per analyst** of back-and-forth with the
  security team. Six analysts: ~6 weeks of elapsed calendar time.
- **Revocation: manual.** Every departure triggers an IAM audit.
- **Credential sprawl:** AWS keys show up in `.env` files, CI vars,
  Jupyter notebooks that get committed by mistake.

### Option B: pre-signed URLs that expire

Generate pre-signed `s3://` URLs with 1 h expiry and ship them to the
analysts via Slack:

```sh
aws s3 presign s3://company-datasets/corpus-v4.zip --expires-in 3600
```

Works for one-shot download, but:

- **No Range support** for `tzip cat` — the presigned URL still
  requires auth headers that `tzip cat` can't construct. The
  analyst has to use `aws s3 cp` which pulls the whole 200 GB.
- **Expiry churn**: every 1 h session restart = new URL.
- The analyst's laptop downloads the whole corpus; for quick
  exploratory work (`tzip grep CORPUS_PROD -e "error"`) that's
  **200 GB × 6 analysts = 1.2 TB of S3 egress** per exploratory
  cycle, at $0.09/GB that's **~$108 just for the analysts to poke
  around**.

### Option C: pay for an S3 proxy (nginx + auth plugin)

Set up an auth-proxy on EC2 — nginx with an OAuth plugin, instance
profile reading S3 on the analysts' behalf.

- One more EC2 instance to patch, monitor, scale.
- Still doesn't preserve Range semantics unless configured carefully.
- You're now the proxy's SRE.

## With tzip + Tailscale (Pattern 2: `tailscale drive share` the mount)

One credentialed host does all the S3 I/O. Analysts never see AWS.

```sh
# On one credentialed laptop or VM (the "gateway"):
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...

tzip mount s3://company-datasets/corpus-v4.zip /mnt/corpus \
    --read-cache-mb 8192 &

tailscale drive share corpus /mnt/corpus   # exposes to tailnet
```

Analysts on the same tailnet mount it through their OS's native file
browser (macOS Finder → **Network** sidebar; Linux `davfs2`; Windows
Explorer). From that point on:

```sh
cd /mnt/corpus-remote
tzip grep "error" corpus-v4.zip -e "ERROR" --since 2026-12-01
jupyter notebook   # reads corpus bytes directly over tailnet
```

### What this costs

#### Egress

| Operation | Without tzip | With tzip + tailscale drive |
|---|---|---|
| Analyst scans 10 GB of entries | 10 GB × 6 analysts × $0.09/GB = $5.40 | 10 GB **once** (first analyst), cached on the gateway → 0 for the next 5 |
| Analyst runs `tzip grep` across 1 GB of logs | 1 GB × 6 × $0.09 = $0.54 | ~1 GB once, cached |
| Dashboards poll every 5 min for new entries | 24 × 60 / 5 × CDR-size × 6 = ~340 MB/h | 1 × CDR, cached indefinitely (CDR invalidated only on archive update) |

**Over a month with 50 scan cycles**, Option B egress bill alone is
$5,400+ depending on access pattern. The Pattern 2 bill is ~$1 (one
analyst's initial fetches, the rest cached).

#### Onboarding

| Step | IAM path | Tailscale path |
|---|---|---|
| Add analyst | 1 week (IAM review) | 1 minute (tailscale ACL + share invite) |
| Revoke access | 1 day | 10 seconds |
| Audit "who read X" | CloudTrail queries | Tailscale access logs by node |

#### Operational

- Zero AWS keys on analyst laptops.
- One credentialed gateway host to secure (host-key crypto, screen
  lock, etc.) instead of six.
- Read cache (`--read-cache-mb 8192`) means S3 serves each unique entry
  at most once per gateway restart. Dashboards polling the CDR stay
  warm indefinitely.

## When this doesn't fit

- **Analysts need write access.** `tailscale drive` re-exports are
  read-only. For writes, pair with Pattern 1 instead — serve the
  archive through `tzip serve --serve-protocol s3-subset
  --serve-protocol tzip-mpu-v1` and let analysts PUT back via WebDAV
  or a tzip HTTP write.
- **More than ~20 analysts.** The gateway's read cache helps per-entry
  reads but every analyst still has a `tailscale drive` mount open to
  it. Beyond ~20 concurrent FUSE/WebDAV clients the gateway's open-fd
  count gets interesting; scale up vertically before switching to
  Pattern 1.
- **Analysts outside the tailnet** (clients, external auditors). Use
  Pattern 3 (`tailscale funnel`) for a public-readable projection
  layered on top of the same gateway.

## Commands at a glance

```sh
# Gateway (one credentialed host, one-time)
tailscale up
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...
tzip mount s3://company-datasets/corpus-v4.zip /mnt/corpus \
    --read-cache-mb 8192 &
tailscale drive share corpus /mnt/corpus

# Analyst (any OS, no AWS keys needed)
# macOS: Finder → Network → corpus
# Linux: mount -t drivefs tailscale: /mnt/corpus-remote
# Windows: File Explorer → Network → corpus
cd ~/corpus
tzip grep corpus-v4.zip -e "latest value"
```

## See also

- [Tailscale cookbook](tailscale.md) — reference for `tailscale drive`
  mount patterns.
- [Editing an S3-hosted archive like a local filesystem](s3-writable-mount.md) — the writable variant (Pattern 1 under Tailscale when analysts need write access).
