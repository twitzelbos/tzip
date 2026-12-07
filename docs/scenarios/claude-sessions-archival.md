# Archiving Claude Code session logs before pruning

## Scenario

Claude Code writes a full session transcript under
`~/.claude/projects/<slug>/<session-uuid>.jsonl` — every prompt,
response, tool call, and tool result. A single long session can
run to hundreds of MB; across projects and months the whole
`~/.claude/projects/` tree grows into the single-digit GB range.

Claude trims sessions on a schedule. By the time a user realises
they want to re-read a session from three weeks ago (to recover
context, migrate to a new model, or audit what happened in a
production incident), it's gone.

You want:

- A **nightly background job** that appends any new / changed
  session bytes to one tzip archive.
- Only the bytes that **actually changed since yesterday** on the
  wire / in the write — not re-compressing the whole 1 GB tree
  every night.
- **No data loss** between scheduled runs (append-only is fine;
  session `.jsonl` files only grow) and a **fast rollback story**
  when something gets pruned you wanted.
- Zero manual maintenance after install.

## Where the pain is

### Without tzip + a scheduler: three bad options

**Option A — `cp -r ~/.claude/projects/ ~/claude-backups/$(date +%F)/`**

- 1.1 GB × 30 days = **33 GB/month** of mostly-duplicate backup
  tree on disk.
- `cp -r` on a Mac with Spotlight indexing rescans every file in
  the tree even when no bytes changed — stat-heavy, slow on long-
  running sessions.
- Restoring one session means `ls ~/claude-backups/` to find the
  newest copy that has it, then picking the one dated before the
  prune happened. Doable, painful.

**Option B — `rsync -a --link-dest=...` into daily snapshots**

- Fixes the storage bloat via hardlinks (unchanged files aren't
  duplicated on disk).
- But: active session `.jsonl` files change (grow) every day
  while a project is actively worked on, so they *do* duplicate
  — one full copy per snapshot day until the session ends.
- Restoration is still "find the right snapshot, then `cp` out
  the file you want" — manual.

**Option C — `zip -ru archive.zip ~/.claude/projects/` nightly**

- Closer, but Info-ZIP's `-u` recompresses every entry that
  changed size or mtime — same CPU cost per night regardless of
  whether 100 KB changed or 500 MB changed, because info-zip
  streams the full body for each candidate.
- No way to round-trip mode bits + mtime losslessly without
  per-OS quirks.
- No HTTP read path, so an off-laptop backup requires a separate
  tool.

### With tzip: `tzip u` is the exact right primitive

`tzip u ARCHIVE PATHS` was built for this: given an existing
archive and some source paths, it only re-encodes the entries
whose source file's size or mtime changed. Session `.jsonl` files
that haven't been touched since the last run are left byte-identical
in the archive. The new content gets appended.

A typical nightly run on a 1 GB session tree with one active
project:

| Operation | Without tzip | With `tzip u` |
|---|---|---|
| Nightly disk written (rough) | ~33 GB over the month | ~2–3 GB over the month |
| Per-run wall-clock | 10–30 s (cp-based) | 5–10 s |
| Steady-state archive size | 33 GB (cp) / 1-2 GB (rsync hardlinks) | ~500 MB (deflate -x 6) |
| Fetch one session from last week | `find` + `cp` | `tzip x archive.zip --include '*/UUID*'` |
| Fetch from a remote archive | separate sync tool | `tzip cat https://host/archive.zip path/to/session.jsonl` (Range-GET) |

## With tzip + a user-level scheduler

Three artifacts, all small and self-contained, under
[`scripts/`](../../scripts/) of this repo:

- **`claude-sessions-archive.sh`** — the worker. Runs `tzip u` with
  the right flags, rotates the live archive once it exceeds a
  configurable size cap (default 2 GiB), and guards against
  concurrent runs via `flock`/mkdir lock.
- **`claude-sessions-archive.service`** + **`.timer`** — systemd
  user units for Linux. One-shot oneshot service wired to a
  calendar timer with `Persistent=true` so a missed fire (laptop
  asleep) runs on wake.
- **`io.tzip.claude-sessions-archive.plist`** — launchd user
  agent for macOS. Same cadence + wake-fire semantics via
  `StartCalendarInterval`.

The worker is portable: no bash-isms that break on macOS's
system bash, and it tolerates either `stat -c` or `stat -f` for
cross-platform file-size queries.

### Install on Linux (systemd --user)

```sh
mkdir -p ~/.local/bin ~/.config/systemd/user

cp scripts/claude-sessions-archive.sh         ~/.local/bin/
cp scripts/claude-sessions-archive.service    ~/.config/systemd/user/
cp scripts/claude-sessions-archive.timer      ~/.config/systemd/user/

chmod +x ~/.local/bin/claude-sessions-archive.sh

systemctl --user daemon-reload
systemctl --user enable --now claude-sessions-archive.timer

# Sanity-check: run it once right now.
systemctl --user start claude-sessions-archive.service
journalctl --user -u claude-sessions-archive.service -f
```

The timer fires at 03:30 local by default. To change it, edit
`~/.config/systemd/user/claude-sessions-archive.timer`.

### Install on macOS (launchd)

