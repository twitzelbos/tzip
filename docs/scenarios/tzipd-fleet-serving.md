# tzipd: running `tzip serve` as a managed daemon behind a load balancer

An ops team runs an internal "dataset mirror" for the data-science org:

- Four tzipd nodes behind an HAProxy, each exposing a pinned archive
  over the `tzip-v1` and `s3-subset` wire protocols
- Archives live on an NFS-backed share; nightly cron swaps one node's
  archive to a newer snapshot
- The load balancer is configured to pull a node out of rotation on
  any health-check failure

Before tzipd (phase 1, #190): `tzip serve` was a foreground process
with no config file, no PID file, no health endpoint. Operators had
a dozen flags on a hand-written systemd `ExecStart=` line and no way
to tell the LB "this node's archive is stale, skip it."

## Without tzip daemon / --healthz

```ini
# /etc/systemd/system/tzip-mirror.service — pre-phase-1
[Service]
ExecStart=/usr/local/bin/tzip serve /srv/mirror/current.zip \
  --listen 0.0.0.0:7008 \
  --serve-protocol tzip-v1 --serve-protocol s3-subset \
  --threads 16 --verbose
Restart=always
```

- No PID file; `systemctl reload` is a hard restart.
- No `/healthz`; the LB has to probe with a real `tzip-v1` request,
  which is noisier (full snapshot open) than a readiness check should
  be, and the response doesn't distinguish "archive missing" from
  "worker thread deadlock".
- The archive path is a flag, which means an archive rotation means
  editing the unit file. Rotation isn't a config change, it's a
  deploy.

## With tzipd + serve --healthz

`tzip daemon` wraps `tzip serve` with:

- A JSON config file (default `~/.config/tzipd/config.json`,
  overridable with `--config`). `serde(deny_unknown_fields)` so a
  typo errors loud instead of silently ignoring a directive.
- A PID file for the init system / container healthcheck. Removed
  on clean exit via RAII; refuses to clobber an existing one.
- Readiness via `GET /healthz` on the serve port — 200 + JSON when
  the archive snapshot opens, 503 + JSON error otherwise.

### Config

```json
// /etc/tzipd/config.json
{
  "listen": "0.0.0.0:7008",
  "archives": [
    { "path": "/srv/mirror/current.zip" }
  ],
  "protocols": ["tzip-v1", "s3-subset"],
  "threads": 16,
  "read_only": true
}
```

### systemd unit

```ini
# /etc/systemd/system/tzipd.service
[Service]
ExecStart=/usr/local/bin/tzip daemon \
  --config /etc/tzipd/config.json \
  --pid-file /run/tzipd.pid
PIDFile=/run/tzipd.pid
Restart=on-failure
User=tzipd
```

### HAProxy health check

```
backend tzip_mirror
  option httpchk GET /healthz
  http-check expect status 200
  default-server check inter 5s fall 2 rise 3
  server mirror-1 10.0.1.11:7008
  server mirror-2 10.0.1.12:7008
  server mirror-3 10.0.1.13:7008
  server mirror-4 10.0.1.14:7008
```

`GET /healthz` returns one of:

```json
// 200 OK
{"status":"ok","archive":"current.zip","uptime_seconds":4817,"protocols":["tzip-v1","s3-subset"],"read_only":true}
```

```json
// 503 Service Unavailable  (NFS stall, archive renamed out from under us, CDR trailer corrupted, etc.)
{"status":"unhealthy","archive":"current.zip","uptime_seconds":4817,"protocols":["tzip-v1","s3-subset"],"read_only":true,"error":"opening archive /srv/mirror/current.zip: No such file or directory"}
```

### Archive rotation without an unit edit

```sh
# On node mirror-2: swap in tomorrow's snapshot
sudo install -o tzipd -m 0644 \
  /srv/incoming/dataset-2026-12-15.zip \
  /srv/mirror/current.zip.new
sudo mv /srv/mirror/current.zip.new /srv/mirror/current.zip

# tzipd re-opens on next request. If the swap left the file briefly
# missing, /healthz returns 503 and HAProxy pulls mirror-2 for the
# `fall 2` interval, then rotates back in on `rise 3` once healthy.
```

No unit-file edit, no systemctl reload, no deploy — just a file
move. The LB handles the narrow window.

## What phase 1 doesn't do yet

Called out in the daemon module docs (`src/cmd/daemon.rs:16`):

- **Multi-archive routing.** The config schema already carries
  `[[archive]]` as an array, but only the first entry is served
  today. Multi-archive URL dispatch is a focused follow-up.
- **Watch-folder ingestion.** `tzip ingest` exists as a subcommand
  (#184), but the daemon doesn't invoke it on inbox events yet —
  phase 2 of #190.
- **Graceful SIGTERM.** Today the daemon exits on SIGTERM with
  whatever default `tiny_http` provides. Proper unblock+drain
  lands with the next PR.

For a single-archive-per-node fleet (the common case for
read-only mirrors), phase 1 is sufficient.

## Scaling pattern

| Nodes | Archive placement | Health behaviour |
|---|---|---|
| 1 | Local SSD | `/healthz` catches "disk full on temp write" even for RO workloads |
| N behind LB | Shared NFS / Ceph | `/healthz` catches NFS stalls; LB drops stale nodes without operator intervention |
| N behind LB, per-node archives | Local SSD, rotated independently | Blue/green: swap one node at a time, verify `/healthz`, LB flips it back in |

## Features at work

- `src/cmd/daemon.rs` — tzipd config loader, PID-file RAII guard (#190 phase 1, commit 0ed8353)
- `src/cmd/serve/mod.rs` `healthz_reply` — JSON payload with status, archive, uptime, protocols (#190 phase 2, commit 6917e57)
- `scripts/tzipd.service` — reference systemd unit shipped in the repo

## Caveats

- `/healthz` opens the snapshot on every probe. For large archives
  this is still cheap (CDR trailer read), but the LB probe interval
  should be seconds, not milliseconds.
- `read_only: true` in the config forces every protocol RO. For
  mixed read/write serves (tzip-mpu-v1, webdav-v1), omit it and
  rely on protocol selection.
- No auth. `tzip serve` is the primitive; run it behind a reverse
  proxy or Tailscale `serve` for anything non-trivial. See the
  [Tailscale cookbook](tailscale.md).

## Related

- [Tailscale cookbook](tailscale.md) — pairing tzipd with tailscale serve / drive / funnel
- [S3 writable mount](s3-writable-mount.md) — different serving model
- Issue #190 (tzipd), commits 0ed8353 (phase 1), 6917e57 (healthz)
