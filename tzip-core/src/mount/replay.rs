//! Replay driver for `tzip mount --replay-journal` (issue #128 Phase 2).
//!
//! When a writable mount session dies before `commit()` ran — OOM,
//! Ctrl-C, reboot — the persistent journal (`Phase 1.B`, `Phase 1.C`)
//! captures every mutation on disk at `<session_dir>/journal.v1.jsonl`
//! plus any write bodies at `<session_dir>/bodies/<n>`. This module
//! walks that journal and re-applies the mutations against a fresh
//! `VirtualFs`, then `commit()`s to materialise them back into the
//! on-disk archive.
//!
//! ## Why this works with no explicit inode mapping
//!
//! The naive worry: "journal records inode numbers; a fresh VFS
//! might assign them differently; replay breaks." In fact
//! `VirtualFs::build_tree` deterministically assigns inodes in
//! archive-entry order, and `create`/`mkdir` always allocate
//! `nodes.len() + 1`. So:
//!
//! - **Starting state** (archive-backed inodes): identical across
//!   sessions, as long as the same archive is on disk.
//! - **Session-created inodes**: the N-th `create`/`mkdir` in the
//!   journal assigns inode `original_tree_size + N`. Any later op
//!   referencing that inode resolves to the same file in a replayed
//!   session because the ops arrive in the same order.
//!
//! So journal inos ARE replay inos, provided we:
//! 1. Open the same archive we were mutating (verified via the
//!    header's `archive_path`).
//! 2. Apply ops in strict file order.
//!
//! If either assumption breaks, individual ops surface `EEXIST`/
//! `ENOENT`/missing-ino errors and the replayer aborts loudly.
//! A future revision could record `new_ino` on `Create`/`Mkdir`
//! for stricter cross-validation; v1 relies on determinism.
//!
//! ## Resume-upload-id integration
//!
//! Not in this PR. If the prior `commit()` had already started a
//! multipart upload when it crashed, S3 is left with an orphaned
//! UploadId. A follow-up can ListMultipartUploads on the target
//! and wire `--resume-upload-id` through automatically. For v1,
//! the replay driver issues a fresh `tzip u --atomic` (which may
//! start a new MPU); any orphan from the prior crash is cleaned
//! up by the bucket's lifecycle rule or a manual Abort.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::mount::journal::{JournalOp, JournalReader};
use crate::mount::vfs::VirtualFs;
use crate::zipreader::Archive;

/// Result of a successful replay. Mirrors `VirtualFs::CommitSummary`
/// with the session-dir diagnostics a caller might want to log.
#[derive(Debug, Clone)]
pub struct ReplaySummary {
    pub session_dir: PathBuf,
    pub ops_replayed: usize,
    pub dirty_committed: usize,
    pub tombstoned: usize,
}

