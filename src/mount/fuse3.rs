//! Linux FUSE3 adapter — thin shim between `fuser::Filesystem` and the
//! platform-agnostic `VirtualFs`.
//!
//! Two operating modes:
//!   - **Read-only (default)**: serves getattr/lookup/readdir/read.
//!   - **Writable (`--write`)**: additionally serves create/write/
//!     unlink/mkdir/rmdir/setattr(size). All edits are journaled in
//!     memory inside `VirtualFs`; the backing archive is untouched
//!     until this adapter calls `vfs.commit()` on unmount. Commit
//!     delegates to `pipeline::run` with `update + atomic` semantics,
//!     so a crash before unmount loses in-memory changes but never
//!     corrupts the archive.

use anyhow::{bail, Context, Result};
use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyWrite, Request,
};
use signal_hook::{consts::SIGINT, consts::SIGTERM, iterator::Signals};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::vfs::{Attr, NodeKind, VirtualFs, ROOT_INO};
use super::MountOptions;
use crate::reader;

const TTL: Duration = Duration::from_secs(1);

pub fn mount(opts: MountOptions) -> Result<()> {
    // Writable targets:
    //   * local filesystem path — pipeline::run atomic-rename commit.
    //   * `s3://bucket/key` — multipart-upload + If-Match CAS commit,
    //     via `update::run_update_s3`. The S3 writer handles atomic
    //     semantics server-side (`CompleteMultipartUpload`).
    //   * `http(s)://host/archive.zip` — commits via `update_http::
    //     run_update_http_serve` against a `tzip serve
    //     --serve-protocol s3-subset` endpoint. Download → local
    //     update → PUT with If-Match. 412 on concurrent modification.
    let is_s3 = opts.archive_spec.starts_with("s3://");
    let is_http = opts.archive_spec.starts_with("http://")
        || opts.archive_spec.starts_with("https://");
    let writable = opts.write;

    // #128 design risk #1: single-writer lock. Writable local
    // mounts take an exclusive flock on `<archive>.tzip-mount.lock`
    // BEFORE opening the archive so two concurrent mount sessions
    // can't race the journal + commit path. S3 / HTTP mounts rely
    // on If-Match CAS; read-only mounts have no shared mutable
    // state to protect. The lock is kept alive by `_mount_lock`
    // for the whole scope and releases on drop.
    let _mount_lock = if writable && !is_s3 && !is_http {
        let archive_path = std::fs::canonicalize(&opts.archive_spec)
            .with_context(|| {
                format!("canonicalize archive path {}", opts.archive_spec)
            })?;
        Some(
            crate::mount::mount_lock::MountLock::try_acquire(&archive_path)
                .context("acquire single-writer mount lock")?,
        )
    } else {
        None
    };

    // Open the archive once using the usual local/URL/S3 dispatch.
    let archive = reader::open_archive(&opts.archive_spec)
        .with_context(|| format!("open archive {}", opts.archive_spec))?;

    // Archive path we carry through to commit. For a local writable
    // mount we canonicalize so the commit path still resolves after
    // commit() chdirs into its staging tempdir. For s3:// and
    // http(s):// we keep the URL verbatim — the matching dispatch
    // branch parses it back.
    let archive_path = if writable && !is_s3 && !is_http {
        std::fs::canonicalize(&opts.archive_spec)
            .with_context(|| format!("canonicalize archive path {}", opts.archive_spec))?
    } else if writable && (is_s3 || is_http) {
        PathBuf::from(&opts.archive_spec)
    } else {
        PathBuf::new()
    };

    // Shed the reader-side `OpenedArchive` wrapper (which carries
    // the remote fingerprint for per-worker If-Match) and pass the
    // plain `Archive` into VirtualFs — the mount keeps the single
    // backing source for its life, so the per-worker pinning path
    // doesn't apply here.
    let archive = {
        // The wrapper is a transparent `Deref`; we have to move the
        // inner `Archive` out by destructuring, which `OpenedArchive`
        // exposes via `into_archive()`.
        archive.into_archive()
    };
    // #234 phase 2 follow-up: load PQC identities (if any) once up
    // front. Bail here on malformed keys so we never land in the
    // VFS loop only to fail on first read.
    //
    // #238 writable gate: a `--write --identity` mount without a
    // commit-time recipient set would silently downgrade touched
    // PQC entries to plaintext Deflate (commit_options() would
    // pass `recipients: vec![]` to pipeline::run). Resolution
    // Option 2 — require at least one `--recipient` in that
    // combination; on commit every re-emitted entry lands wrapped
    // for exactly that recipient set. Unmodified entries pass
    // through verbatim and keep their original wrap untouched.
    let identities: Vec<crate::pqc::HybridIdentity> = if opts.identities.is_empty() {
        Vec::new()
    } else {
        if writable && opts.recipients.is_empty() {
            bail!(
                "tzip mount --identity with --write requires at least one \
                 --recipient PUB.pem so the commit path can re-wrap touched \
                 entries (#238). Without one, dirty bodies would land back \
                 on disk as plaintext Deflate. Mount read-only to decrypt, \
                 or pass --recipient to opt into the re-wrap on commit."
            );
        }
        opts.identities
            .iter()
            .map(|p| crate::pqc::read_hybrid_priv_file(p))
            .collect::<Result<_>>()
            .context("load --identity key(s) for mount")?
    };

    // Validate recipient public keys up front so a malformed key
    // trips here, not several minutes later on unmount. Only on the
    // writable + identity path — a read-only mount can ignore any
    // stray --recipient the operator tacked on (treated as a no-op).
    let commit_recipients: Vec<PathBuf> =
        if writable && !identities.is_empty() && !opts.recipients.is_empty() {
            for p in &opts.recipients {
                crate::pqc::read_hybrid_pub_file(p).with_context(|| {
                    format!("load --recipient key {}", p.display())
                })?;
            }
            if !opts.quiet {
                eprintln!(
                    "tzip mount: --write --identity will re-wrap touched entries \
                     for {} recipient(s) on commit (replaces original wrap set \
                     for dirty entries; unmodified entries pass through verbatim)",
                    opts.recipients.len()
                );
            }
            opts.recipients.clone()
        } else {
            Vec::new()
        };

    // #242: resolve the set of recipient fingerprints the archive
    // actually carries. For a writable PQC mount this is what makes
    // per-entry preservation work — every fingerprint maps to a
    // concrete HybridRecipientPublicKey the commit path can re-wrap
    // against. The adapter does the resolution here (not in VFS) so
    // we can bail BEFORE the mount succeeds if any fingerprint is
    // unresolved. Non-writable or non-PQC mounts skip this entirely.
    //
    // #250: in the same probe, collect names of entries whose wrap
    // extra is the pre-#242 v1 format (no per-recipient fingerprints).
    // v1 wraps can't be preserved per-entry — resolver would see an
    // empty required set and silently fall back to replacement
    // semantics. Bail here unless the operator opted into narrowing.
    let resolved_recipients = if writable && !identities.is_empty() {
        let mut required: std::collections::HashSet<[u8; 16]> =
            std::collections::HashSet::new();
        let mut v1_names: Vec<String> = Vec::new();
        {
            // Hit the archive once to pull per-entry fingerprints
            // and detect v1-format wraps. We can't query the VFS yet
            // (not built), so do the same walk here — matches what
            // VirtualFs::new_full does.
            let probe = reader::open_archive(&opts.archive_spec)
                .with_context(|| format!("re-open archive {} for fingerprint probe", opts.archive_spec))?
                .into_archive();
            for entry in probe.iter_entries() {
                if let Some(wrap) = &entry.pq_wrap {
                    if crate::pqc::is_v1_wrap(wrap) {
                        v1_names.push(entry.name.clone());
                    } else if let Ok(fps) = crate::pqc::parse_wrap_fingerprints(wrap) {
                        for fp in fps {
                            required.insert(fp);
                        }
                    }
                }
            }
        }
        if !v1_names.is_empty() {
            let n = v1_names.len();
            let preview: Vec<String> =
                v1_names.iter().take(3).cloned().collect();
            let preview_str = if n > preview.len() {
                format!("{}, …", preview.join(", "))
            } else {
                preview.join(", ")
            };
            if !opts.allow_recipient_narrowing {
                bail!(
                    "tzip mount --write --identity on archive containing \
                     v1-format PQC wraps: fingerprint metadata is missing \
                     on {} entr{} ({}), so per-entry recipient sets cannot \
                     be preserved. Either upgrade the archive by re-packing \
                     with `tzip u --rewrap` (not yet shipped — see issue \
                     #252), or pass --allow-recipient-narrowing with \
                     explicit --recipient keys to accept replacement \
                     semantics.",
                    n,
                    if n == 1 { "y" } else { "ies" },
                    preview_str,
                );
            } else if !opts.quiet {
                eprintln!(
                    "tzip mount: WARNING — {} entr{} use v1-format PQC wraps; \
                     commit will narrow their recipient sets to the \
                     mount-time --recipient list",
                    n,
                    if n == 1 { "y" } else { "ies" },
                );
            }
        }
        super::pqc_keyring::resolve_recipients(
            &required,
            &opts.recipients,
            opts.allow_recipient_narrowing,
        )?
    } else {
        std::collections::HashMap::new()
    };
    if writable
        && !identities.is_empty()
        && !resolved_recipients.is_empty()
        && !opts.quiet
    {
        eprintln!(
            "tzip mount: --write --identity resolved {} recipient pubkey(s) for \
             per-entry preservation (dirty entries re-wrap for their original \
             recipient set; new files use mount-level --recipient set)",
            resolved_recipients.len()
        );
    }

    let vfs = VirtualFs::new_full_v2(
        archive,
        opts.password.clone(),
        opts.cache_mb,
        opts.verbose,
        writable,
        archive_path.clone(),
        identities,
        commit_recipients,
        resolved_recipients,
    )?;
    let mut vfs = vfs;

    // Writable, local archive, and operator hasn't opted out →
    // attach an on-disk journal so `tzip mount --replay-journal`
    // can recover pending edits after a crash. The session dir
    // lives under the user's cache root and is GC'd on a clean
    // commit; after a crash it stays on disk for the replay path.
    if writable && !opts.no_journal {
        let session_dir = super::journal::default_session_dir(&archive_path);
        let read_cache_budget = opts.read_cache_mb.saturating_mul(1024 * 1024);
        vfs.enable_persistence(&session_dir, &archive_path, read_cache_budget)
            .with_context(|| {
                format!(
                    "open write-journal at {} — pass --no-journal to mount without one",
                    session_dir.display()
                )
            })?;
        if !opts.quiet {
            eprintln!(
                "tzip mount: write-journal session {} (recover via `tzip mount --replay-journal {}`)",
                session_dir.display(),
                session_dir.display()
            );
        }
    }

    let vfs = Arc::new(vfs);
    let fs = TzipFs { vfs: Arc::clone(&vfs) };

    let mut mount_opts = vec![
        if writable { MountOption::RW } else { MountOption::RO },
        MountOption::FSName("tzip".into()),
        MountOption::Subtype("tzip".into()),
    ];
    if opts.allow_other {
        mount_opts.push(MountOption::AllowOther);
    }

    // Phase-3 periodic checkpoint. Only arm on a writable local mount
    // with a non-zero interval. Clamp below-10 up to 10 so operators
    // don't accidentally thrash the archive-rewrite path on
    // typo-driven `--checkpoint-every 1`. Spawned here so the handle
    // (quit flag + join handle) can be dropped after `session.run`
    // returns, deterministically shutting the thread down.
    let checkpoint_secs = if writable && opts.checkpoint_every_secs > 0 {
        opts.checkpoint_every_secs.max(10)
    } else {
        0
    };
    let checkpoint_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let checkpoint_handle = if checkpoint_secs > 0 {
        let vfs_cp = Arc::clone(&vfs);
        let stop_cp = Arc::clone(&checkpoint_stop);
        let quiet = opts.quiet;
        Some(thread::spawn(move || {
            run_checkpoint_loop(vfs_cp, stop_cp, checkpoint_secs, quiet);
        }))
    } else {
        None
    };

    if !opts.quiet {
        eprintln!(
            "tzip mount: {} \u{2192} {} ({})",
            opts.archive_spec,
            opts.mountpoint.display(),
            if writable { "rw" } else { "ro" },
        );
        eprintln!(
            "tzip mount: Ctrl-C or `fusermount3 -u {}` to unmount",
            opts.mountpoint.display()
        );
        if writable {
            if checkpoint_secs > 0 {
                eprintln!(
                    "tzip mount: --write mode — periodic checkpoint every {}s; pending changes commit on unmount",
                    checkpoint_secs
                );
            } else {
                eprintln!(
                    "tzip mount: --write mode — pending changes commit on unmount"
                );
            }
        }
    }

    let mut session = fuser::Session::new(fs, &opts.mountpoint, &mount_opts)
        .context("fuser Session::new (is FUSE3 installed?)")?;
    let mut unmounter = session.unmount_callable();

    let signals = Signals::new([SIGINT, SIGTERM])
        .context("register signal handler")?;
    let signals_handle = signals.handle();
    // The watcher must NOT exit on its own after the first signal.
    // `Signals` owns the read end of signal-hook's self-pipe (a Unix
    // socketpair); `signals_handle.close()` below `send()`s a wake
    // byte into the write end without MSG_NOSIGNAL. If the watcher
    // had already broken out of the loop and dropped `Signals`, that
    // send hits a closed peer → SIGPIPE, and since `main` restores
    // SIGPIPE to SIG_DFL the whole process dies silently (exit 141)
    // right after unmount — before the commit below runs, losing
    // every pending edit (#155). So: keep draining until `close()`
    // ends `forever()`, and only unmount once.
    let watcher = thread::spawn(move || {
        let mut signals = signals;
        let mut unmounted = false;
        for sig in signals.forever() {
            if unmounted {
                continue;
            }
            eprintln!("tzip mount: received signal {}, unmounting", sig);
            let _ = unmounter.unmount();
            unmounted = true;
        }
    });

    let run_result = session.run().context("fuser session.run()");

    signals_handle.close();
    let _ = watcher.join();

    // Stop the checkpoint thread BEFORE the final commit so there's
    // no race between the periodic checkpoint and the unmount commit.
    // Both are idempotent, but a concurrent checkpoint mid-shutdown
    // would just waste the stall.
    checkpoint_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Some(h) = checkpoint_handle {
        let _ = h.join();
    }

    // Commit any pending writes. On commit failure we don't delete the
    // original archive — `pipeline::run` in atomic mode rebuilds to a
    // temp file and renames into place only on success, so the worst
    // case is "nothing changed on disk and we yelled about it".
    if writable {
        match vfs.commit() {
            Ok(summary) => {
                if !opts.quiet && (summary.dirty > 0 || summary.tombstoned > 0) {
                    eprintln!(
                        "tzip mount: committed {} new/changed entries, {} deletions",
                        summary.dirty, summary.tombstoned
                    );
                }
            }
            Err(e) => {
                eprintln!("tzip mount: commit FAILED — pending changes not written: {:#}", e);
                return Err(e);
            }
        }
    }

    if !opts.quiet {
        eprintln!("tzip mount: unmounted");
    }
    run_result
}

