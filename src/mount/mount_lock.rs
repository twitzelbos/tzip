//! Single-writer mount lock (issue #128 design risk #1).
//!
//! `tzip mount --write` keeps an on-disk journal of pending
//! mutations under `~/.cache/tzip/mounts/<session-id>/`. Two
//! concurrent writable mounts of the same archive would race on
//! the commit path AND leave two separate journals whose replay
//! order is undefined — at best you get the last-writer-wins
//! (silently losing the other session's edits), at worst the
//! archive ends up truncated-and-rewritten by two processes
//! simultaneously.
//!
//! This module plants a POSIX `flock(LOCK_EX | LOCK_NB)` on a
//! sentinel file alongside the archive before we spin up the FUSE
//! session. On contention we bail LOUDLY with a message naming the
//! lock path, so the operator sees the conflict rather than
//! discovering it after their session's work has been silently
//! dropped.
//!
//! Only applied to **writable local mounts**. Read-only mounts
//! never write, so concurrent readers are safe. S3 / HTTP mounts
//! have their own If-Match CAS at commit time; a lock file beside
//! the local archive path doesn't make sense for a URL-shaped
//! target.
//!
//! The lock is advisory (`flock` semantics) and auto-releases when
//! the sentinel file's fd is dropped — so a `kill -9`'d mount
//! process doesn't leave a stuck lock. The sentinel file itself
//! may or may not persist on crash; a stale empty `*.lock` is
//! harmless because the next mount just reclaims the lock on it.

#![cfg(unix)]

use anyhow::{anyhow, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// Suffix appended to the archive path for the lock sentinel.
const LOCK_SUFFIX: &str = ".tzip-mount.lock";

/// Exclusive lock on an archive for the lifetime of a writable
/// mount session. Drop releases the OS-level `flock`.
#[derive(Debug)]
pub struct MountLock {
    // Kept for its Drop which closes the fd, releasing flock.
    _file: File,
    #[allow(dead_code)]
    lock_path: PathBuf,
}

impl MountLock {
    /// Try to grab an exclusive non-blocking flock on
    /// `<archive>.tzip-mount.lock`. Returns the held lock on
    /// success, or an error naming the conflict on contention.
    ///
    /// Creates the sentinel file if it doesn't exist (mode 0600).
    /// The file's byte content isn't inspected — only the flock
    /// matters.
    pub fn try_acquire(archive_path: &Path) -> Result<Self> {
        let lock_path = lock_path_for(archive_path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .with_context(|| format!("open mount lock {}", lock_path.display()))?;
        // SAFETY: `flock(2)` takes an fd + operation; the fd lives
        // as long as `file`, which we move into the returned
        // MountLock to keep the lock held.
        let rc = unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Err(anyhow!(
                    "tzip mount: another writable mount is already active \
                     on this archive (lock held on {}). Unmount the other \
                     session first, or remove the lock file by hand if the \
                     prior process is gone.",
                    lock_path.display(),
                ));
            }
            return Err(anyhow!(err)).with_context(|| {
                format!("flock(LOCK_EX) on {}", lock_path.display())
            });
        }
        Ok(Self {
            _file: file,
            lock_path,
        })
    }
}

/// Path tzip uses for the mount-lock sentinel next to `archive`.
/// Factored out so tests can assert the exact naming scheme.
pub fn lock_path_for(archive: &Path) -> PathBuf {
    let mut p = archive.as_os_str().to_os_string();
    p.push(LOCK_SUFFIX);
    PathBuf::from(p)
}

// Unix-only trait import for `.mode(0o600)` on OpenOptions.
use std::os::unix::fs::OpenOptionsExt;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_path_suffixes_archive_path() {
        let p = lock_path_for(Path::new("/var/archives/out.zip"));
        assert_eq!(p, PathBuf::from("/var/archives/out.zip.tzip-mount.lock"));
    }

    #[test]
    fn first_acquire_succeeds_second_fails_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("out.zip");
        std::fs::write(&archive, b"stub").unwrap();

        let first = MountLock::try_acquire(&archive).expect("first acquire");
        let second = MountLock::try_acquire(&archive);
        assert!(
            second.is_err(),
            "second concurrent acquire must fail",
        );
        let err_msg = format!("{:#}", second.unwrap_err());
        assert!(
            err_msg.contains("another writable mount is already active"),
            "error should name the conflict: {err_msg}",
        );
        // Dropping the first lock releases it; a fresh acquire
        // then succeeds.
        drop(first);
        let third = MountLock::try_acquire(&archive);
        assert!(third.is_ok(), "post-drop re-acquire must succeed: {:?}", third.err());
    }

    #[test]
    fn concurrent_locks_on_different_archives_are_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.zip");
        let b = tmp.path().join("b.zip");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let la = MountLock::try_acquire(&a).unwrap();
        let lb = MountLock::try_acquire(&b).unwrap();
        drop(la);
        drop(lb);
    }
}
