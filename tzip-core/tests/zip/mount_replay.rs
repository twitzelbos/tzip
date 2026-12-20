//! End-to-end integration test for `tzip mount --replay-journal`
//! (issue #128 Phase 2).
//!
//! Exercises the full attach -> mutate -> simulated-crash -> replay
//! cycle in-process:
//!
//!   1. Shell out to `tzip create` to build a tiny ZIP fixture.
//!   2. Open it as a writable `VirtualFs`, attach a `Journal`.
//!   3. Run a mutation (overwrite an entry's body).
//!   4. DROP the VFS *without* calling `commit()` — simulates a
//!      process death before the mount cleanly unmounted.
//!   5. Verify the session dir still exists on disk (no
//!      `.committed` sentinel; everything's recoverable).
//!   6. Call `replay::replay_session(...)` to pick up the journal.
//!   7. Shell to `tzip cat` and verify the mutations landed.
//!   8. Verify the session dir is gone (clean replay -> GC).
//!
//! Platform-agnostic: no FUSE kernel module needed, no `--features
//! fskit` build. Just `tzip create` / `tzip cat` + the pure-Rust
//! replay path.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use tzip::mount::journal::Journal;
use tzip::mount::replay;
use tzip::mount::vfs::VirtualFs;
use tzip::zipreader::Archive;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run_tzip_cmd(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip")
}

