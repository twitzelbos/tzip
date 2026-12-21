//! Persistent write-journal for `tzip mount --write` (issue #128 Phase 1.B).
//!
//! The in-RAM `MutableState` in `vfs.rs` holds everything: pending dirty
//! bodies, tombstones, created-but-not-committed nodes. If the mount
//! process dies before `commit()` runs — OOM, Ctrl-C, terminal closes,
//! machine reboots — ALL of those edits are lost. Hours of work can
//! evaporate on a stray `kill -9`.
//!
//! This module adds a tiny on-disk journal that the mount appends to
//! as mutations happen. Design:
//!
//! - **Session dir** at a caller-supplied path (typically
//!   `~/.cache/tzip/mounts/<session-id>/`). Created on `Journal::open`.
//! - **Log file**: `journal.v1.jsonl` — one serde_json-serialised
//!   `JournalOp` per line. `O_APPEND` writes, flushed after every
//!   record so a crash loses only the in-flight operation.
//! - **Body sidecars**: write bodies live as `bodies/<n>` files
//!   referenced from the journal entry. Keeps the JSONL small (log
//!   stays scan-friendly) and bounds RAM — a 10 MiB write is 10 MiB
//!   of disk, not 10 MiB in the log file.
//! - **`.committed` sentinel**: created by `mark_committed()`
//!   immediately after `commit()` succeeds. On `Drop`, the sentinel
//!   tells us the session dir is safe to delete; absence tells us
//!   there's unflushed work and we leave the dir alone for recovery.
//!
//! ## What this PR scopes IN
//!
//! - The `Journal` struct and its persistence lifecycle.
//! - Record-op APIs for every mutation kind the mount exposes
//!   (`create`, `write`, `truncate`, `unlink`, `mkdir`, `rmdir`,
//!   `rename`, `chmod`).
//! - Drop-time cleanup logic (committed → delete; uncommitted → keep).
//! - Unit tests covering the full lifecycle.
//!
//! ## What this PR scopes OUT (follow-ups)
//!
//! - Wiring the recorder into `VirtualFs`'s mutation methods. Only
//!   `write` is wired in this PR to prove the end-to-end slice;
//!   the other 7 mutation types will land as a focused follow-up.
//! - Replay from a persisted journal (Phase 2 of issue #128).
//! - Session-ID auto-naming + XDG path resolution — v1 takes an
//!   explicit path so tests stay deterministic.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// On-disk journal format version. Bumped whenever the wire shape
/// of `JournalOp` changes. A journal with a different version is
/// refused on open rather than silently misread.
pub const JOURNAL_VERSION: u32 = 1;

/// Name of the sentinel file that `mark_committed()` creates. Its
/// presence at Drop time means "commit succeeded, safe to GC the
/// session dir".
const COMMITTED_SENTINEL: &str = ".committed";

/// Pick a per-mount session dir under the user's cache root. Shape:
/// `<cache_root>/tzip/mounts/<archive_name>-<pid>-<ms_since_epoch>/`.
///
/// Resolution order for the cache root:
///   1. `TZIP_JOURNAL_CACHE_DIR` env var (operator escape hatch).
///   2. `XDG_CACHE_HOME` env var (freedesktop spec).
///   3. `$HOME/.cache` (Linux + macOS fallback).
///   4. `std::env::temp_dir()` (last-resort — survives most crashes
///      but may be reaped by the OS, warn at call site).
///
/// The archive name is included so an operator looking at the cache
/// dir can tell at a glance which journals belong to which archive.
/// pid + nanosecond timestamp + a process-local sequence counter
/// make the suffix unique even for back-to-back checkpoint-triggered
/// rotations within a single mount, where two calls can hit the same
/// nanosecond on fast hardware.
pub fn default_session_dir(archive_path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let root = std::env::var_os("TZIP_JOURNAL_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let archive_name = archive_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());
    let pid = std::process::id();
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    root.join("tzip")
        .join("mounts")
        .join(format!("{}-{}-{}-{}", archive_name, pid, ns, seq))
}

/// Name of the JSONL log file inside the session dir.
const JOURNAL_LOG: &str = "journal.v1.jsonl";

/// Subdirectory inside the session dir that holds body sidecars.
/// A `write` op whose body goes here is referenced from the log
/// entry by its relative path (`bodies/42`).
const BODIES_DIR: &str = "bodies";

/// Header record written as line 1 of every fresh journal file.
/// Opening a journal file asserts `version == JOURNAL_VERSION`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct JournalHeader {
    pub(crate) version: u32,
    /// Opening-timestamp in Unix ms. Diagnostic — the journal's
    /// mtime tells the same story but this field survives any
    /// filesystem mtime weirdness.
    pub(crate) opened_ms: u64,
    /// Absolute path to the backing archive this session was
    /// mutating. Replay uses this to find + verify the right
    /// archive. Optional for forward-compat: older session dirs
    /// lacked it and will fail replay with a clearer error.
    #[serde(default)]
    pub(crate) archive_path: Option<String>,
}

