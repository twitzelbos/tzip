# Tailscale cookbook: `tzip serve` + `tailscale serve` / `drive` / `funnel`

Three natural patterns for exposing a tzip archive across a tailnet
(or to the public internet via Funnel) without opening firewall
ports, provisioning TLS, or re-sharing S3 credentials with every
reader. All three work against today's `tzip serve` (#160) and
`tzip mount` — no Tailscale-specific code in tzip.

## Pattern 1 — tailnet-wide archive hosting via `tailscale serve`

**Shape**: A laptop or NAS holds the archive; other tailnet devices
read (and optionally write) it over WireGuard, with automatic
Let's Encrypt HTTPS and ACL-gated access.

On the host (where the archive lives):

```sh
# Serve read-only to tzip's own HTTP clients (ls / cat / x / grep / mount).
tzip serve ./corpus.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &

# Attach Tailscale's HTTPS front end to it.
tailscale serve --https=443 --set-path=/corpus.zip http://localhost:8080
```

Other tailnet devices:

```sh
tzip ls    https://host.your-tailnet.ts.net/corpus.zip
tzip cat   https://host.your-tailnet.ts.net/corpus.zip some/entry.txt
tzip grep  https://host.your-tailnet.ts.net/corpus.zip -e ERROR
tzip mount https://host.your-tailnet.ts.net/corpus.zip /mnt/corpus
```

**Why**:
- **No port opens.** Transport goes over WireGuard; nothing is
  reachable from outside the tailnet.
- **Free TLS.** Tailscale rotates certs for you.
- **ACL-gated.** `tailscale serve`'s destination is only reachable to
  devices + users your Tailscale ACL grants.
- **Range + If-Match still work.** The Tailscale HTTP proxy preserves
  both, so tzip's remote reader stays single-GET-per-entry with
  snapshot-pinned safety.

### Make it writable: stack `s3-subset` and `tzip-mpu-v1`

To let edits flow from tailnet clients back into the archive, add
the write-capable protocols on the host side:

```sh
tzip serve ./corpus.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 \
    --serve-protocol s3-subset \
    --serve-protocol tzip-mpu-v1 &
```

- A tailnet client's `tzip u https://host.your-tailnet.ts.net/corpus.zip some-file.txt`
  auto-picks the fastest wire protocol: single-POST for small adds,
  resumable chunked PATCH for ≥ 16 MiB, S3-subset MPU + UploadPartCopy
  for mount commits with lots of changes.
- `tzip mount https://host.your-tailnet.ts.net/corpus.zip /mnt/corpus --write`
  works on Linux FUSE3; commits route through the same wire
  protocols automatically.
- Pair with `--read-only` on the server if you want a public-read /
  private-write split via two different ACL rules + two different
  `tailscale serve` paths.

### Make it drag-and-drop from Finder: add `webdav-v1`

For macOS Finder / Windows Explorer / davfs2 users who don't have
tzip installed:

```sh
tzip serve ./corpus.zip --listen 127.0.0.1:8080 \
    --serve-protocol webdav-v1 &
```

