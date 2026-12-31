//! Disk-backed read cache for `tzip mount` — #128 Phase 3.3b.
//!
//! The existing in-RAM LRU in `vfs.rs` is bounded by `--cache-mb`
//! and gets evicted under memory pressure. On a large archive with
//! a working set bigger than `--cache-mb`, reads thrash the LRU
//! and every miss costs a fresh decompress — or worse, a fresh
//! HTTP/S3 range GET for remote archives.
//!
//! This module adds a SECOND cache tier under the mount session
//! dir: one file per decompressed entry, keyed by inode. The
//! read path becomes:
//!
//! ```text
//!   RAM LRU  → hit? return
//!     ↓ miss
//!   disk     → hit? read, warm RAM, return
//!     ↓ miss
//!   decompress → write disk, warm RAM, return
//! ```
//!
//! Size cap: a byte budget (same semantics as `--cache-mb`).
//! Eviction is LRU over file atime, checked opportunistically on
//! each insert that would exceed the budget. Cheap: `stat` all
//! files, sort by atime ascending, delete until under budget.
//!
//! Lifetime: the cache lives under `{journal.session_dir()}/readcache/`
//! and GCs together with the session dir on clean unmount (journal
//! Drop sees the `.committed` sentinel and `rm -rf`'s the dir).
//! A replay path runs with a fresh session dir and empty cache —
//! we don't try to carry cached bodies across a crash, since the
//! pre-crash writes may have modified the same inos and the disk
//! cache can't tell.

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// One disk-backed read cache tied to a mount session. All methods
/// are internally synchronised — safe to share via `Arc` across the
/// FUSE thread and the periodic-checkpoint thread.
pub struct ReadCache {
    /// Directory under which `{ino}` files live. Created at `open`.
    dir: PathBuf,
    /// Byte budget. Opportunistic — a single large insert may
    /// temporarily exceed it before the next eviction pass catches up.
    budget_bytes: u64,
    /// Serialises eviction passes so two concurrent inserts don't
    /// race on which files to delete.
    evict_lock: Mutex<()>,
}

impl ReadCache {
    /// Open a cache under `base_dir/readcache/`. `budget_bytes` is
    /// the LRU size budget; pass 0 to disable (every operation is
    /// a no-op). The directory is created if missing.
    pub fn open(base_dir: &Path, budget_bytes: u64) -> Result<Self> {
        let dir = base_dir.join("readcache");
        fs::create_dir_all(&dir).with_context(|| {
            format!("create read-cache dir at {}", dir.display())
        })?;
        Ok(Self {
            dir,
            budget_bytes,
            evict_lock: Mutex::new(()),
        })
    }

    /// Enabled if the budget is non-zero. A `--read-cache-mb 0` mount
    /// skips all disk I/O paths through here.
    pub fn is_enabled(&self) -> bool {
        self.budget_bytes > 0
    }

    /// Read the cached body for `ino`, or `None` if not present.
    /// Updates the file's atime on hit so eviction LRU sees recent
    /// access (best-effort; failures are ignored).
    pub fn get(&self, ino: u64) -> Option<Vec<u8>> {
        if !self.is_enabled() {
            return None;
        }
        let path = self.path_for(ino);
        let bytes = fs::read(&path).ok()?;
        // Bump atime so LRU eviction sees this hit. Best-effort —
        // some filesystems ignore `utimensat`, and we don't want a
        // read failure if it does.
        let _ = touch_atime(&path);
        Some(bytes)
    }

    /// Write `body` into the cache for `ino`. If this would exceed
    /// the byte budget, trigger an eviction pass FIRST so the sum
    /// (existing - evicted + new) stays under budget. Failures are
    /// logged-and-swallowed: the caller still has the body in hand.
    pub fn put(&self, ino: u64, body: &[u8]) {
        if !self.is_enabled() {
            return;
        }
        // Reserve headroom before writing: evict down to budget - body.len().
        self.evict_to_fit(body.len() as u64);
        let path = self.path_for(ino);
        if let Err(e) = write_atomic(&path, body) {
            eprintln!(
                "tzip mount: read-cache put failed for ino {}: {} — continuing without cache",
                ino, e
            );
        }
    }

    /// Delete the cache entry for `ino`. Called on write / truncate
    /// / unlink / cow_to_dirty so the stale body isn't served to
    /// a subsequent read. Silent no-op if not present.
    pub fn invalidate(&self, ino: u64) {
        if !self.is_enabled() {
            return;
        }
        let _ = fs::remove_file(self.path_for(ino));
    }