```sh
mkdir -p ~/.local/bin ~/Library/Logs

cp scripts/claude-sessions-archive.sh         ~/.local/bin/
cp scripts/io.tzip.claude-sessions-archive.plist \
     ~/Library/LaunchAgents/

chmod +x ~/.local/bin/claude-sessions-archive.sh

# IMPORTANT: launchd doesn't expand $HOME in plists. Open the
# copied plist and replace every occurrence of /Users/YOU with
# your actual home path. One `sed`:
sed -i '' "s|/Users/YOU|$HOME|g" ~/Library/LaunchAgents/io.tzip.claude-sessions-archive.plist

# Register with launchd.
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/io.tzip.claude-sessions-archive.plist

# Sanity-check: run it once right now.
launchctl kickstart -k gui/$(id -u)/io.tzip.claude-sessions-archive
tail -n 50 ~/Library/Logs/claude-sessions-archive.log
```

The plist fires at 03:30 local by default. To change it, edit
the `StartCalendarInterval` dict in the plist and
`launchctl bootout gui/$(id -u) .../io.tzip.*.plist` +
`bootstrap` to reload.

### Verify it's working

```sh
# How big is the live archive?
ls -lh ~/claude-sessions-archive.zip

# How many session files does it have?
tzip ls ~/claude-sessions-archive.zip | wc -l

# Pull a specific session out.
tzip x ~/claude-sessions-archive.zip \
    --include '*d4b8daa8*' \
    --to ~/recovered-sessions

# Grep across every archived session for a string.
tzip grep ~/claude-sessions-archive.zip -e "some prompt text"
```

## Recovery recipes

### "I want to re-open a pruned session"

```sh
# Find it by UUID (Claude logs session IDs).
tzip ls ~/claude-sessions-archive.zip | grep d4b8daa8

# Pull it to a scratch dir.
tzip x ~/claude-sessions-archive.zip \
    --include '*d4b8daa8*' \
    --to /tmp/recover

# Hand the .jsonl back to Claude Code to resume.
claude --resume /tmp/recover/projects/.../d4b8daa8-...jsonl
```

### "I want to see what I was doing with Claude last Tuesday"

```sh
# Show every session whose .jsonl was modified on 2026-12-02.
tzip find ~/claude-sessions-archive.zip \
    --mtime '2026-12-02' \
    --name '*.jsonl'
```

### "I want to migrate a session to a different model"

```sh
# Extract the transcript and feed it to the new model as context.
# (Model-switching UX is on Claude Code's side; tzip just
#  gives you the full history.)
tzip cat ~/claude-sessions-archive.zip \
    projects/.../d4b8daa8-...jsonl > /tmp/session.jsonl
```

### "Share the archive with another machine via tailnet"

```sh
# On the laptop that runs the timer:
tzip serve ~/claude-sessions-archive.zip --listen 127.0.0.1:8080 \
    --serve-protocol tzip-v1 &
tailscale serve --https=443 --set-path=/claude-sessions.zip http://localhost:8080

# On the other machine:
tzip ls https://laptop.your-tailnet.ts.net/claude-sessions.zip
tzip cat https://laptop.your-tailnet.ts.net/claude-sessions.zip \
    projects/.../d4b8daa8-...jsonl > /tmp/session.jsonl
```

## Configuration

Override any of these via environment variables in the systemd
service / launchd plist — no edits to the worker script needed:

| Variable | Default | What it controls |
|---|---|---|
| `TZIP_BIN` | `tzip` on PATH | Absolute path to the tzip binary. |
| `CLAUDE_PROJECTS_DIR` | `$HOME/.claude/projects` | Source tree. |
| `CLAUDE_ARCHIVE` | `$HOME/claude-sessions-archive.zip` | Live archive path. Can be `s3://bucket/key.zip` — the worker will route through `tzip u`'s S3 writer automatically (atomic via `CompleteMultipartUpload` + `If-Match`). |
| `CLAUDE_ARCHIVE_MAX_BYTES` | `2147483648` (2 GiB) | Once the live archive crosses this, it's renamed `<name>-YYYY-MM.zip` and the next run starts a fresh one. |
| `CLAUDE_ARCHIVE_LOCK` | `${CLAUDE_ARCHIVE}.lock` | Lock path for concurrent-run guard. |

## When this doesn't fit

- **Sessions you want never-to-persist**. If you're using Claude
  Code to work on private material you don't want archived even
  locally, don't install this timer. Alternatively, point
  `CLAUDE_PROJECTS_DIR` at a subset directory containing only
  projects you want persisted.
- **Multi-user machines**. The scripts run as a single user and
  archive that user's `~/.claude/projects/`. For a shared
  machine, run one instance per user account. Don't try to
  consolidate — session logs contain user-specific context.
- **Session logs with secrets in them**. If you accidentally
  pasted an API key into a Claude prompt, it's in the `.jsonl`
  and it ends up in the archive. Rotate the secret; `tzip u
  --delete` the containing entry and re-encode; or encrypt the
  archive at rest with `-p PASSWORD` on the create/update step.

## See also

- [Writable mounts: editing an archive over a long session](writable-mount-crash-safe.md) — the mount-and-edit side of tzip, if you ever want to open the archive as a filesystem and poke around.
- [Resuming an interrupted `tzip u s3://` over a flaky network](s3-resume-flaky-upload.md) — relevant if you point `CLAUDE_ARCHIVE` at an s3:// target for off-laptop backup.
- [Tailscale cookbook](tailscale.md) — the `tailscale serve` + `tzip serve` recipe used in the "share across machines" recovery recipe above.