/// Tagged enum of every mutation kind the mount can produce.
/// Serialised as `{"op":"write","ino":…, …}`.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op")]
pub enum JournalOp {
    /// New file created in `parent_ino` with `name`. Body (if any)
    /// arrives via subsequent `write` records on the new inode.
    #[serde(rename = "create")]
    Create {
        parent_ino: u64,
        name: Vec<u8>,
        mode: Option<u32>,
    },
    /// Writing to inode at offset. Body bytes live at
    /// `<session_dir>/<body_ref>` on disk.
    #[serde(rename = "write")]
    Write {
        ino: u64,
        offset: u64,
        body_ref: String,
        len: u64,
    },
    /// Resize (grow or shrink) existing file.
    #[serde(rename = "truncate")]
    Truncate { ino: u64, new_size: u64 },
    /// Remove an entry from a directory.
    #[serde(rename = "unlink")]
    Unlink { parent_ino: u64, name: Vec<u8> },
    /// Create a new directory.
    #[serde(rename = "mkdir")]
    Mkdir {
        parent_ino: u64,
        name: Vec<u8>,
        mode: Option<u32>,
    },
    /// Remove an empty directory.
    #[serde(rename = "rmdir")]
    Rmdir { parent_ino: u64, name: Vec<u8> },
    /// Rename within or across directories.
    #[serde(rename = "rename")]
    Rename {
        from_parent_ino: u64,
        from_name: Vec<u8>,
        to_parent_ino: u64,
        to_name: Vec<u8>,
    },
    /// Change POSIX mode bits.
    #[serde(rename = "chmod")]
    Chmod { ino: u64, mode: u32 },
}

/// Persistent write-journal. One instance per mount session.
pub struct Journal {
    /// Root of the per-session on-disk state (log + bodies).
    session_dir: PathBuf,
    /// Append-only JSONL log. Locked around writes so mutation
    /// hooks from multiple FUSE worker threads don't interleave.
    log: Mutex<BufWriter<File>>,
    /// Monotonic ID for body-sidecar filenames. First body is
    /// `bodies/1`, next is `bodies/2`, …. Never reused within a
    /// session, so replay sees a stable mapping.
    next_body_id: AtomicU64,
    /// Set by `mark_committed`. Checked by `Drop` to decide
    /// whether to GC the session dir.
    committed: std::sync::atomic::AtomicBool,
}

impl Journal {
    /// Create a new session dir at `session_dir` and open the log.
    ///
    /// Fails if the dir already exists (prevents accidentally
    /// overwriting an in-flight sibling mount's journal). Caller
    /// should pick a unique path per mount session; typical shape:
    /// `~/.cache/tzip/mounts/<pid>-<timestamp>/`.
    ///
    /// `archive_path` is optional for back-compat but strongly
    /// encouraged — Phase-2 replay needs it to find the right
    /// archive. Callers that know the backing archive (nearly
    /// all of them in production) should pass it in.
    pub fn open(
        session_dir: impl Into<PathBuf>,
        archive_path: Option<&Path>,
    ) -> Result<Self> {
        let session_dir = session_dir.into();
        fs::create_dir_all(session_dir.parent().unwrap_or(Path::new("/")))
            .with_context(|| format!("create parent of {}", session_dir.display()))?;
        // We intentionally use create_dir (NOT _all) + exclusive
        // semantics so a collision with another in-flight mount
        // fails loudly instead of racing.
        fs::create_dir(&session_dir).with_context(|| {
            format!(
                "create session dir {} (does it already exist? another mount may be using it)",
                session_dir.display()
            )
        })?;
        fs::create_dir(session_dir.join(BODIES_DIR)).with_context(|| {
            format!("create bodies subdir in {}", session_dir.display())
        })?;

        let log_path = session_dir.join(JOURNAL_LOG);
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("open journal log at {}", log_path.display()))?;
        let mut writer = BufWriter::new(file);