fn run_tzip_create(cwd: &Path, args: &[&str]) {
    let out = run_tzip_cmd(cwd, args);
    assert!(
        out.status.success(),
        "tzip create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn open_archive(path: &Path) -> Archive {
    Archive::open(path).expect("open archive")
}

fn cat_body(archive_path: &Path, name: &str) -> Vec<u8> {
    let out = Command::new(tzip_bin())
        .args(&["cat", archive_path.to_str().unwrap(), name])
        .output()
        .expect("tzip cat");
    assert!(
        out.status.success(),
        "tzip cat failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
fn replay_recovers_pending_write_from_simulated_crash() {
    let tmp = tempfile::tempdir().unwrap();

    // Step 1 - fixture archive.
    fs::write(tmp.path().join("original.txt"), b"before replay\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "original.txt", "-m", "store", "-q"],
    );
    let archive_path = tmp.path().join("out.zip");
    let session_dir = tmp.path().join("sessions").join("s1");

    // Step 2 - writable VFS + attached journal.
    let archive = open_archive(&archive_path);
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        true,
        archive_path.clone(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    let journal = Arc::new(Journal::open(&session_dir, Some(&archive_path)).unwrap());
    vfs.attach_journal(Some(journal.clone()));

    // Find the archive-backed inode for original.txt via readdir.
    // `readdir` returns Vec<(Inode, NodeKind, Vec<u8>)>.
    let children = vfs.readdir(1).expect("readdir root");
    let orig_ino = children
        .iter()
        .find(|(_, _, name)| name.as_slice() == b"original.txt")
        .map(|(ino, _, _)| *ino)
        .expect("original.txt missing from VFS");

    // Step 3 - overwrite the body.
    let new_body = b"AFTER REPLAY: commit via journal\n";
    vfs.write(orig_ino, 0, new_body).unwrap();
    vfs.truncate(orig_ino, new_body.len() as u64).unwrap();

    // Step 4 - SIMULATED CRASH: drop VFS + journal without commit().
    drop(vfs);
    drop(journal);

    // Step 5 - session dir still on disk.
    assert!(session_dir.is_dir(), "session dir vanished on crash");
    assert!(
        !session_dir.join(".committed").exists(),
        ".committed should NOT exist after an unclean drop"
    );
    assert!(
        session_dir.join("journal.v1.jsonl").is_file(),
        "journal log missing"
    );
    assert!(
        session_dir.join("bodies").read_dir().unwrap().count() > 0,
        "no body sidecars on disk"
    );
    // Archive still has the ORIGINAL body - commit never ran.
    assert_eq!(cat_body(&archive_path, "original.txt"), b"before replay\n");

    // Step 6 - replay drives the recovery.
    let summary = replay::replay_session(
        &session_dir,
        None, // archive path comes from the journal header
        None,
        8,
        false,
    )
    .expect("replay");
    assert!(
        summary.ops_replayed >= 2,
        "should have replayed write + truncate, got {}",
        summary.ops_replayed
    );

    // Step 7 - archive now has the MUTATED body.
    assert_eq!(cat_body(&archive_path, "original.txt"), new_body);

    // Step 8 - session dir GC'd after successful replay commit.
    assert!(
        !session_dir.exists(),
        "session dir should be GC'd after successful replay commit"
    );
}

#[test]
fn replay_refuses_when_committed_sentinel_present() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("original.txt"), b"x\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "original.txt", "-m", "store", "-q"],
    );
    let archive_path = tmp.path().join("out.zip");
    let session_dir = tmp.path().join("sessions").join("s-committed");

    // Build a session dir by hand with a valid header + sentinel.
    fs::create_dir_all(session_dir.join("bodies")).unwrap();
    let header = format!(
        r#"{{"version":1,"opened_ms":0,"archive_path":"{}"}}"#,
        archive_path.to_string_lossy().replace('\\', "\\\\")
    );
    fs::write(session_dir.join("journal.v1.jsonl"), header + "\n").unwrap();
    fs::write(session_dir.join(".committed"), b"ok").unwrap();

    let err = replay::replay_session(&session_dir, None, None, 8, false)
        .expect_err("should refuse committed session");
    let full_msg =
        err.to_string() + " " + &err.chain().skip(1).map(|c| c.to_string()).collect::<Vec<_>>().join(" ");
    assert!(
        full_msg.contains("already committed"),
        "error should mention the sentinel: {}",
        full_msg
    );
}

#[test]
fn replay_fails_when_archive_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("session");
    fs::create_dir_all(session_dir.join("bodies")).unwrap();
    fs::write(
        session_dir.join("journal.v1.jsonl"),
        r#"{"version":1,"opened_ms":0,"archive_path":"/tmp/does-not-exist-xyzzy.zip"}
"#,
    )
    .unwrap();
    let err = replay::replay_session(&session_dir, None, None, 8, false)
        .expect_err("should fail on missing archive");
    let full_msg =
        err.to_string() + " " + &err.chain().skip(1).map(|c| c.to_string()).collect::<Vec<_>>().join(" ");
    assert!(
        full_msg.to_lowercase().contains("archive")
            || full_msg.to_lowercase().contains("does not exist"),
        "error should mention the missing archive: {}",
        full_msg
    );
}

#[test]
fn checkpoint_commits_dirty_state_and_rotates_journal() {
    // #128 Phase 3.1: `VirtualFs::checkpoint()` flushes pending
    // edits to the archive, clears in-memory dirty/tombstones,
    // marks the attached journal as committed (so Drop GCs it),
    // and swaps in a fresh journal so post-checkpoint ops get
    // their own session dir.

    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("original.txt"), b"before checkpoint\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "original.txt", "-m", "store", "-q"],
    );
    let archive_path = tmp.path().join("out.zip");
    let first_session = tmp.path().join("sessions").join("A");

    let archive = open_archive(&archive_path);
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        true,
        archive_path.clone(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    let journal = Arc::new(Journal::open(&first_session, Some(&archive_path)).unwrap());
    vfs.attach_journal(Some(journal.clone()));

    // Find original.txt's inode and overwrite its body.
    let orig_ino = vfs
        .readdir(1)
        .expect("readdir root")
        .iter()
        .find(|(_, _, name)| name.as_slice() == b"original.txt")
        .map(|(ino, _, _)| *ino)
        .expect("original.txt missing from VFS");
    let new_body = b"AFTER CHECKPOINT: via periodic flush\n";
    vfs.write(orig_ino, 0, new_body).unwrap();
    vfs.truncate(orig_ino, new_body.len() as u64).unwrap();

    // Phase-3 checkpoint. Should flush to archive, clear dirty,
    // mark the FIRST session committed, and attach a fresh journal.
    let summary = vfs.checkpoint().expect("checkpoint should succeed");
    assert_eq!(summary.dirty, 1, "exactly one dirty entry should have flushed");

    // Drop our handle on the original Journal Arc; the VFS swapped it
    // out during checkpoint, so this is the last reference. Its Drop
    // sees the `.committed` sentinel and GCs the first session dir.
    drop(journal);
    assert!(
        !first_session.exists(),
        "first session dir should be GC'd after checkpoint-rotated journal drops: {:?}",
        first_session,
    );

    // Archive on disk reflects the checkpointed body.
    let body_now = cat_body(&archive_path, "original.txt");
    assert_eq!(&body_now, new_body, "archive should match post-checkpoint body");

    // A second edit should land in the NEW journal attached by
    // checkpoint. Easiest proof: do another checkpoint and confirm
    // the summary flushed exactly 1 more dirty entry.
    let second_body = b"SECOND CHECKPOINT\n";
    vfs.write(orig_ino, 0, second_body).unwrap();
    vfs.truncate(orig_ino, second_body.len() as u64).unwrap();
    let summary2 = vfs.checkpoint().expect("second checkpoint should succeed");
    assert_eq!(summary2.dirty, 1, "second checkpoint should flush one more entry");
    let body_now2 = cat_body(&archive_path, "original.txt");
    assert_eq!(&body_now2, second_body);

    // Phase-3.2: an idle checkpoint (no writes since the last one)
    // is a true no-op — dirty_since_last_commit is drained after each
    // successful checkpoint so build_dirty_specs filters out all
    // still-resident bodies. `summary.dirty == 0` and the archive
    // content unchanged.
    let summary3 = vfs.checkpoint().expect("idle checkpoint should be ok");
    assert_eq!(summary3.dirty, 0, "Phase-3.2: idle checkpoint should be a true no-op");
    assert_eq!(summary3.tombstoned, 0);
    let body_now3 = cat_body(&archive_path, "original.txt");
    assert_eq!(&body_now3, second_body, "idle checkpoint shouldn't change archive content");
}

#[test]
fn idle_checkpoint_is_a_true_noop_after_dirty_tracking() {
    // Phase-3.2 regression: without the `dirty_since_last_commit`
    // subset, this test would see summary.dirty == 1 on the idle
    // checkpoint because all dirty bodies stay in RAM after a
    // checkpoint. With the subset, writes insert into the tracking
    // set and each successful checkpoint drains it, so a checkpoint
    // without intervening writes is a hard no-op.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"body a\n").unwrap();
    fs::write(tmp.path().join("b.txt"), b"body b\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &[
            "create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q",
        ],
    );
    let archive_path = tmp.path().join("out.zip");
    let archive = open_archive(&archive_path);
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        true,
        archive_path.clone(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    let journal = Arc::new(
        Journal::open(tmp.path().join("sess"), Some(&archive_path)).unwrap(),
    );
    vfs.attach_journal(Some(journal.clone()));

    // Mutate both files, checkpoint once. This flushes two dirty
    // entries and drains the tracking set.
    let a_ino = vfs
        .readdir(1)
        .unwrap()
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"a.txt")
        .map(|(i, _, _)| *i)
        .unwrap();
    let b_ino = vfs
        .readdir(1)
        .unwrap()
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"b.txt")
        .map(|(i, _, _)| *i)
        .unwrap();
    vfs.write(a_ino, 0, b"edited a\n").unwrap();
    vfs.truncate(a_ino, 9).unwrap();
    vfs.write(b_ino, 0, b"edited b\n").unwrap();
    vfs.truncate(b_ino, 9).unwrap();
    let first = vfs.checkpoint().unwrap();
    assert_eq!(first.dirty, 2, "first checkpoint should flush both edits");

    // Three idle checkpoints in a row — each is a no-op despite
    // both bodies still being resident in `state.dirty`.
    for round in 1..=3 {
        let s = vfs.checkpoint().unwrap();
        assert_eq!(
            s.dirty, 0,
            "idle checkpoint round {} should be a no-op, got {} flushed",
            round, s.dirty
        );
        assert_eq!(s.tombstoned, 0);
    }

    // One more edit, one more checkpoint — one flush.
    vfs.write(a_ino, 0, b"re-edited a\n").unwrap();
    vfs.truncate(a_ino, 12).unwrap();
    let after = vfs.checkpoint().unwrap();
    assert_eq!(after.dirty, 1, "only the just-edited entry re-flushes");
    assert_eq!(cat_body(&archive_path, "a.txt"), b"re-edited a\n");
    assert_eq!(cat_body(&archive_path, "b.txt"), b"edited b\n");
}