struct TzipFs {
    vfs: Arc<VirtualFs>,
}

impl Filesystem for TzipFs {
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        match self.vfs.lookup(parent, name.as_bytes()) {
            Some(attr) => reply.entry(&TTL, &to_file_attr(attr, self.vfs.is_writable()), 0),
            None => reply.error(libc::ENOENT),
        }
    }

    fn getattr(&mut self, _req: &Request, ino: u64, reply: ReplyAttr) {
        match self.vfs.getattr(ino) {
            Some(attr) => reply.attr(&TTL, &to_file_attr(attr, self.vfs.is_writable())),
            None => reply.error(libc::ENOENT),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request,
        ino: u64,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        // chmod: persist via vfs.chmod, which also CoWs an archive-backed
        // file so the mode change makes it through commit.
        if let Some(new_mode) = mode {
            if let Err(e) = self.vfs.chmod(ino, new_mode) {
                reply.error(errno_for(&e));
                return;
            }
        }
        // mtime: translate TimeOrNow to Unix seconds. UID/GID/ctime are
        // intentionally accepted silently (no persistence yet) so tools
        // like `install -m` / `cp -p` don't error on them.
        if let Some(t) = mtime {
            let secs = match t {
                fuser::TimeOrNow::Now => {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0)
                }
                fuser::TimeOrNow::SpecificTime(st) => st
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            };
            if let Err(e) = self.vfs.set_mtime(ino, secs) {
                reply.error(errno_for(&e));
                return;
            }
        }
        if let Some(new_size) = size {
            if let Err(e) = self.vfs.truncate(ino, new_size) {
                eprintln!("tzip mount: truncate ino={} err: {:#}", ino, e);
                reply.error(libc::EIO);
                return;
            }
        }
        match self.vfs.getattr(ino) {
            Some(attr) => reply.attr(&TTL, &to_file_attr(attr, self.vfs.is_writable())),
            None => reply.error(libc::ENOENT),
        }
    }

    fn rename(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        match self.vfs.rename(parent, name.as_bytes(), new_parent, new_name.as_bytes()) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno_for(&e)),
        }
    }

    fn open(&mut self, _req: &Request, ino: u64, _flags: i32, reply: fuser::ReplyOpen) {
        // Writable mounts: return FOPEN_DIRECT_IO so the kernel
        // doesn't buffer reads/writes in its page cache. Without
        // this, a `fs::write` followed immediately by `fs::read`
        // may be served entirely from the kernel cache — tzip's
        // VFS never sees the write, and the eventual unmount
        // commit flushes nothing. Observed on ubuntu CI as
        // `mount_write_overwrites_existing_entry` → "0
        // new/changed entries, 1 deletions" with the archive
        // still carrying the pre-write body.
        //
        // Direct I/O means every read/write syscall round-trips
        // to tzip. Performance cost on cache-friendly workloads
        // is real but modest, and correctness beats throughput
        // for a mount that's supposed to commit on unmount.
        //
        // Read-only mounts keep the default cache-friendly flags
        // — there are no writes to lose, and cache invalidation
        // is uninteresting.
        const FOPEN_DIRECT_IO: u32 = 1 << 0;
        let open_flags = if self.vfs.is_writable() {
            FOPEN_DIRECT_IO
        } else {
            0
        };
        match self.vfs.getattr(ino) {
            Some(a) if a.kind == NodeKind::File => reply.opened(0, open_flags),
            Some(_) => reply.error(libc::EISDIR),
            None => reply.error(libc::ENOENT),
        }
    }

    fn create(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        // Mirror open()'s FOPEN_DIRECT_IO return on the writable
        // path. Without this, the kernel buffers writes to a freshly-
        // CREATED file in its page cache — a subsequent SIGTERM /
        // unmount before cache flush loses the write and the commit
        // sees an empty dirty set. Observed on ubuntu CI as
        // `mount_write_creates_new_file_committed_on_unmount` →
        // "committed 0 new/changed entries". #149 fixed the same
        // class of bug for the open() path but missed this one.
        const FOPEN_DIRECT_IO: u32 = 1 << 0;
        let open_flags = if self.vfs.is_writable() {
            FOPEN_DIRECT_IO
        } else {
            0
        };
        match self.vfs.create(parent, name.as_bytes()) {
            Ok(attr) => reply.created(
                &TTL,
                &to_file_attr(attr, self.vfs.is_writable()),
                0,
                0,
                open_flags,
            ),
            Err(e) => {
                let msg = format!("{}", e);
                let errno = if msg.contains("EEXIST") {
                    libc::EEXIST
                } else if msg.contains("read-only") {
                    libc::EROFS
                } else {
                    eprintln!("tzip mount: create {:?} err: {:#}", name, e);
                    libc::EIO
                };
                reply.error(errno);
            }
        }
    }

    fn write(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        match self.vfs.write(ino, offset as u64, data) {
            Ok(_new_size) => reply.written(data.len() as u32),
            Err(e) => {
                let msg = format!("{}", e);
                let errno = if msg.contains("read-only") {
                    libc::EROFS
                } else {
                    eprintln!("tzip mount: write ino={} err: {:#}", ino, e);
                    libc::EIO
                };
                reply.error(errno);
            }
        }
    }

    fn unlink(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        match self.vfs.unlink(parent, name.as_bytes()) {
            Ok(()) => reply.ok(),
            Err(e) => {
                let msg = format!("{}", e);
                let errno = if msg.contains("ENOENT") || msg.contains("EISDIR") {
                    libc::ENOENT
                } else if msg.contains("read-only") {
                    libc::EROFS
                } else {
                    eprintln!("tzip mount: unlink {:?} err: {:#}", name, e);
                    libc::EIO
                };
                reply.error(errno);
            }
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        match self.vfs.mkdir(parent, name.as_bytes()) {
            Ok(attr) => reply.entry(&TTL, &to_file_attr(attr, self.vfs.is_writable()), 0),
            Err(e) => {
                let msg = format!("{}", e);
                let errno = if msg.contains("EEXIST") {
                    libc::EEXIST
                } else if msg.contains("read-only") {
                    libc::EROFS
                } else {
                    eprintln!("tzip mount: mkdir {:?} err: {:#}", name, e);
                    libc::EIO
                };
                reply.error(errno);
            }
        }
    }

    fn rmdir(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        match self.vfs.rmdir(parent, name.as_bytes()) {
            Ok(()) => reply.ok(),
            Err(e) => {
                let msg = format!("{}", e);
                let errno = if msg.contains("ENOTEMPTY") {
                    libc::ENOTEMPTY
                } else if msg.contains("ENOENT") || msg.contains("ENOTDIR") {
                    libc::ENOENT
                } else if msg.contains("read-only") {
                    libc::EROFS
                } else {
                    eprintln!("tzip mount: rmdir {:?} err: {:#}", name, e);
                    libc::EIO
                };
                reply.error(errno);
            }
        }
    }

    fn fsync(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        // Per-file fsync is a no-op — commit happens at unmount. This
        // avoids partial-commit states on a running mount at the cost
        // of making `sync(1)` not actually persist mid-mount.
        reply.ok();
    }

    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        match self.vfs.read(ino, offset as u64, size) {
            Ok(bytes) => reply.data(&bytes),
            Err(e) => {
                eprintln!("tzip mount: read ino={} err: {:#}", ino, e);
                reply.error(libc::EIO);
            }
        }
    }

    fn opendir(&mut self, _req: &Request, ino: u64, _flags: i32, reply: fuser::ReplyOpen) {
        match self.vfs.getattr(ino) {
            Some(a) if a.kind == NodeKind::Dir => reply.opened(0, 0),
            Some(_) => reply.error(libc::ENOTDIR),
            None => reply.error(libc::ENOENT),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let entries = match self.vfs.readdir(ino) {
            Some(e) => e,
            None => {
                reply.error(libc::ENOENT);
                return;
            }
        };
        let synthetic = [
            (ino, FileType::Directory, b".".to_vec()),
            (ino, FileType::Directory, b"..".to_vec()),
        ];
        let mut cur_offset = 1i64;
        for (child_ino, _kind, name) in synthetic {
            if offset < cur_offset {
                if reply.add(child_ino, cur_offset, FileType::Directory, OsStr::from_bytes(&name)) {
                    reply.ok();
                    return;
                }
            }
            cur_offset += 1;
        }
        for (child_ino, kind, name) in entries {
            if offset < cur_offset {
                let ft = match kind {
                    NodeKind::Dir => FileType::Directory,
                    NodeKind::File => FileType::RegularFile,
                };
                if reply.add(child_ino, cur_offset, ft, OsStr::from_bytes(&name)) {
                    reply.ok();
                    return;
                }
            }
            cur_offset += 1;
        }
        reply.ok();
    }

    fn release(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _flags: i32,
        _lock: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn releasedir(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _flags: i32,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }
}

fn to_file_attr(a: Attr, writable: bool) -> FileAttr {
    let time = unix_to_system(a.mtime_unix);
    let default_perm = |is_dir: bool| -> u16 {
        match (is_dir, writable) {
            (true, true) => 0o755,
            (true, false) => 0o555,
            (false, true) => 0o644,
            (false, false) => 0o444,
        }
    };
    let (kind, perm, nlink) = match a.kind {
        NodeKind::Dir => {
            // Honour a chmod'd mode if the user set one; strip type
            // bits + extras down to the standard rwx + setuid/setgid/sticky.
            let p = a
                .mode
                .map(|m| (m & 0o7777) as u16)
                .unwrap_or_else(|| default_perm(true));
            (FileType::Directory, p, 2)
        }
        NodeKind::File => {
            let p = a
                .mode
                .map(|m| (m & 0o7777) as u16)
                .unwrap_or_else(|| default_perm(false));
            (FileType::RegularFile, p, 1)
        }
    };
    FileAttr {
        ino: a.ino,
        size: a.size,
        blocks: (a.size + 511) / 512,
        atime: time,
        mtime: time,
        ctime: time,
        crtime: time,
        kind,
        perm,
        nlink,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

/// Map a `VirtualFs` anyhow error to the closest POSIX errno for the
/// FUSE reply. Scrapes the error message for the familiar `EEXIST` /
/// `ENOENT` / `ENOTEMPTY` / `read-only` / `EISDIR` / `EINVAL` /
/// `ENOTDIR` keywords tzip's VFS raises.
fn errno_for(err: &anyhow::Error) -> i32 {
    let msg = format!("{err:#}");
    if msg.contains("read-only") {
        libc::EROFS
    } else if msg.contains("EEXIST") {
        libc::EEXIST
    } else if msg.contains("ENOTEMPTY") {
        libc::ENOTEMPTY
    } else if msg.contains("ENOENT") || msg.contains("EISDIR") || msg.contains("ENOTDIR") {
        libc::ENOENT
    } else if msg.contains("EINVAL") {
        libc::EINVAL
    } else {
        eprintln!("tzip mount: op err: {:#}", err);
        libc::EIO
    }
}

fn unix_to_system(ts: i64) -> SystemTime {
    if ts <= 0 {
        return UNIX_EPOCH;
    }
    UNIX_EPOCH + Duration::from_secs(ts as u64)
}

// Silence an otherwise-unused helper that the rest of the module no
// longer references.
#[allow(dead_code)]
fn _root_ino_is_one() -> u64 {
    ROOT_INO
}

// Silence an otherwise-unused import (anyhow::bail) that we may or
// may not touch depending on which error branches are compiled.
#[allow(dead_code)]
fn _touch_bail() -> anyhow::Result<()> {
    bail!("placeholder");
}

/// Background-thread driver for Phase-3 periodic checkpoints.
/// Wakes every `interval_secs` (polled in 1-second slices so SIGINT
/// shutdown feels responsive), calls `vfs.checkpoint()`, and exits
/// cleanly when `stop` flips to `true`. Failures from checkpoint
/// are logged but don't terminate the loop — a failed checkpoint
/// leaves dirty state in place for the next attempt (and for the
/// final unmount commit as last-resort).
fn run_checkpoint_loop(
    vfs: Arc<super::vfs::VirtualFs>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    interval_secs: u64,
    quiet: bool,
) {
    let mut ticks = 0u64;
    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
        thread::sleep(Duration::from_secs(1));
        ticks += 1;
        if ticks < interval_secs {
            continue;
        }
        ticks = 0;
        match vfs.checkpoint() {
            Ok(summary) => {
                if !quiet && (summary.dirty > 0 || summary.tombstoned > 0) {
                    eprintln!(
                        "tzip mount: checkpoint — {} dirty entries, {} deletions flushed",
                        summary.dirty, summary.tombstoned
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "tzip mount: WARNING — periodic checkpoint failed: {:#}. \
                     Dirty state retained; next checkpoint will retry.",
                    e
                );
            }
        }
    }
}