/// Read the journal at `session_dir`, replay every op against a
/// fresh writable `VirtualFs` over `archive_path`, commit, then
/// delete the session dir.
///
/// `archive_path` is optional: when `None`, the path is taken from
/// the journal header. When `Some`, we verify it matches the
/// header (or warn if the header is empty — older sessions).
pub fn replay_session(
    session_dir: impl AsRef<Path>,
    archive_path_override: Option<&Path>,
    password: Option<String>,
    cache_mb: usize,
    verbose: bool,
) -> Result<ReplaySummary> {
    let session_dir = session_dir.as_ref().to_path_buf();
    let reader = JournalReader::open(&session_dir).with_context(|| {
        format!("open journal session at {}", session_dir.display())
    })?;

    if reader.already_committed() {
        anyhow::bail!(
            "session dir {} is already committed (.committed sentinel present) — \
             replaying would double-apply its mutations. Delete the dir if you \
             want to force a replay.",
            session_dir.display()
        );
    }

    // Resolve the archive path: caller override > header > error.
    let archive_path = match (archive_path_override, reader.archive_path_hint()) {
        (Some(p), Some(h)) => {
            if p.to_string_lossy() != h {
                eprintln!(
                    "tzip replay: WARNING — --archive {} differs from journal \
                     header's recorded path {}. Proceeding with the override, \
                     but inode-assignment determinism depends on the SAME \
                     archive being the backing one.",
                    p.display(),
                    h
                );
            }
            p.to_path_buf()
        }
        (Some(p), None) => p.to_path_buf(),
        (None, Some(h)) => PathBuf::from(h),
        (None, None) => anyhow::bail!(
            "session dir {} has no recorded archive path (pre-Phase-2 session?), \
             and no --archive override was given. Pass --archive <path> alongside \
             --replay-journal.",
            session_dir.display()
        ),
    };

    let archive_spec = archive_path.to_string_lossy().into_owned();
    let is_remote = archive_spec.starts_with("s3://")
        || archive_spec.starts_with("http://")
        || archive_spec.starts_with("https://");
    if !is_remote && !archive_path.is_file() {
        anyhow::bail!(
            "archive {} doesn't exist or isn't a regular file — can't replay \
             against a missing target.",
            archive_path.display()
        );
    }

    // Open writable; replay IS a write session. Route through the
    // reader module's scheme dispatcher so s3:// archives work too —
    // Phase-3 enabled S3-backed writable mounts, so their journals
    // may now name s3://bucket/key.zip as the recovery target.
    let archive = if is_remote {
        crate::reader::open_archive(&archive_spec)
            .with_context(|| {
                format!("open archive at {} for replay", archive_spec)
            })?
            .into_archive()
    } else {
        Archive::open(&archive_path).with_context(|| {
            format!("open archive at {} for replay", archive_path.display())
        })?
    };
    let vfs = VirtualFs::new_full(
        archive,
        password,
        cache_mb,
        verbose,
        /* writable = */ true,
        archive_path.clone(),
        Vec::new(), // replay path doesn't carry PQC identities (#234 phase 3)
        Vec::new(), // and therefore no commit-time recipients (#238)
    )?;

    // Deliberately do NOT attach a journal to the replay VFS — the
    // replayer's own mutations aren't a new session, they're the
    // materialisation of an old one.

    let total_ops = reader.len();
    if verbose {
        eprintln!(
            "tzip replay: {} ops to apply from {} against archive {}",
            total_ops,
            session_dir.display(),
            archive_path.display()
        );
    }

    for (idx, op) in reader.iter().enumerate() {
        apply_op(&vfs, op, &reader).with_context(|| {
            format!(
                "apply op {}/{} from journal at {}",
                idx + 1,
                total_ops,
                session_dir.display()
            )
        })?;
    }

    let summary = vfs
        .commit()
        .with_context(|| format!("commit replay of {}", session_dir.display()))?;

    // Commit succeeded → GC the session dir. Deliberate: do this
    // only AFTER commit() returns Ok. A commit failure leaves the
    // session dir intact so another replay (or operator inspection)
    // can retry.
    if let Err(e) = reader.gc_session_dir() {
        eprintln!(
            "tzip replay: WARNING — committed to {} but failed to GC \
             session dir {} ({}). Safe to delete manually.",
            archive_path.display(),
            session_dir.display(),
            e
        );
    }

    Ok(ReplaySummary {
        session_dir,
        ops_replayed: total_ops,
        dirty_committed: summary.dirty,
        tombstoned: summary.tombstoned,
    })
}

/// Apply one journal op to the fresh VFS. Each arm re-issues the
/// equivalent public `VirtualFs::*` method; the deterministic-ino
/// property (see module doc) ensures the inode references in the
/// journal line up with the ones a fresh VFS assigns.
fn apply_op(vfs: &VirtualFs, op: &JournalOp, reader: &JournalReader) -> Result<()> {
    match op {
        JournalOp::Create {
            parent_ino,
            name,
            mode,
        } => {
            let attr = vfs.create(*parent_ino, name)?;
            if let Some(m) = mode {
                vfs.chmod(attr.ino, *m)?;
            }
            Ok(())
        }
        JournalOp::Mkdir {
            parent_ino,
            name,
            mode,
        } => {
            let attr = vfs.mkdir(*parent_ino, name)?;
            if let Some(m) = mode {
                vfs.chmod(attr.ino, *m)?;
            }
            Ok(())
        }
        JournalOp::Write {
            ino,
            offset,
            body_ref,
            len: _,
        } => {
            let path = reader.body_path(body_ref);
            let body = std::fs::read(&path).with_context(|| {
                format!("read body sidecar {}", path.display())
            })?;
            vfs.write(*ino, *offset, &body)?;
            Ok(())
        }
        JournalOp::Truncate { ino, new_size } => {
            vfs.truncate(*ino, *new_size)?;
            Ok(())
        }
        JournalOp::Unlink { parent_ino, name } => {
            vfs.unlink(*parent_ino, name)?;
            Ok(())
        }
        JournalOp::Rmdir { parent_ino, name } => {
            vfs.rmdir(*parent_ino, name)?;
            Ok(())
        }
        JournalOp::Rename {
            from_parent_ino,
            from_name,
            to_parent_ino,
            to_name,
        } => {
            vfs.rename(*from_parent_ino, from_name, *to_parent_ino, to_name)?;
            Ok(())
        }
        JournalOp::Chmod { ino, mode } => {
            vfs.chmod(*ino, *mode)?;
            Ok(())
        }
    }
}