#[test]
fn enable_persistence_attaches_disk_read_cache() {
    // Phase 3.3b: `enable_persistence` with a non-zero
    // `read_cache_budget_bytes` opens a disk-backed read cache
    // under the session dir. A read populates it; a write
    // invalidates it.
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("entry.txt"), b"body-contents-for-cache\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "entry.txt", "-m", "store", "-q"],
    );
    let archive_path = tmp.path().join("out.zip");
    let session_dir = tmp.path().join("sess");

    let archive = open_archive(&archive_path);
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        true,
        archive_path.clone(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    vfs.enable_persistence(&session_dir, &archive_path, 4096)
        .expect("enable_persistence with cache");

    // Find the entry's inode.
    let ino = vfs
        .readdir(1)
        .expect("readdir root")
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"entry.txt")
        .map(|(i, _, _)| *i)
        .expect("entry.txt missing");

    // Trigger a read — should populate the disk cache as a
    // side-effect of the RAM-LRU-miss path.
    let got = vfs.read(ino, 0, 128).unwrap();
    assert_eq!(&got, b"body-contents-for-cache\n");

    let cache_path = session_dir.join("readcache").join(format!("{}", ino));
    assert!(
        cache_path.is_file(),
        "read should have populated disk cache at {}",
        cache_path.display()
    );
    let cached_body = fs::read(&cache_path).unwrap();
    assert_eq!(&cached_body, b"body-contents-for-cache\n");

    // Overwrite the file via the VFS. The write path promotes the
    // entry to dirty and must invalidate the on-disk cached copy
    // so a post-crash reader doesn't serve the stale body.
    vfs.write(ino, 0, b"NEW ").unwrap();
    assert!(
        !cache_path.exists(),
        "write should have invalidated disk cache at {}",
        cache_path.display()
    );
}

