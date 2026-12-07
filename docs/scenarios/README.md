# tzip scenarios

Concrete user stories where tzip changes the cost / latency math vs the "just
put the files on the filesystem / S3" default. Each is grounded in features
that already exist in tzip — the commands at the bottom of each story work
today — and in published cloud pricing / disk-level numbers.

- [S3: 500,000 training images — ZIP vs loose objects](s3-training-dataset.md)
- [NAS: 2 million small files on an inode-starved share](nas-small-files.md)
- [Logs: grep across a year of daily archives without rehydrating](log-archive-grep.md)
- [CI/CD: build-artifact distribution for 50 engineers](ci-artifact-distribution.md)
- [Cold storage: Glacier Deep Archive economics for small-file corpora](glacier-deep-archive.md)
- [S3: pulling one 1 KB entry out of a 100 GB archive](s3-huge-archive-single-entry.md) (transfer-cost analysis)
- [The archive IS the database: six Elastic-replacement scenarios](elastic-replacement.md) (Phases 1–7 + 5b)
- [Writable mounts: editing an archive over a long session](writable-mount-crash-safe.md) (Phase-3 crash safety)
- [Resuming an interrupted `tzip u s3://` over a flaky network](s3-resume-flaky-upload.md) (`--resume-upload-id` + `--verify-resume`)
- [Editing an S3-hosted archive like a local filesystem](s3-writable-mount.md) (`tzip mount s3:// --write`)
- [Tailscale cookbook: `tzip serve` behind `tailscale serve` / `drive` / `funnel`](tailscale.md) — reference cookbook
- [Field researcher syncing a 50 GB archive between laptop and lab](tailscale-field-lab-sync.md) (Pattern 1 RW)
- [Sharing an S3 dataset with analysts who shouldn't see AWS keys](tailscale-s3-analyst-reshare.md) (Pattern 2)
- [OSS maintainer distributing release artifacts at zero egress cost](tailscale-funnel-oss-release.md) (Pattern 3)
- [Two orgs collaborating on a shared archive for a day](tailscale-tailcat-adhoc.md) (Pattern 4, tailcat)
- [Archiving Claude Code session logs before pruning](claude-sessions-archival.md) — scripts + systemd/launchd units

Each story covers:
- What the pain looks like without tzip (specific syscalls / API calls /
  dollar amounts).
- The tzip feature(s) that remove it.
- Order-of-magnitude savings backed by real numbers or published pricing.
- The exact `tzip` command lines that implement the solution.

Not a sales pitch; the numbers are specific so you can sanity-check against
your own workload.
