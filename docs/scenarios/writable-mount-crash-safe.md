# Writable mounts: editing an archive over a long session

A researcher / analyst has a 50 GB tzip archive on an external drive:
field recordings, instrument dumps, structured CSVs, scanned PDFs,
Jupyter notebooks. They want to edit some notebooks, add fresh
measurements, delete stale drafts, and rename a few things — then
unmount and trust that every change persisted.

## Without tzip

With a traditional ZIP / tar, the editing shape is:

```
tzip x archive.zip --to /scratch/work
# ... hours of editing ...
tzip create archive.zip.new /scratch/work
mv archive.zip.new archive.zip
```

- **~500 GB of scratch I/O** on a 50 GB archive — extract everything,
  edit, re-compress everything. A 7200-RPM external USB drive does
  maybe 80 MB/s; that's 100+ minutes of round-trip copying even before
  any editing happens.
- **No safety net.** If the laptop crashes 3 hours into the editing
  session, the scratch tree is intact but the laptop reboot wipes it
  (if it's in `/tmp`) or leaves a half-edited mess (if it's in `~`).
  Resuming requires re-extracting and manually diffing what was done.
- **No concurrent read access.** While the scratch tree is open, apps
  pointing at `archive.zip` see the unchanged original.

## With tzip

`tzip mount --write` surfaces the archive as a regular writable
filesystem. Edits are buffered in RAM + journaled to disk; a background
checkpoint thread auto-commits every 5 minutes; a crash is recoverable
by name:

```
mkdir /tmp/mnt
tzip mount archive.zip /tmp/mnt --write &
# Session banner:
#   tzip mount: write-journal session /home/you/.cache/tzip/mounts/archive.zip-12345-...
#     (recover via `tzip mount --replay-journal /home/you/.cache/.../.`)
#
# ... hours of editing — any shell tool works ...
jupyter notebook /tmp/mnt/notebooks/analysis.ipynb
mv /tmp/mnt/drafts/v3-rejected.docx /tmp/mnt/trash/
cp fresh-measurements.csv /tmp/mnt/data/

fusermount3 -u /tmp/mnt    # commits pending changes + GCs the journal
```

Three things that didn't exist pre-#128 make this safe:

### 1. Write-journal under the session dir

Every mutation (create, write, unlink, mkdir, rmdir, truncate, chmod,
rename) appends a record to a JSONL log at
`~/.cache/tzip/mounts/<archive>-<pid>-<ns>-<seq>/journal.v1.jsonl`.
Body bytes for writes land as sidecar files under `bodies/`. The log
is flushed per-op (so a crash loses at most the in-flight op) and
synced before each ack.

### 2. Periodic checkpoint (default every 5 min)

A background thread calls `vfs.checkpoint()` every
`--checkpoint-every` seconds (default 300, minimum 10). Each
checkpoint:

1. Takes the VFS state write lock briefly to snapshot the dirty set
   + tombstones + rotate the journal. Writes waiting on the lock
   land in the NEW journal.
2. Releases the lock, then runs the archive rewrite (seconds) — FUSE
   reads and writes continue to flow during this window.
3. On success, the old journal's `.committed` sentinel is set and
   its session dir GCs on `Drop`. On failure, the drained state is
   re-inserted so the next checkpoint retries.

Net effect: a crash at hour 2:59 of a 3-hour session replays at
most 5 minutes of work, not the full three hours.

### 3. Explicit replay command

After a crash, the session dir survives (no `.committed` sentinel).
Recovery is one command — the exact string tzip printed at mount
startup:

```
tzip mount --replay-journal /home/you/.cache/tzip/mounts/archive.zip-12345-...
```

Replay opens the archive, applies every journaled op in log order,
commits via `tzip u --atomic` (same crash-safety as any other tzip
update), and GCs the session dir. Idempotent — safe to re-run if
replay itself gets interrupted.

## Trade-offs

- **Linux only** (FUSE3). macOS FSKit mount works for reads but the
  writable + journal path is Linux-specific for now; the system
  extension model would need a separate IPC round-trip.
- **Stalls during checkpoint are bounded, not zero.** The archive
  rewrite itself happens without the VFS write lock (#128 Phase 3.4),
  but the brief snapshot step still blocks FUSE ops for the duration
  of a `HashSet::drain` + dirty-body clone. A 1 GiB dirty set with
  thousands of entries can pause ~100 ms.
- **Default read-cache is OFF.** `--read-cache-mb 0` by default while
  the disk-backed cache's write-path interaction gets diagnosed on
  Linux CI ([#150](https://github.com/twitzelbos/tzip/issues/150)).
  Opt in with `--read-cache-mb 1024` if your working set is larger
  than `--cache-mb` (default 256).

## Features at work

- `src/mount/vfs.rs` — the writable FUSE3 adapter + dirty-set
  materialisation.
- `src/mount/journal.rs` — JSONL op log + body sidecars + per-mount
  session dir.
- `src/mount/replay.rs` — the `tzip mount --replay-journal` driver.
- `src/mount/fuse3.rs::run_checkpoint_loop` — periodic checkpoint
  background thread.
- `src/update/` — the atomic archive-rewrite the commit routes
  through (same code path as `tzip u --atomic` on the CLI).

## When this DOESN'T fit

- **Live transaction logs / append-every-write workloads.** The
  periodic checkpoint re-emits the whole dirty body set each time.
  For an archive that's accruing thousands of small writes per
  second, the archive rewrite can't keep up. Keep a tail log file
  outside the mount and roll it into the archive periodically with
  `tzip u`.
- **Multiple writers to the same archive.** v1 of the writable mount
  assumes a single `tzip mount --write` process per archive. Two
  concurrent writable mounts will race on `tzip u --atomic`'s undo
  file and one will fail cleanly. Use separate archives or coordinate
  mounts.
- **macOS writable mounts.** Supported for basic edits but the
  journal / replay path is Linux-only. On macOS, treat `--write` as
  "commit on unmount, lose on crash" for now.

## Rough rule

> If you'd open the archive, edit for 15+ minutes, then unmount, use
> `tzip mount --write`. The periodic checkpoint keeps crash exposure
> bounded, the journal makes recovery mechanical, and the atomic
> commit means a bad reboot can never leave the archive half-written.