#[test]
fn enable_persistence_with_zero_budget_skips_disk_cache() {
    // Budget = 0 keeps the legacy RAM-only behaviour. No readcache
    // subdirectory should exist after reads.
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("entry.txt"), b"body\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "entry.txt", "-m", "store", "-q"],
    );
    let archive_path = tmp.path().join("out.zip");
    let session_dir = tmp.path().join("sess2");

    let archive = open_archive(&archive_path);
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        true,
        archive_path.clone(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    vfs.enable_persistence(&session_dir, &archive_path, 0)
        .expect("enable_persistence with zero cache");

    let ino = vfs
        .readdir(1)
        .unwrap()
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"entry.txt")
        .map(|(i, _, _)| *i)
        .unwrap();
    let _ = vfs.read(ino, 0, 128).unwrap();

    assert!(
        !session_dir.join("readcache").exists(),
        "zero budget should skip disk cache dir creation"
    );
}

#[test]
fn vfs_overwrite_commit_with_read_cache_enabled() {
    // Repro the ubuntu-CI `mount_write_overwrites_existing_entry`
    // failure that forced #148 to default --read-cache-mb to 0.
    // Bypasses FUSE entirely — direct VirtualFs method calls so
    // we can iterate locally without a FUSE kernel module.
    //
    // Sequence mirrors `fs::write(path, data)` on an existing
    // archive-backed entry via FUSE:
    //   1. truncate(ino, 0)     — like kernel's setattr(size=0)
    //   2. write(ino, 0, data)  — like kernel's write syscall
    //   3. read(ino, 0, N)      — assert body is there
    //   4. commit()             — assert summary.dirty == 1
    //
    // With the disk-backed read cache attached (budget > 0),
    // the ubuntu CI run saw step 4's summary.dirty == 0.
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"hello a\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "a.txt", "-m", "store", "-q"],
    );
    let archive_path = tmp.path().join("out.zip");
    let session_dir = tmp.path().join("sess");

    let archive = open_archive(&archive_path);
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        true,
        archive_path.clone(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    // Read-cache armed with a non-zero budget — the config the
    // failure mode cares about.
    vfs.enable_persistence(&session_dir, &archive_path, 1024 * 1024)
        .expect("enable_persistence with cache");

    let ino = vfs
        .readdir(1)
        .expect("readdir root")
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"a.txt")
        .map(|(i, _, _)| *i)
        .expect("a.txt missing");

    let new_body: &[u8] = b"REPLACED CONTENT\n";
    vfs.truncate(ino, 0).unwrap();
    vfs.write(ino, 0, new_body).unwrap();
    vfs.truncate(ino, new_body.len() as u64).unwrap();

    // Sanity: the mount view shows the new body.
    let got = vfs.read(ino, 0, 128).unwrap();
    assert_eq!(&got, new_body, "post-write read must see the new body");

    let summary = vfs.commit().expect("commit");
    assert_eq!(
        summary.dirty, 1,
        "commit should flush the overwritten entry (read-cache enabled)"
    );
    assert_eq!(
        summary.tombstoned, 1,
        "commit should also tombstone the original archive entry"
    );

    // Byte-level: the archive now has the new body.
    let extracted = cat_body(&archive_path, "a.txt");
    assert_eq!(&extracted, new_body);
}

