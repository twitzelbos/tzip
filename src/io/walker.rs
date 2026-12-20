//! Directory scan.
//!
//! On external / spinning drives, a jwalk-style parallel walk can already
//! cause seek storms. We keep the walker to a modest thread count, and let
//! the pipeline throttle reads separately from CPU work.

use anyhow::{Context, Result};
use jwalk::WalkDirGeneric;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::platform::OwnedDirFd;

#[derive(Clone)]
pub struct WorkItem {
    /// Absolute filesystem path (kept for logging + fallback open)
    pub path: PathBuf,
    /// Name inside the archive (forward-slash, no leading slash)
    pub name_in_archive: String,
    /// File size in bytes (from fs::metadata)
    pub size: u64,
    /// Modified time as MS-DOS (date, time) tuple
    pub mtime: (u16, u16),
    /// Optional shared directory fd. When present, the reader uses
    /// `openat(dirfd, basename)` to skip path resolution.
    pub dirfd: Option<Arc<OwnedDirFd>>,
    /// Basename component within `dirfd`, when `dirfd` is set.
    pub basename: Option<std::ffi::OsString>,
    /// Pre-computed `external_attr` value for the ZIP CDR. Bits 16..31
    /// are the Unix st_mode (type + permissions); low bits can carry
    /// DOS attribute flags. Zero asks the writer for its legacy
    /// 0o100644 default.
    pub external_attr: u32,
    /// #242 per-entry recipient override. When `Some`, the encoder
    /// re-wraps THIS item for exactly these recipients instead of
    /// the global `opts.recipients`. Writable PQC mounts (#242)
    /// populate this from each dirty entry's original wrap set so
    /// the archive's per-entry access-control contract survives
    /// an edit. `None` = fall back to `opts.recipients` (the create
    /// / mount-replacement path from #240).
    pub pqc_recipient_override: Option<Arc<Vec<crate::pqc::kem::HybridRecipientPublicKey>>>,
}

impl std::fmt::Debug for WorkItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkItem")
            .field("path", &self.path)
            .field("name_in_archive", &self.name_in_archive)
            .field("size", &self.size)
            .field("dirfd", &self.dirfd.as_ref().map(|d| d.as_raw()))
            .finish()
    }
}

pub struct WalkOpts<'a> {
    pub roots: &'a [PathBuf],
    pub exclude: &'a [String],
    pub sort: bool,
    pub walk_threads: usize,
    /// If true, store just each root's basename in the archive (legacy
    /// tzip behavior). If false (default), preserve the CLI-given path
    /// with leading `/` stripped for absolute paths — matches `zip -r`.
    pub basename_only: bool,
}

/// Derive the archive-name prefix for a root as the user typed it on
/// the CLI. Matches `zip -r` convention: strip leading `/` for absolute
/// paths, trim trailing `/`, otherwise use the path as-is. The
/// `basename_only` variant keeps the legacy tzip behavior of using just
/// the last path component.
///
/// `tzip mount`'s commit path overrides this to return `""` regardless
/// of the root shape via [`with_empty_archive_prefix`]; that lets it
/// pass an absolute staging directory as the walker root while still
/// getting archive-entry names relative to that directory.
pub(crate) fn archive_prefix_for_root(cli_root: &Path, basename_only: bool) -> String {
    if EMPTY_ARCHIVE_PREFIX.with(|f| f.get()) {
        return String::new();
    }
    if basename_only {
        cli_root
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        let s = cli_root.to_string_lossy();
        s.trim_start_matches('/').trim_end_matches('/').to_string()
    }
}