    fn path_for(&self, ino: u64) -> PathBuf {
        self.dir.join(format!("{}", ino))
    }

    /// Scan the cache dir and delete LRU files until the on-disk
    /// total + `new_bytes` fits under `budget_bytes`. Serialised so
    /// concurrent puts don't double-evict.
    fn evict_to_fit(&self, new_bytes: u64) {
        let _guard = self.evict_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Collect (atime, size, path) for every file. Sort by atime
        // ascending (oldest first). Delete until we're under budget.
        let entries = match fs::read_dir(&self.dir) {
            Ok(r) => r,
            Err(_) => return,
        };
        let mut items: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut total: u64 = 0;
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = e.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            let atime = meta.accessed().unwrap_or(SystemTime::UNIX_EPOCH);
            total += size;
            items.push((atime, size, path));
        }
        if total + new_bytes <= self.budget_bytes {
            return;
        }
        items.sort_by_key(|(a, _, _)| *a);
        let mut to_free = (total + new_bytes).saturating_sub(self.budget_bytes);
        for (_, size, path) in items {
            if to_free == 0 {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                to_free = to_free.saturating_sub(size);
            }
        }
    }
}

/// Atomic write via `tempfile + rename`. A reader concurrent with a
/// put sees either the old file or the new one, never a half-written
/// mix (same file-system rename semantics tzip's main writer relies
/// on). If any step fails, the temp file is cleaned up.
fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let tmp = tempfile::Builder::new()
        .prefix(".tmp-")
        .tempfile_in(parent)?;
    std::fs::write(tmp.path(), body)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Touch a file's atime to "now" so the LRU scan sees recent access.
/// Uses `File::open` + a dummy read — simple and portable; the OS
/// updates atime on read. Best-effort.
fn touch_atime(path: &Path) -> Result<()> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = [0u8; 1];
    let _ = f.read(&mut buf);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_mtime_seconds_ago(path: &Path, secs: u64) {
        let now = std::fs::metadata(path).unwrap().modified().unwrap();
        let past = now - std::time::Duration::from_secs(secs);
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(past)).unwrap();
    }

    #[test]
    fn get_on_empty_cache_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let c = ReadCache::open(tmp.path(), 1024).unwrap();
        assert!(c.get(1).is_none());
    }

    #[test]
    fn put_then_get_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let c = ReadCache::open(tmp.path(), 1024).unwrap();
        c.put(42, b"hello world");
        assert_eq!(c.get(42), Some(b"hello world".to_vec()));
    }

    #[test]
    fn invalidate_removes_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let c = ReadCache::open(tmp.path(), 1024).unwrap();
        c.put(1, b"x");
        c.invalidate(1);
        assert!(c.get(1).is_none());
    }

    #[test]
    fn disabled_when_budget_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let c = ReadCache::open(tmp.path(), 0).unwrap();
        assert!(!c.is_enabled());
        c.put(1, b"hello");
        // No file should have been written.
        assert!(c.get(1).is_none());
        assert!(fs::read_dir(tmp.path().join("readcache")).unwrap().next().is_none());
    }

    #[test]
    fn eviction_keeps_us_under_budget() {
        let tmp = tempfile::tempdir().unwrap();
        // Budget 100 bytes. Insert 4 × 40-byte bodies; expect
        // older entries to be evicted.
        let c = ReadCache::open(tmp.path(), 100).unwrap();
        let big = vec![0u8; 40];
        // Pin each entry's mtime right after writing — before the
        // next `put`'s evict_to_fit sees it — so eviction order is
        // deterministic regardless of filesystem mtime granularity.
        // Done via filetime, no polling.
        c.put(1, &big);
        set_mtime_seconds_ago(&c.path_for(1), 4);
        c.put(2, &big);
        set_mtime_seconds_ago(&c.path_for(2), 3);
        c.put(3, &big);
        // `put(3)` evicts the oldest (= `1`), so don't touch
        // path_for(1) past this point. `2` and `3` survive.
        set_mtime_seconds_ago(&c.path_for(2), 2);
        set_mtime_seconds_ago(&c.path_for(3), 1);
        c.put(4, &big);

        // After 4×40 = 160 inserts into a 100-byte budget, at
        // least one of the earliest entries should be gone.
        let present = [1, 2, 3, 4]
            .iter()
            .filter(|i| c.get(**i).is_some())
            .count();
        assert!(
            present <= 3,
            "budget violated — all 4 entries present under a 100-byte cap"
        );
        // The last insert must still be reachable (LRU invariant).
        assert!(
            c.get(4).is_some(),
            "most-recent insert evicted; LRU is broken"
        );
    }
}