#[test]
fn failed_checkpoint_restores_dirty_tracking() {
    // Phase 3.4 contract: when `commit_internal` returns an error
    // (archive-side IO failure, pipeline bug, etc.), the drained
    // `dirty_since_last_commit` + `tombstones` must be re-inserted
    // so a subsequent checkpoint can retry the same work. Without
    // that restoration, Phase 3.4's snapshot-release design would
    // silently lose edits on commit failure.
    //
    // We force a failure by pointing the VFS at an archive path
    // whose PARENT directory doesn't exist — `tempfile::tempdir()`
    // in staging succeeds, but `pipeline::run`'s eventual atomic
    // rename over the archive path fails because the dest dir is
    // gone. That exercises the exact "commit returns Err" branch
    // Phase 3.4 cares about.
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("entry.txt"), b"before\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "entry.txt", "-m", "store", "-q"],
    );
    let archive_real = tmp.path().join("out.zip");
    // Point the VFS at a path whose parent WILL exist at open
    // time (so new_full succeeds) but we'll rip it out before
    // checkpoint fires.
    let archive_sabotage_parent = tmp.path().join("doomed_dir");
    fs::create_dir_all(&archive_sabotage_parent).unwrap();
    fs::copy(
        &archive_real,
        archive_sabotage_parent.join("out.zip"),
    )
    .unwrap();
    let archive_path = archive_sabotage_parent.join("out.zip");

    let archive = open_archive(&archive_path);
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        true,
        archive_path.clone(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    let session_dir = tmp.path().join("sess-failed");
    vfs.enable_persistence(&session_dir, &archive_path, 0)
        .expect("enable_persistence");

    let ino = vfs
        .readdir(1)
        .unwrap()
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"entry.txt")
        .map(|(i, _, _)| *i)
        .unwrap();
    vfs.write(ino, 0, b"CHANGED\n").unwrap();
    vfs.truncate(ino, 8).unwrap();

    // Sabotage: rip out the archive's parent so the atomic-
    // rename at the end of commit_internal fails.
    fs::remove_dir_all(&archive_sabotage_parent).unwrap();

    let err = vfs.checkpoint().expect_err("checkpoint must fail");
    let _ = err;

    // The drained state must have been restored, so a retry has
    // something to flush. Put the parent dir back, re-run
    // checkpoint, and assert it flushes the entry.
    fs::create_dir_all(&archive_sabotage_parent).unwrap();
    fs::copy(
        &archive_real,
        archive_sabotage_parent.join("out.zip"),
    )
    .unwrap();
    let retry = vfs.checkpoint().expect("retry should succeed");
    assert_eq!(
        retry.dirty, 1,
        "Phase-3.4 restore: retry must re-flush the entry that \
         was drained before the failed commit"
    );
    assert_eq!(retry.tombstoned, 1);
    assert_eq!(cat_body(&archive_path, "entry.txt"), b"CHANGED\n");
}