        // Write the header record as line 1.
        let header = JournalHeader {
            version: JOURNAL_VERSION,
            opened_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            archive_path: archive_path.map(|p| p.to_string_lossy().into_owned()),
        };
        let mut hdr_line =
            serde_json::to_string(&header).context("serialise journal header")?;
        hdr_line.push('\n');
        writer
            .write_all(hdr_line.as_bytes())
            .context("write journal header")?;
        writer.flush().context("flush journal header")?;

        Ok(Self {
            session_dir,
            log: Mutex::new(writer),
            next_body_id: AtomicU64::new(1),
            committed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Append one JSON-encoded op to the log. Flushes after each
    /// record so a process death loses at most the in-flight
    /// operation, never a window of prior ones.
    fn append(&self, op: &JournalOp) -> Result<()> {
        let mut line = serde_json::to_string(op).context("serialise journal op")?;
        line.push('\n');
        let mut guard = self.log.lock().unwrap();
        guard
            .write_all(line.as_bytes())
            .context("write journal op")?;
        guard.flush().context("flush journal log")?;
        Ok(())
    }

    /// Record a `write` op. The body bytes are copied into a
    /// sidecar file under `bodies/<n>` first; the journal entry
    /// references them by name, so the log file itself stays
    /// small and streamable.
    pub fn record_write(&self, ino: u64, offset: u64, body: &[u8]) -> Result<()> {
        let id = self.next_body_id.fetch_add(1, Ordering::SeqCst);
        let rel = format!("{}/{}", BODIES_DIR, id);
        let abs = self.session_dir.join(&rel);
        // Write + fsync the body BEFORE appending to the log —
        // the ordering matters for recovery: a crash between
        // "body written" and "log appended" is recoverable
        // (orphan body, discard on next open); a crash the other
        // way round would reference a non-existent body.
        {
            let mut f = File::create(&abs)
                .with_context(|| format!("create body sidecar {}", abs.display()))?;
            f.write_all(body)
                .with_context(|| format!("write body sidecar {}", abs.display()))?;
            f.sync_data()
                .with_context(|| format!("fsync body sidecar {}", abs.display()))?;
        }
        self.append(&JournalOp::Write {
            ino,
            offset,
            body_ref: rel,
            len: body.len() as u64,
        })
    }

    /// Record a `create` op (parent + name + optional mode).
    pub fn record_create(&self, parent_ino: u64, name: &[u8], mode: Option<u32>) -> Result<()> {
        self.append(&JournalOp::Create {
            parent_ino,
            name: name.to_vec(),
            mode,
        })
    }

    pub fn record_truncate(&self, ino: u64, new_size: u64) -> Result<()> {
        self.append(&JournalOp::Truncate { ino, new_size })
    }

    pub fn record_unlink(&self, parent_ino: u64, name: &[u8]) -> Result<()> {
        self.append(&JournalOp::Unlink {
            parent_ino,
            name: name.to_vec(),
        })
    }

    pub fn record_mkdir(&self, parent_ino: u64, name: &[u8], mode: Option<u32>) -> Result<()> {
        self.append(&JournalOp::Mkdir {
            parent_ino,
            name: name.to_vec(),
            mode,
        })
    }

    pub fn record_rmdir(&self, parent_ino: u64, name: &[u8]) -> Result<()> {
        self.append(&JournalOp::Rmdir {
            parent_ino,
            name: name.to_vec(),
        })
    }

    pub fn record_rename(
        &self,
        from_parent_ino: u64,
        from_name: &[u8],
        to_parent_ino: u64,
        to_name: &[u8],
    ) -> Result<()> {
        self.append(&JournalOp::Rename {
            from_parent_ino,
            from_name: from_name.to_vec(),
            to_parent_ino,
            to_name: to_name.to_vec(),
        })
    }

    pub fn record_chmod(&self, ino: u64, mode: u32) -> Result<()> {
        self.append(&JournalOp::Chmod { ino, mode })
    }

    /// Mark the session committed. After this, `Drop` deletes the
    /// session dir. Called from `VirtualFs::commit()` immediately
    /// after the archive-rewrite step reports success.
    ///
    /// Idempotent: calling twice doesn't error, and the sentinel
    /// file's create-new semantics tolerate a prior call.
    pub fn mark_committed(&self) -> Result<()> {
        let sentinel = self.session_dir.join(COMMITTED_SENTINEL);
        if !sentinel.exists() {
            fs::write(&sentinel, b"ok").with_context(|| {
                format!("write .committed sentinel at {}", sentinel.display())
            })?;
        }
        self.committed.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Where does this session's state live on disk? Exposed so
    /// callers can log it, show it in orphan warnings, etc.
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }
}

/// Read-only view of a previously-persisted journal, used by the
/// Phase-2 replay path (`tzip mount --replay-journal`).
///
/// Separate struct from `Journal` so the semantics are obvious at
/// the call site: a `Journal` writes new ops to disk; a
/// `JournalReader` only reads ops back. No `mark_committed` here —
/// commit sentinel-writing + Drop-based GC are the replay driver's
/// responsibility, not this reader's.
pub struct JournalReader {
    pub session_dir: PathBuf,
    header: JournalHeader,
    ops: Vec<JournalOp>,
}

impl JournalReader {
    /// Open the journal log at `<session_dir>/journal.v1.jsonl`,
    /// parse the header, and collect every op record in order.
    ///
    /// Fails if:
    /// - the session dir / log is missing or unreadable
    /// - the header version doesn't match `JOURNAL_VERSION`
    /// - any record is malformed (we don't try to recover —
    ///   a partial last-line from a mid-flush crash is a case
    ///   the writer's per-op `flush()` already avoids)
    pub fn open(session_dir: impl Into<PathBuf>) -> Result<Self> {
        let session_dir = session_dir.into();
        let log_path = session_dir.join(JOURNAL_LOG);
        let file = File::open(&log_path).with_context(|| {
            format!(
                "open journal log for replay at {} — is this a tzip mount session dir?",
                log_path.display()
            )
        })?;
        use std::io::{BufRead, BufReader};
        let mut lines = BufReader::new(file).lines();
        let header_line = lines
            .next()
            .ok_or_else(|| anyhow::anyhow!(
                "journal log at {} is empty — no header record",
                log_path.display()
            ))?
            .context("read journal header line")?;
        let header: JournalHeader = serde_json::from_str(&header_line).with_context(|| {
            format!("parse journal header at {}", log_path.display())
        })?;
        if header.version != JOURNAL_VERSION {
            anyhow::bail!(
                "journal version mismatch: file is v{}, this tzip is v{}. \
                 Replay across versions is not supported in v1.",
                header.version,
                JOURNAL_VERSION
            );
        }
        let mut ops: Vec<JournalOp> = Vec::new();
        for (idx, line) in lines.enumerate() {
            let line = line.with_context(|| {
                format!("read journal op line {}", idx + 2)
            })?;
            if line.trim().is_empty() {
                continue;
            }
            let op: JournalOp = serde_json::from_str(&line).with_context(|| {
                format!(
                    "parse journal op at line {} of {}",
                    idx + 2,
                    log_path.display()
                )
            })?;
            ops.push(op);
        }
        Ok(Self {
            session_dir,
            header,
            ops,
        })
    }

    /// Archive path recorded in the journal header, if present.
    /// Pre-Phase-2 sessions don't carry it, so this returns
    /// `None` and the caller falls back to an explicit override.
    pub fn archive_path_hint(&self) -> Option<&str> {
        self.header.archive_path.as_deref()
    }

    /// How many ops were recorded on this journal.
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Iterate ops in log (replay) order.
    pub fn iter(&self) -> std::slice::Iter<'_, JournalOp> {
        self.ops.iter()
    }

    /// Does this session dir have a `.committed` sentinel? Replay
    /// should refuse to run against a committed session — that
    /// means the archive already got the mutations, and replaying
    /// would double-apply.
    pub fn already_committed(&self) -> bool {
        self.session_dir.join(COMMITTED_SENTINEL).exists()
    }

    /// Delete the session dir after a successful replay commit.
    /// Called by the replay driver; the writer-side `Journal` does
    /// the equivalent in its `Drop` after `mark_committed`.
    pub fn gc_session_dir(&self) -> Result<()> {
        fs::remove_dir_all(&self.session_dir).with_context(|| {
            format!("gc session dir {}", self.session_dir.display())
        })
    }

    /// Resolve a body-sidecar reference (e.g. `"bodies/42"`) to
    /// its absolute path for the replay driver to read from.
    pub fn body_path(&self, body_ref: &str) -> PathBuf {
        self.session_dir.join(body_ref)
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        // Best-effort flush before GC — we may have buffered ops
        // that haven't hit disk. (`append()` flushes per-record,
        // so this is paranoia, but cheap.)
        if let Ok(mut guard) = self.log.lock() {
            let _ = guard.flush();
        }
        if self.committed.load(Ordering::SeqCst) {
            // Clean session — GC the whole dir. Best-effort;
            // leftovers age out of `~/.cache` eventually anyway.
            let _ = fs::remove_dir_all(&self.session_dir);
        }
        // Uncommitted: leave the dir intact for the Phase-2
        // replay path to find.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn read_log_lines(session_dir: &Path) -> Vec<String> {
        let f = File::open(session_dir.join(JOURNAL_LOG)).expect("open log for read");
        BufReader::new(f)
            .lines()
            .map(|l| l.expect("read line"))
            .collect()
    }

    #[test]
    fn default_session_dir_honours_cache_override() {
        let tmp = tempfile::tempdir().unwrap();
        // The override wins over XDG_CACHE_HOME / HOME.
        std::env::set_var("TZIP_JOURNAL_CACHE_DIR", tmp.path());
        let archive = PathBuf::from("/some/where/myarchive.zip");
        let dir = default_session_dir(&archive);
        std::env::remove_var("TZIP_JOURNAL_CACHE_DIR");

        // Shape: <override>/tzip/mounts/<archive>-<pid>-<ns>-<seq>
        assert!(
            dir.starts_with(tmp.path().join("tzip").join("mounts")),
            "session dir not under override root: {}",
            dir.display()
        );
        let leaf = dir.file_name().unwrap().to_string_lossy();
        assert!(
            leaf.starts_with("myarchive.zip-"),
            "leaf should start with the archive filename: {}",
            leaf
        );
        // leaf has three `-`-separated trailing segments (pid, ns, seq).
        let parts: Vec<&str> = leaf.rsplitn(4, '-').collect();
        assert_eq!(parts.len(), 4, "leaf shape unexpected: {}", leaf);
        assert!(parts[0].parse::<u64>().is_ok(), "seq segment not numeric: {}", parts[0]);
        assert!(parts[1].parse::<u128>().is_ok(), "ns segment not numeric: {}", parts[1]);
        assert!(parts[2].parse::<u32>().is_ok(), "pid segment not numeric: {}", parts[2]);
    }

    #[test]
    fn default_session_dir_back_to_back_calls_never_collide() {
        // Regression test for the Phase-3 checkpoint path where
        // two `default_session_dir` calls within the same nanosecond
        // (realistic on fast hardware, e.g. two successive
        // rotations in a tight checkpoint test loop) collided on
        // the leaf path. The monotonic sequence counter prevents
        // that.
        use std::collections::HashSet;
        let tmp = tempfile::tempdir().unwrap();
        std::env::set_var("TZIP_JOURNAL_CACHE_DIR", tmp.path());
        let archive = PathBuf::from("/x/y.zip");
        let mut seen = HashSet::new();
        for _ in 0..1024 {
            let p = default_session_dir(&archive);
            assert!(
                seen.insert(p.clone()),
                "duplicate session dir: {}",
                p.display()
            );
        }
        std::env::remove_var("TZIP_JOURNAL_CACHE_DIR");
    }

    #[test]
    fn open_creates_session_dir_with_header() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session-A");
        let j = Journal::open(&session, None).unwrap();
        assert!(session.join("bodies").is_dir(), "bodies/ missing");
        assert!(session.join("journal.v1.jsonl").is_file(), "log missing");
        let lines = read_log_lines(j.session_dir());
        assert_eq!(lines.len(), 1, "fresh journal should have header only");
        let header: JournalHeader = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(header.version, JOURNAL_VERSION);
    }