The tailnet device then mounts it via Finder → **Go → Connect to
Server** → `https://host.your-tailnet.ts.net/corpus.zip` and
browses / drags / drops files as if it were a normal share.
Advisory `LOCK`/`UNLOCK` is honored across concurrent WebDAV
writers (#175).

## Pattern 2 — mount-and-re-share via `tailscale drive`

**Shape**: One machine holds the S3 credentials and mounts a
remote archive locally; other tailnet devices mount the mountpoint
through their own Tailscale client. The analysts never see the S3
keys.

On the credentialed host:

```sh
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...

tzip mount s3://company-datasets/corpus-v4.zip /mnt/corpus \
    --read-cache-mb 4096 &

tailscale drive share corpus /mnt/corpus    # exposes to tailnet
```

Other tailnet devices (any OS):

- macOS Finder → **Network** sidebar → `corpus`
- Linux: `mount -t drivefs tailscale: /mnt/corpus-remote`
- Windows: File Explorer → Network

**Why**:
- **S3 egress billed once** per unique entry the originating host
  reads, cached in `--read-cache-mb` on local disk. Downstream
  tailnet readers get LAN-speed re-reads with zero additional S3
  cost.
- **Only one credentials footprint.** The analysts' laptops never
  carry AWS keys.
- **Pre-#160 solution — works today.** Doesn't need `tzip serve`
  or any of the HTTP write protocols.

**Caveat**: `tailscale drive` re-exports are read-only. For
writes, pair with Pattern 1 instead — serve the archive through
`tzip serve --serve-protocol s3-subset --serve-protocol tzip-mpu-v1`,
behind `tailscale serve`.

## Pattern 3 — public-internet distribution via `tailscale funnel`

**Shape**: Same as Pattern 1, but reachable from anyone on the
public internet through Tailscale's edge. No self-hosted TLS, no
S3 egress bill, no CDN contract.

On the host:

```sh
tzip serve ./release-v4.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &

tailscale funnel --https=443 --set-path=/release-v4.zip http://localhost:8080
```

Anyone, anywhere:

```sh
tzip ls    https://host.your-tailnet.ts.net/release-v4.zip
curl -r 0-1023 https://host.your-tailnet.ts.net/release-v4.zip/CHANGELOG.md
```

**Why**:
- **No S3 egress.** The archive stays on your machine; readers pull
  through Tailscale's edge network.
- **One-command TLS.** Tailscale issues and rotates the cert.
- **Good fit for small-audience public datasets.** CI artifacts
  shared outside the tailnet, release archives for OSS projects,
  one-shot debug dumps for a vendor support engineer. Tailscale
  Funnel has per-user bandwidth limits documented at
  tailscale.com — check those against your expected download rate
  before wiring it up for a big public release.

## Pattern 4 — no tailnet at all via `tailcat`

**Shape**: [tailcat](https://github.com/tailscale/tailcat) gives
you Tailscale's WireGuard data plane without the control plane —
no `tailscaled`, no Tailscale account, no TUN device, no tailnet
to be part of. Peers exchange a short bearer `tc…` address out of
band and connect via Tailscale's free DERP relays. Pair it with
`tzip serve` for ad-hoc cross-org archive sharing where neither
side has a tailnet (or where you don't want to add each other to
one).

On the host (has the archive):

```sh
tzip serve ./huge.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &

tailcat serve 8080
# → tc1qv...abc (bearer address — share over Signal / in person)
```

On the reader (has only the `tc…` address):

```sh
tailcat forward tc1qv...abc 18080:8080 &

tzip ls    http://127.0.0.1:18080/huge.zip
tzip cat   http://127.0.0.1:18080/huge.zip some/entry.txt
tzip mount http://127.0.0.1:18080/huge.zip /mnt/huge
```

**Why**:
- **tzip's Range-GET economy preserved.** Pulling one 1 KiB entry
  out of a 9 GiB archive costs ~1 KiB over the tunnel (plus a
  cached CDR fetch). The naive alternative — `tailcat cp` of the
  whole archive — downloads all 9 GiB and throws tzip's design
  away. This matters: it's the whole point of the integration.
- **End-to-end WireGuard** without root, VPN install, or TUN
  device.
- **Bearer-secret auth**: the `tc…` address is ephemeral by
  default (new one per `tailcat serve` run), so there's no
  long-lived secret to rotate. For sticky deployments, pass
  `--allow=<nodekey>` to restrict incoming connections to one
  specific peer.
- **NAT traversal for free**: direct UDP where possible, DERP
  fallback when not. Neither side needs port-forward config.

**SSH co-tenant**: the same `tailcat serve --allow=<nodekey>` →
`tailcat forward … 22022:22` pattern also works for ad-hoc SSH
over WireGuard, which some people prefer for running `tzip x`
directly on the far side. Pick whichever matches your workflow;
they don't conflict.

**When NOT to use the naive `tailcat cp` path**: `tailcat`'s
built-in `cp` / `ls` subcommands transfer whole objects.
Downloading `huge.zip` with `tailcat cp` is correct but wastes
tzip's entire value prop. Always pair `tzip serve` + `tailcat
forward` + a tzip HTTP client instead.

### tailcat vs tailscale serve/drive/funnel

| Pattern | Host infra | Reader infra | Auth |
|---|---|---|---|
| 1 (`tailscale serve`) | `tailscaled` + Tailscale account | `tailscaled` + Tailscale account | Tailnet ACLs |
| 2 (`tailscale drive`) | same | same | same |
| 3 (`tailscale funnel`) | same | — | Public; Tailscale Funnel's per-user limits apply |
| 4 (`tailcat`) | `tailcat` binary only | `tailcat` binary only | Bearer `tc…` address + optional `--allow=<nodekey>` |

tailcat sacrifices the named-tailnet UX (no MagicDNS, no
`host.your-tailnet.ts.net`) in exchange for zero control-plane
dependencies. Best for one-off / ad-hoc / cross-org sharing;
for persistent tailnet-internal workflows stick with Patterns 1–3.

## Which pattern fits what

| Audience | Best fit |
|---|---|
| Tailnet-internal, read-only | Pattern 1 (`tailscale serve` + `tzip-v1`) |
| Tailnet-internal, read-write | Pattern 1 stacked with `s3-subset` + `tzip-mpu-v1` |
| Tailnet-internal, drag-drop from Finder / Windows | Pattern 1 with `webdav-v1` added |
| S3-backed archive, shared with people who shouldn't see creds | Pattern 2 (`tailscale drive share` the mount) |
| Occasional public downloads from a small-audience OSS release | Pattern 3 (`tailscale funnel`) |
| Ad-hoc / cross-org, neither side has a tailnet | Pattern 4 (`tailcat forward`) |

## See also

- [`tzip serve` reference in the README](../../README.md#serving-an-archive-over-http-tzip-serve) — full `--serve-protocol` matrix.
- [Writable mounts: editing an archive over a long session](writable-mount-crash-safe.md) — the Pattern 1 RW story in depth.
- [Editing an S3-hosted archive like a local filesystem](s3-writable-mount.md) — for the "I have S3, I want it to look local" direction.
