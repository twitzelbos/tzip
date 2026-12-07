#!/usr/bin/env bash
# claude-sessions-archive.sh
#
# Append or refresh every Claude Code session log under
# ~/.claude/projects/ into one tzip archive. Safe to run on a
# daily (or more frequent) timer — `tzip u` only re-encodes
# entries whose source size or mtime changed.
#
# Called by the systemd user timer (Linux) or launchd agent
# (macOS) that ship alongside this script. Set `TZIP_BIN`,
# `CLAUDE_PROJECTS_DIR`, `CLAUDE_ARCHIVE`, and
# `CLAUDE_ARCHIVE_MAX_BYTES` in the service unit / plist to
# override the defaults below.

set -eu

: "${TZIP_BIN:=tzip}"
: "${CLAUDE_PROJECTS_DIR:=$HOME/.claude/projects}"
: "${CLAUDE_ARCHIVE:=$HOME/claude-sessions-archive.zip}"
# Rotate the live archive once it crosses this size. Default 2 GiB:
# big enough that monthly rotation covers heavy users, small enough
# that a single tzip u still runs fast.
: "${CLAUDE_ARCHIVE_MAX_BYTES:=2147483648}"
: "${CLAUDE_ARCHIVE_LOCK:=${CLAUDE_ARCHIVE}.lock}"

log() {
    printf "%s claude-sessions-archive: %s\n" \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2
}

# Avoid concurrent runs — a second invocation from a jittery
# timer would race on the in-place `tzip u` append.
# `flock` on Linux; `shlock` isn't universal, so we fall back to
# a stale-safe mkdir lock on macOS.
if command -v flock >/dev/null 2>&1; then
    exec 9>"$CLAUDE_ARCHIVE_LOCK"
    if ! flock -n 9; then
        log "another archive run is in progress; exiting"
        exit 0
    fi
else
    if ! mkdir "$CLAUDE_ARCHIVE_LOCK" 2>/dev/null; then
        # Treat >6 h old mkdir-locks as stale (previous run died).
        if find "$CLAUDE_ARCHIVE_LOCK" -maxdepth 0 -mmin +360 2>/dev/null | grep -q .; then
            log "removing stale lock $CLAUDE_ARCHIVE_LOCK"
            rm -rf "$CLAUDE_ARCHIVE_LOCK"
            mkdir "$CLAUDE_ARCHIVE_LOCK"
        else
            log "another archive run is in progress; exiting"
            exit 0
        fi
    fi
    trap 'rm -rf "$CLAUDE_ARCHIVE_LOCK"' EXIT
fi

if [ ! -d "$CLAUDE_PROJECTS_DIR" ]; then
    log "no projects dir at $CLAUDE_PROJECTS_DIR; nothing to do"
    exit 0
fi

# Rotate if the live archive has grown past the cap. Renames with
# a YYYY-MM suffix so rotated archives are self-describing.
if [ -f "$CLAUDE_ARCHIVE" ]; then
    size=$(stat -f%z "$CLAUDE_ARCHIVE" 2>/dev/null || stat -c%s "$CLAUDE_ARCHIVE" 2>/dev/null || echo 0)
    if [ "$size" -ge "$CLAUDE_ARCHIVE_MAX_BYTES" ]; then
        stamp=$(date -u +%Y-%m)
        rotated="${CLAUDE_ARCHIVE%.zip}-${stamp}.zip"
        log "rotating: $CLAUDE_ARCHIVE ($size bytes) -> $rotated"
        mv "$CLAUDE_ARCHIVE" "$rotated"
    fi
fi

# tzip u does the right thing on both paths:
#   - archive missing:  falls back to create mode automatically
#   - archive present:  per-entry size+mtime compare; only
#                       re-encodes entries whose source changed
#                       (append-only .jsonl files always qualify).
#
# -m deflate -x 6 is the sane default; session logs are
# JSON-heavy and compress ~5-10x.
log "archiving $CLAUDE_PROJECTS_DIR -> $CLAUDE_ARCHIVE"
"$TZIP_BIN" u \
    "$CLAUDE_ARCHIVE" \
    "$CLAUDE_PROJECTS_DIR" \
    -m deflate -x 6 \
    --basename-only \
    -q

log "done"