std::thread_local! {
    static EMPTY_ARCHIVE_PREFIX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with [`archive_prefix_for_root`] forced to return `""`.
///
/// Thread-local — only the calling thread sees the override. Workers
/// spawned by jwalk / Rayon inherit nothing from here, so the override
/// MUST wrap the `walk_stream` call site completely (the walker's own
/// call to `archive_prefix_for_root` on `cli_root` happens on the
/// calling thread before jwalk spawns workers, which is exactly the
/// site that needs the override). Call `tzip mount`'s commit path
/// (`VirtualFs::commit_internal`) uses this to pass an absolute
/// staging path as the walker root without the usual basename or
/// stripped-leading-slash prefix leaking into archive entry names.
pub fn with_empty_archive_prefix<R>(f: impl FnOnce() -> R) -> R {
    EMPTY_ARCHIVE_PREFIX.with(|f_flag| f_flag.set(true));
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            EMPTY_ARCHIVE_PREFIX.with(|f_flag| f_flag.set(false));
        }
    }
    let _g = Guard;
    f()
}

/// Batch walk: collects the whole tree before returning. Used only for
/// `--sort` where deterministic ordering requires the full list up front.
pub fn walk(opts: WalkOpts) -> Result<Vec<WorkItem>> {
    let (tx, rx) = crossbeam_channel::unbounded::<WorkItem>();
    walk_stream(opts.roots, opts.exclude, opts.walk_threads, opts.basename_only, tx)?;
    let mut items: Vec<WorkItem> = rx.into_iter().collect();
    if opts.sort {
        items.sort_by(|a, b| a.name_in_archive.cmp(&b.name_in_archive));
    } else {
        items.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(items)
}

/// Streaming walk: sends every discovered `WorkItem` into `tx` as soon as
/// it's found. Returns when the walk is done and drops `tx`, which
/// terminates any downstream `recv` loop.
///
/// This is what unblocks the "cold-cache external drive" case — the reader
/// pool starts pulling files the instant the first directory listing lands,
/// instead of waiting for the entire tree to enumerate.
pub fn walk_stream(
    roots: &[PathBuf],
    exclude: &[String],
    walk_threads: usize,
    basename_only: bool,
    tx: crossbeam_channel::Sender<WorkItem>,
) -> Result<()> {
    for cli_root in roots {
        let root = cli_root
            .canonicalize()
            .with_context(|| format!("canonicalize {}", cli_root.display()))?;

        let base_dir = if root.is_file() {
            root.parent().unwrap_or(Path::new("")).to_path_buf()
        } else {
            root.clone()
        };
        let base_name = archive_prefix_for_root(cli_root, basename_only);

        if root.is_file() {
            let meta = std::fs::metadata(&root)?;
            if !is_excluded(&base_name, exclude) {
                let item = build_item(&root, &base_name, &meta)?;
                if tx.send(item).is_err() {
                    return Ok(());
                }
            }
            continue;
        }

        // `read_metadata: true` (the jwalk default) means each entry's
        // metadata is filled during the readdir sweep — one fewer stat call
        // per file on Linux and a cache hit on macOS.
        let walker = WalkDirGeneric::<((), ())>::new(&root)
            .parallelism(jwalk::Parallelism::RayonNewPool(walk_threads.max(1)))
            .skip_hidden(false)
            .follow_links(false);

        for entry in walker {
            let entry = entry.with_context(|| format!("walk {}", root.display()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let full = entry.path();
            let rel = full.strip_prefix(&base_dir).unwrap_or(&full);
            let name = archive_name(&base_name, rel);
            if is_excluded(&name, exclude) {
                continue;
            }
            let meta = entry
                .metadata()
                .with_context(|| format!("stat {}", full.display()))?;
            let item = build_item(&full, &name, &meta)?;
            if tx.send(item).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn build_item(path: &Path, name: &str, meta: &std::fs::Metadata) -> Result<WorkItem> {
    let mtime = dos_time_from_meta(meta);
    Ok(WorkItem {
        path: path.to_path_buf(),
        name_in_archive: name.to_string(),
        size: meta.len(),
        mtime,
        dirfd: None,
        basename: None,
        external_attr: external_attr_from_meta(meta),
        pqc_recipient_override: None,
    })
}

/// Build a ZIP `external_attr` word from a `std::fs::Metadata`. On Unix
/// this is `mode << 16` (taking the full st_mode, type bits included —
/// the reader masks those off). On Windows we leave it zero so the
/// writer's legacy default (0o100644 for files) kicks in; proper DOS
/// attribute encoding is a follow-up.
#[cfg(unix)]
fn external_attr_from_meta(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    (meta.mode() & 0o177777) << 16
}

#[cfg(not(unix))]
fn external_attr_from_meta(_meta: &std::fs::Metadata) -> u32 {
    0
}

fn archive_name(base_name: &str, rel: &Path) -> String {
    // `to_string_lossy()` returns a `Cow`; it borrows on valid UTF-8
    // and only allocates on invalid sequences. Only convert `\` → `/`
    // on Windows; on Unix the backslash is a legal filename byte, and
    // the previous unconditional `.replace('\\', "/")` always
    // allocated a fresh String per walked entry.
    let rel_cow = rel.to_string_lossy();
    #[cfg(windows)]
    let rel_str: std::borrow::Cow<'_, str> = if rel_cow.contains('\\') {
        std::borrow::Cow::Owned(rel_cow.replace('\\', "/"))
    } else {
        rel_cow
    };
    #[cfg(not(windows))]
    let rel_str = rel_cow;
    let rel_trim = rel_str.trim_start_matches('/');
    if base_name.is_empty() {
        rel_trim.to_string()
    } else if rel_trim.is_empty() {
        base_name.to_string()
    } else {
        let mut out = String::with_capacity(base_name.len() + 1 + rel_trim.len());
        out.push_str(base_name);
        out.push('/');
        out.push_str(rel_trim);
        out
    }
}

pub(crate) fn is_excluded(name: &str, globs: &[String]) -> bool {
    // Simple glob: only `*` supported for now. Full glob crate can slot in later.
    globs.iter().any(|g| glob_match(g, name))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    // Very small glob: `*` matches any run of chars, `?` matches one.
    // Anchored on both ends.
    fn recur(p: &[u8], t: &[u8]) -> bool {
        match (p.first(), t.first()) {
            (None, None) => true,
            (Some(b'*'), _) => {
                // try matching zero or more chars
                if recur(&p[1..], t) {
                    return true;
                }
                if let Some((_, rest)) = t.split_first() {
                    return recur(p, rest);
                }
                false
            }
            (Some(b'?'), Some(_)) => recur(&p[1..], &t[1..]),
            (Some(pc), Some(tc)) if pc == tc => recur(&p[1..], &t[1..]),
            _ => false,
        }
    }
    recur(pattern.as_bytes(), text.as_bytes())
}

fn dos_time_from_meta(meta: &std::fs::Metadata) -> (u16, u16) {
    use std::time::UNIX_EPOCH;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    unix_to_dos(mtime)
}

pub(crate) use crate::dos_time::unix_to_dos;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_default_basename_matches_file_name() {
        assert_eq!(
            archive_prefix_for_root(Path::new("/tmp/xyz/corpus"), true),
            "corpus"
        );
    }

    #[test]
    fn prefix_default_fullpath_strips_leading_slash() {
        assert_eq!(
            archive_prefix_for_root(Path::new("/tmp/xyz/corpus"), false),
            "tmp/xyz/corpus"
        );
    }

    #[test]
    fn with_empty_archive_prefix_overrides_both_modes() {
        with_empty_archive_prefix(|| {
            assert_eq!(archive_prefix_for_root(Path::new("/tmp/xyz/corpus"), true), "");
            assert_eq!(archive_prefix_for_root(Path::new("/tmp/xyz/corpus"), false), "");
            assert_eq!(archive_prefix_for_root(Path::new("corpus"), true), "");
        });
        // After the closure returns the guard drops and the override lifts.
        assert_eq!(
            archive_prefix_for_root(Path::new("/tmp/xyz/corpus"), true),
            "corpus"
        );
    }

    #[test]
    fn empty_prefix_override_restored_on_panic() {
        let _ = std::panic::catch_unwind(|| {
            with_empty_archive_prefix(|| {
                panic!("bail");
            });
        });
        // Guard's Drop should have cleared the flag even through unwind.
        assert_eq!(
            archive_prefix_for_root(Path::new("/tmp/xyz/corpus"), true),
            "corpus"
        );
    }
}
