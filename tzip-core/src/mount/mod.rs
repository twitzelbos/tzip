//! `tzip mount` — read-only filesystem view of a ZIP archive.
//!
//! Platform layers:
//! - **Linux**: `fuse3` via the `fuser` crate (shipped in this release).
//! - **macOS**: FSKit on macOS 15+ is a planned follow-up PR requiring a
//!   Swift bridge module. On any non-Linux host, `tzip mount` fails
//!   fast with a clear "planned follow-up" message.
//!
//! The platform-agnostic logic (directory tree built from the CDR,
//! per-entry decompressed-body LRU cache, password-protected AES reads)
//! lives in `vfs.rs` and is driven by the platform adapter.

// VFS is cross-platform now — both the Linux FUSE3 adapter and the macOS
// FSKit adapter (behind the `fskit` feature) call into it.
pub mod read_cache;
pub mod vfs;

// Persistent write-journal for `--write` mounts (issue #128 Phase 1.B).
pub mod journal;

// Replay driver for interrupted mount sessions (issue #128 Phase 2).
// Walks a persisted journal and re-applies it against a fresh VFS.
pub mod replay;

// Single-writer lock for `--write` mounts (issue #128 design risk #1).
// Keeps two concurrent writable mounts from racing each other's
// journals + commit paths. Unix-only; FUSE and FSKit both link.
#[cfg(unix)]
pub mod mount_lock;

// #242: per-entry recipient preservation — the keyring + --recipient
// resolver that turns the fingerprint set captured from an archive's
// wrap extras into concrete HybridRecipientPublicKey values the
// commit path can re-wrap dirty entries against.
pub mod pqc_keyring;

#[cfg(target_os = "linux")]
pub mod fuse3;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod fskit;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod fskit_abi;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod fskit_install;

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub mod keychain;

use anyhow::Result;
use std::path::PathBuf;

/// What `tzip mount` should do. On macOS with `--features fskit`,
/// install/uninstall manage the FSKit system extension; on Linux they
/// aren't applicable.
pub enum MountAction {
    Mount(MountOptions),
    /// Replay a previously-interrupted writable-mount session from
    /// its on-disk journal. Doesn't mount — runs the replay driver
    /// and exits. Platform-agnostic.
    Replay(ReplayOptions),
    #[cfg(all(target_os = "macos", feature = "fskit"))]
    Install,
    #[cfg(all(target_os = "macos", feature = "fskit"))]
    Uninstall,
}

/// Options for the `--replay-journal` path. The journal header
/// carries the archive path; `archive_override` wins when set,
/// useful for the case where the archive has moved since the
/// session.
pub struct ReplayOptions {
    pub session_dir: PathBuf,
    pub archive_override: Option<PathBuf>,
    pub password: Option<String>,
    pub cache_mb: usize,
    pub quiet: bool,
    pub verbose: bool,
}

/// Options forwarded to the platform mount implementation. On stub
/// builds (no fskit, no FUSE) the fields go unused — silence warnings.
#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", feature = "fskit"))),
    allow(dead_code)
)]
pub struct MountOptions {
    /// Archive spec (local path, `http(s)://…` URL, or `s3://bucket/key`).
    pub archive_spec: String,
    pub mountpoint: PathBuf,
    pub cache_mb: usize,
    pub allow_other: bool,
    pub password: Option<String>,
    pub quiet: bool,
    pub verbose: bool,
    /// Open the mount read-write. Linux FUSE3 only in this release;
    /// Local archives only — HTTP/S3 mounts ignore this and stay RO.
    pub write: bool,
    /// Skip the on-disk journal that `--write` auto-enables (giving
    /// up Phase-2 replay recovery). Ignored when `write` is false.
    pub no_journal: bool,
    /// Phase-3 periodic-checkpoint interval in seconds. `0` disables
    /// the background thread (unmount-only commit, pre-#128 Phase-3
    /// behaviour). Non-zero values below 10 are clamped up to 10 by
    /// the adapter to avoid thrashing.
    pub checkpoint_every_secs: u64,
    /// Phase-3.3b disk-backed read-cache size budget in MiB. `0`
    /// disables (RAM-only reads). Only engaged on a writable mount
    /// that also has a journal attached — `--no-journal` skips it
    /// regardless.
    pub read_cache_mb: u64,
    /// #234 phase 2 follow-up: hybrid PQC identity key files. Loaded
    /// at mount time and attached to the VFS so method-65532 bodies
    /// decrypt transparently on read. Empty = no PQC identity.
    pub identities: Vec<PathBuf>,
    /// #238 follow-up: hybrid PQC recipient public key files for the
    /// writable-mount commit path. Required when `write` and
    /// `identities` are both set, otherwise `commit_options()` would
    /// re-emit dirty bodies as plaintext Deflate and silently
    /// downgrade the archive. Empty for read-only or non-PQC mounts.
    pub recipients: Vec<PathBuf>,
    /// #242 opt-in: on a writable PQC mount, fall back to the
    /// mount-level `recipients` set for any entry whose original
    /// wrap carried a recipient fingerprint we couldn't resolve
    /// (missing `--recipient` file and no keyring entry). Without
    /// this flag the mount refuses to open, forcing the operator to
    /// supply every pubkey or opt into the narrowing semantics
    /// explicitly.
    pub allow_recipient_narrowing: bool,
}

/// Dispatch for the MountAction variants.
pub fn dispatch(action: MountAction) -> Result<()> {
    match action {
        MountAction::Mount(opts) => mount(opts),
        MountAction::Replay(opts) => run_replay(opts),
        #[cfg(all(target_os = "macos", feature = "fskit"))]
        MountAction::Install => fskit::install(),
        #[cfg(all(target_os = "macos", feature = "fskit"))]
        MountAction::Uninstall => fskit::uninstall(),
    }
}

/// Driver for `tzip mount --replay-journal <SESSION_DIR>`. Walks
/// the on-disk journal and re-applies it against a fresh VFS over
/// the archive, then commits. See `src/mount/replay.rs` for the
/// detailed algorithm + the deterministic-ino argument that makes
/// the replay sound without an explicit mapping table.
fn run_replay(opts: ReplayOptions) -> Result<()> {
    let summary = replay::replay_session(
        &opts.session_dir,
        opts.archive_override.as_deref(),
        opts.password,
        opts.cache_mb,
        opts.verbose,
    )?;
    if !opts.quiet {
        eprintln!(
            "tzip replay: committed {} ops ({} dirty, {} tombstoned) from {} and cleaned the session dir",
            summary.ops_replayed,
            summary.dirty_committed,
            summary.tombstoned,
            summary.session_dir.display()
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn mount(opts: MountOptions) -> Result<()> {
    fuse3::mount(opts)
}

#[cfg(all(target_os = "macos", feature = "fskit"))]
pub fn mount(opts: MountOptions) -> Result<()> {
    fskit::mount(opts)
}

#[cfg(not(any(target_os = "linux", all(target_os = "macos", feature = "fskit"))))]
pub fn mount(_opts: MountOptions) -> Result<()> {
    anyhow::bail!(
        "`tzip mount` requires Linux (FUSE3) or macOS 15+ built with \
         `--features fskit`. On macOS without the feature, build with \
         `cargo build --features fskit` to enable it."
    )
}
