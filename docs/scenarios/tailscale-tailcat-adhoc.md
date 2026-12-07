# Two orgs collaborating on a shared archive for a day

## Scenario

Two companies (Acme Corp and Beta Labs) are debugging a shared
customer issue. Acme has the raw telemetry data in a 15 GB tzip
archive on an engineer's laptop; Beta Labs has the diagnostic
tooling. They need to let Beta's on-call engineer pull a few
specific entries out of the archive to reproduce the issue.

Constraints:
- The two companies are not on the same tailnet and don't want to
  add each other to one. Their security teams would need days of
  review for a tailnet overlap, and the whole need is over in 48 h.
- Neither side wants to upload the full 15 GB to anywhere — the data
  is customer-sensitive and SOC 2 requires each transfer to be
  minimal.
- Beta's engineer is behind their corporate NAT; Acme's engineer is
  on a hotel Wi-Fi network. Neither can open inbound ports.
- Acme wants to grant time-bound access: 48 h, then it goes away
  with no cleanup required.

## Without tzip + tailcat

### Option A: Acme uploads the whole archive to a one-off S3 bucket

- Acme pays to upload 15 GB across the hotel's asymmetric Wi-Fi:
  ~2–4 h at typical hotel upload rates.
- Beta pays to download 15 GB: another 1–2 h.
- Both companies now have a copy sitting in S3 that someone has to
  remember to delete (SOC 2 audit item).
- Beta only needed 3 specific files totalling ~80 MB. **100× more
  data moved than necessary.**

### Option B: Beta joins Acme's tailnet temporarily

Security review from Beta's side: minimum 1 week. Issue is over by
then.

### Option C: Acme ships Beta a signed URL

- Signed-URL auth doesn't preserve Range + If-Match correctly through
  most proxies. Beta would have to download the whole file to pull
  out one entry.
- Expiry churn: the two engineers coordinate across time zones; the
  URL expires the moment the first engineer logs off.

### Option D: SSH into Acme's laptop

- Requires Acme to open an inbound SSH port. On hotel Wi-Fi this
  means a reverse tunnel through a jumpbox that neither org owns.
- `scp` of the three files still works but Beta can't explore the
  archive first (`tzip ls`) without extra round-trips.

## With tzip + tailcat (Pattern 4)

Two commands on Acme's laptop:

```sh
tzip serve ./telemetry-2026-12-07.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &

tailcat serve 8080
# Prints: tc1qv9m3...k7sz
```

Acme sends the `tc1qv9m3...k7sz` string to Beta's engineer via
Signal (or Zoom chat / in-person / any sidechannel).

Beta's engineer, inside their corporate NAT:

```sh
tailcat forward tc1qv9m3...k7sz 18080:8080 &

# Browse the archive without downloading it.
tzip ls http://127.0.0.1:18080/telemetry-2026-12-07.zip

# Pull just the three entries they need.
tzip cat http://127.0.0.1:18080/telemetry-2026-12-07.zip \
    traces/edge-cluster-us-east-1.jsonl > local-trace.jsonl

tzip x http://127.0.0.1:18080/telemetry-2026-12-07.zip \
    --to ./pulled-slice \
    --include 'traces/*.jsonl' \
    --include 'logs/edge-cluster-us-east-1/*'
```

### What this costs

| Metric | S3 upload (Option A) | tailcat (Pattern 4) |
|---|---|---|
| Data moved on the wire | 15 GB up + 15 GB down = 30 GB | 80 MB (actual useful payload) |
| Transfer latency | 3–6 h total | Seconds |
| Setup time (Acme side) | 10 min (install awscli, create bucket, upload, share URL) | 30 sec (brew install tailcat, two commands) |
| Setup time (Beta side) | 5 min (download, install awscli) | 30 sec (brew install tailcat, one command) |
| Security review (Beta's org) | None if S3 URL | None (tailcat runs as unprivileged user, no VPN install, no TUN device) |
| Credentials to manage | Signed-URL expiry | Ephemeral `tc...` bearer token |
| Cleanup | Delete S3 bucket, revoke IAM key | Ctrl-C both processes |

**Net: 30 seconds of setup each side, ~80 MB over the wire for what
would have been 30 GB + hours of transfer + a cleanup chore.**

### No tailnet, no account, no VPN install

- `tailcat` does NOT require `tailscaled`, a Tailscale account, or a
  TUN device. Both engineers install the binary (`brew install
  tailcat` / `apt install tailcat` / `go install`) and run it as a
  normal user.
- Transport goes over WireGuard via Tailscale's free DERP relays.
  Direct peer-to-peer where NAT permits, DERP fallback otherwise —
  both engineers are behind NAT but it works regardless.
- No ACL to configure. Auth is "possession of the `tc...` bearer
  string." Set it up out of band through a secure channel.
- Optional `--allow=<nodekey>` on the `tailcat serve` side pins the
  connection to Beta's specific machine if the two engineers want
  nodekey-level auth.

### When the issue is over

```sh
# Acme side: Ctrl-C the two processes.
# Beta side: Ctrl-C tailcat forward.
# Done. No state to clean up.
```

Next run of `tailcat serve` generates a fresh ephemeral `tc...`
string. No accidental long-lived leaks.

## Trade-offs

- **tailcat is newer / less broadly deployed than `tailscaled`.**
  As of this writing, the binary isn't on every Linux distro's
  package manager by default. Document the GitHub release URL so
  the installation step stays frictionless.
- **DERP relay fallback has bandwidth limits.** Direct peer-to-peer
  is the fast path; DERP-relayed transfers are rate-limited (check
  tailscale.com for current numbers). For the 80 MB "pull three
  files" use case, this is fine. For the "pull the whole 15 GB
  through DERP" fallback it would be slow.
- **No named DNS.** The `tc...` bearer string is a connection
  address, not a friendly hostname. For one-off / 48 h workflows
  that's an upside (ephemeral by default); for persistent sharing
  the tailnet-named approach of Pattern 1 is more ergonomic.

## When this doesn't fit

- **Both parties are already on the same tailnet.** Use Pattern 1.
  Named hostnames are nicer than opaque `tc...` strings.
- **The data is very large (hundreds of GB) AND you're on DERP
  fallback**. Direct peer-to-peer works at near-wirespeed; DERP
  relay is rate-limited per-user. If the direct path can't be
  established because of extremely restrictive corporate NATs,
  consider a different approach for a transfer this size.
- **You need HTTPS for client-side compatibility reasons** (e.g.
  a browser-based client). `tailcat forward` is a plain TCP
  tunnel; `tzip cat` over it uses plain HTTP locally. Browser
  clients expecting HTTPS will fail without extra work.

## Commands at a glance

```sh
# Acme side
tzip serve ./telemetry-2026-12-07.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &
tailcat serve 8080
# Share the tc... string with Beta via a trusted sidechannel.

# Beta side
tailcat forward tc1qv9m3...k7sz 18080:8080 &
tzip ls http://127.0.0.1:18080/telemetry-2026-12-07.zip
tzip cat http://127.0.0.1:18080/telemetry-2026-12-07.zip traces/some.jsonl > local.jsonl
```

## See also

- [Tailscale cookbook](tailscale.md) — the four-pattern reference, including the tailcat variant.
- [S3: pulling one 1 KB entry out of a 100 GB archive](s3-huge-archive-single-entry.md) — the same "don't move the whole archive" principle applied to S3 Range-GETs.
