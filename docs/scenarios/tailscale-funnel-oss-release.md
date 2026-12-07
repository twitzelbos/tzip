# OSS maintainer distributing release artifacts at zero egress cost

## Scenario

An open-source project ships a monthly release that bundles:

- The compiled binaries for Linux, macOS (x86_64 + arm64), Windows.
- A `vendor/` tree of license-attribution files and third-party deps.
- A changelog, release notes, and SBOM.

Total size: ~400 MB per release. The project has ~3,000 unique users
per release cycle; a steady 5–10% of them actually download the full
release archive, the rest poke at the release notes or pull one
specific binary.

The maintainer's constraints:
- Zero budget. This is a weekend hobby project; even $5/month in
  cloud bills is "no."
- They don't want to maintain a VPS or a CDN contract.
- Users should be able to pull a specific file (e.g. just the Linux
  binary) without downloading the whole 400 MB.

## Without tzip + Tailscale

### Option A: GitHub Releases

**The default; mostly fine, with caveats.**

- Free, no ops.
- Rate-limited: unauthenticated API calls hit 60/h per IP; a popular
  release day can exhaust that for shared-NAT users.
- No Range support on the release-asset endpoint — users pulling one
  file out of an archive have to download the whole thing.
- No programmatic manifest without a release-metadata parser.

### Option B: S3 bucket with public read

```sh
aws s3 cp release-v1.4.0.zip s3://project-releases/ --acl public-read
```

- **Egress bill**: 3,000 users × 10% × 400 MB × $0.09/GB = **$10.80
  per release**. Monthly releases: $130/year just to distribute.
- Needs an AWS account, IAM policy, bucket lifecycle rules for old
  releases, CloudFront if latency matters.
- Range works, so `tzip cat` of one file is cheap.

### Option C: self-hosted on a cheap VPS

Hetzner CX11 / DigitalOcean $5 droplet with nginx:

- **$5/month = $60/year.** Modest but non-zero.
- You're an SRE for your own CDN now. OS patches, TLS cert rotation
  (cron + certbot), log rotation, uptime monitoring.
- DDoS risk: a bad release day with 10,000 concurrent downloads at
  the CX11's shaped 20 MB/s cap means your release is unavailable for
  hours.

## With tzip + Tailscale (Pattern 3: `tailscale funnel`)

The maintainer's own development laptop serves the archive to the
public internet through Tailscale's edge. Zero infrastructure to
maintain, zero bills, automatic TLS, DDoS buffered by Tailscale's
network.

```sh
# One-time setup on the maintainer's laptop (they probably already
# have Tailscale for their own tailnet-internal work).
tailscale up
tailscale funnel enable   # if not already enabled

# When shipping a release:
tzip serve ./release-v1.4.0.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &

tailscale funnel --https=443 --set-path=/release-v1.4.0.zip http://localhost:8080
```

Anyone, anywhere:

```sh
# Full archive download (if they want everything).
curl -O https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip

# Specific binary only (Range-GET, ~30 MB).
curl -O https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip/bin/linux-amd64/project

# Explore the release without downloading anything.
tzip ls  https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip
tzip cat https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip CHANGELOG.md
```

### What this costs

| Cost category | Without (Option B: S3) | With (Pattern 3: Funnel) |
|---|---|---|
| Egress per release (3,000 users, 10% full download) | $10.80 | $0 |
| Egress per release (3,000 users, mostly Range-GETs for a single binary) | $0 (CloudFront pricing doesn't amortize this far down) | $0 |
| Annual bill (12 releases) | ~$130 | $0 |
| TLS cert management | AWS Certificate Manager or Cloudflare | Tailscale rotates it |
| DDoS / rate-limit handling | Lambda@Edge + WAF rules | Tailscale's edge absorbs most of it |
| Maintainer ops burden | Review AWS console quarterly | None |

### Range-GETs are the payoff

The big win: a user who wants only `bin/linux-amd64/project` pulls
**~30 MB** off the maintainer's laptop, not the full 400 MB. With
`tzip mount`, they can even poke around interactively:

```sh
tzip mount https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip /mnt/release
ls /mnt/release/bin/           # directory listing, no downloads
cat /mnt/release/CHANGELOG.md  # ~5 KB fetched
cp /mnt/release/bin/linux-amd64/project ~/bin/   # 30 MB fetched
fusermount3 -u /mnt/release
```

### Discoverable fingerprint-free releases

Release-note URLs can live in GitHub issues / the project website
without the maintainer having to pre-process the archive:

```markdown
## Release 1.4.0

[Full archive](https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip) (400 MB)
[Just the Linux binary](https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip/bin/linux-amd64/project) (30 MB)
[Changelog](https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip/CHANGELOG.md) (inline-readable)
[SBOM](https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip/sbom.cyclonedx.json)
```

## When this doesn't fit

- **Tailscale Funnel has per-user bandwidth limits.** Current limits
  at tailscale.com; check whether your peak concurrent-download
  pattern fits before relying on this for a "big day" launch. A
  100,000-user Show HN day will blow past Funnel's rate limits;
  fall back to GitHub Releases or S3 + CloudFront for that case.
- **Reliability**: the maintainer's laptop goes to sleep, closes
  with a cable snag, or the Wi-Fi drops. For releases that need
  24/7 availability, serve from a dedicated always-on machine (NAS,
  home server) rather than a laptop.
- **Legal / compliance** (export control, DMCA takedown handling):
  Tailscale Funnel's terms apply; GitHub Releases' terms also apply,
  but the review surface is different. Read both before relying on
  one for a project with regulatory exposure.
- **Large enterprise users** on strict corporate networks may have
  `.ts.net` blocked at egress. Document the GitHub Releases mirror
  as a fallback for those users.

## Commands at a glance

```sh
# One-time
tailscale up
tailscale funnel enable

# Per release
tzip serve ./release-v1.4.0.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &
tailscale funnel --https=443 --set-path=/release-v1.4.0.zip http://localhost:8080

# Users — anywhere on the public internet
curl -O https://maintainer.your-tailnet.ts.net/release-v1.4.0.zip/bin/linux-amd64/project
```

## See also

- [Tailscale cookbook](tailscale.md) — reference for `tailscale funnel` + the Range-GET contract.
- [CI/CD: build-artifact distribution for 50 engineers](ci-artifact-distribution.md) — the enterprise cousin: distribute CI artifacts over a tailnet instead of paying for a shared artifact store.