    #[test]
    fn open_fails_when_dir_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session-B");
        fs::create_dir(&session).unwrap();
        // Can't `unwrap_err()` because Journal doesn't impl Debug
        // (contains a `Mutex<BufWriter<File>>` — no useful Debug).
        match Journal::open(&session, None) {
            Ok(_) => panic!("open should fail when session dir already exists"),
            Err(e) => assert!(
                e.to_string().contains("session dir"),
                "error should mention session dir: {}",
                e
            ),
        }
    }

    #[test]
    fn record_write_appends_log_line_and_body_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session-C");
        let j = Journal::open(&session, None).unwrap();
        j.record_write(42, 1024, b"hello world").unwrap();

        // Log should now have header + 1 record.
        let lines = read_log_lines(j.session_dir());
        assert_eq!(lines.len(), 2);
        let op: JournalOp = serde_json::from_str(&lines[1]).unwrap();
        match op {
            JournalOp::Write { ino, offset, body_ref, len } => {
                assert_eq!(ino, 42);
                assert_eq!(offset, 1024);
                assert_eq!(len, 11);
                assert_eq!(body_ref, "bodies/1");
                // Sidecar must exist with matching content.
                let body = fs::read(session.join(&body_ref)).unwrap();
                assert_eq!(body, b"hello world");
            }
            other => panic!("expected Write op, got {:?}", other),
        }
    }

    #[test]
    fn multiple_record_ops_roundtrip_through_jsonl() {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path().join("session-D"), None).unwrap();
        j.record_create(1, b"new.txt", Some(0o644)).unwrap();
        j.record_write(2, 0, b"first chunk").unwrap();
        j.record_truncate(2, 5).unwrap();
        j.record_mkdir(1, b"subdir", Some(0o755)).unwrap();
        j.record_unlink(1, b"old.txt").unwrap();
        j.record_rmdir(1, b"empty").unwrap();
        j.record_rename(1, b"a.txt", 3, b"b.txt").unwrap();
        j.record_chmod(2, 0o600).unwrap();

        let lines = read_log_lines(j.session_dir());
        // 1 header + 8 ops.
        assert_eq!(lines.len(), 9);
        let ops: Vec<JournalOp> = lines[1..]
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(matches!(ops[0], JournalOp::Create { parent_ino: 1, .. }));
        assert!(matches!(ops[1], JournalOp::Write { ino: 2, offset: 0, .. }));
        assert!(matches!(ops[2], JournalOp::Truncate { ino: 2, new_size: 5 }));
        assert!(matches!(ops[3], JournalOp::Mkdir { parent_ino: 1, .. }));
        assert!(matches!(ops[4], JournalOp::Unlink { parent_ino: 1, .. }));
        assert!(matches!(ops[5], JournalOp::Rmdir { parent_ino: 1, .. }));
        assert!(matches!(ops[6], JournalOp::Rename { .. }));
        assert!(matches!(ops[7], JournalOp::Chmod { ino: 2, mode: 0o600 }));
    }

    #[test]
    fn body_sidecars_use_monotonic_filenames() {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path().join("session-E"), None).unwrap();
        j.record_write(1, 0, b"a").unwrap();
        j.record_write(1, 10, b"b").unwrap();
        j.record_write(1, 20, b"c").unwrap();
        for i in 1..=3 {
            let p = j.session_dir().join(format!("bodies/{}", i));
            assert!(p.exists(), "body {} missing", i);
        }
    }

    #[test]
    fn mark_committed_then_drop_gcs_session_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session-F");
        {
            let j = Journal::open(&session, None).unwrap();
            j.record_write(1, 0, b"data").unwrap();
            j.mark_committed().unwrap();
            assert!(session.join(".committed").exists());
        }
        assert!(!session.exists(), "session dir should be GC'd after commit");
    }

    #[test]
    fn unclean_drop_preserves_session_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session-G");
        {
            let j = Journal::open(&session, None).unwrap();
            j.record_write(1, 0, b"data").unwrap();
            // Drop WITHOUT mark_committed.
        }
        assert!(
            session.exists(),
            "uncommitted session dir must survive drop so Phase-2 replay can recover it"
        );
        // And it should still have the journal + body intact.
        assert!(session.join("journal.v1.jsonl").exists());
        assert!(session.join("bodies/1").exists());
    }

    #[test]
    fn mark_committed_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session-H");
        let j = Journal::open(&session, None).unwrap();
        j.mark_committed().unwrap();
        j.mark_committed().unwrap();
        // Second call must not error; sentinel still there.
        assert!(session.join(".committed").exists());
    }
}
