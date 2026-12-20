//! Integration test for writable `tzip mount s3://...`.
//!
//! Exercises the full VFS write + commit cycle against the S3 mock
//! server, bypassing FUSE (which is Linux-only and can't be driven
//! from a unit test without a running kernel module). Proves that:
//!
//!   1. A writable `VirtualFs` can be opened over an `s3://` archive
//!      via the reader's scheme dispatcher.
//!   2. `vfs.write` lands in the dirty set.
//!   3. `vfs.commit()` routes to `update::run_update_s3` and the
//!      mock sees the archive-rewrite multipart upload.
//!   4. The post-commit archive is readable via the same reader and
//!      has the edited entry's new body.
//!
//! Lives alongside `writer_s3.rs` so it shares the same mock module.

#[path = "mock_s3.rs"]
mod mock;

use std::fs;

use mock::*;
use tzip::mount::vfs::VirtualFs;
use tzip::reader;

#[test]
fn s3_mount_write_commit_updates_object() {
    let tmp = tempfile::tempdir().unwrap();

    // Build an initial archive on-disk, upload its bytes to the mock
    // S3 server under s3://mybucket/out.zip.
    // Two entries: we'll edit `orig.txt` and leave `keeper.txt`
    // alone. A single-entry archive would trip the `run_update_s3`
    // "deleting every entry" safety check when the edit's tombstone
    // removes the only existing entry.
    fs::write(tmp.path().join("orig.txt"), b"before mount edit\n").unwrap();
    fs::write(tmp.path().join("keeper.txt"), b"untouched\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &[
            "create", "out.zip", "orig.txt", "keeper.txt", "-m", "store", "-q",
        ],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);

    // Point the SDK at the mock via env.
    for (k, v) in &env {
        std::env::set_var(k, v);
    }

    // Open s3://mybucket/out.zip via the reader's scheme dispatcher —
    // the same entry point mount uses.
    let archive_spec = "s3://mybucket/out.zip";
    let opened = reader::open_archive(archive_spec)
        .expect("open s3 archive via reader module");
    let archive = opened.into_archive();

    // Writable VFS with archive_path set to the s3:// URL so
    // commit_internal can route through run_update_s3.
    let mut vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        /* writable = */ true,
        archive_spec.into(),
        Vec::new(),
        Vec::new(),
    )
    .unwrap();

    // Mutate `orig.txt` through the VFS: truncate + write new body.
    let ino = vfs
        .readdir(1)
        .expect("readdir root")
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"orig.txt")
        .map(|(i, _, _)| *i)
        .expect("orig.txt missing");
    let new_body: &[u8] = b"AFTER MOUNT EDIT via commit path\n";
    vfs.truncate(ino, 0).unwrap();
    vfs.write(ino, 0, new_body).unwrap();
    vfs.truncate(ino, new_body.len() as u64).unwrap();

    // Commit: should route to run_update_s3 and the mock sees the
    // CreateMultipartUpload / UploadPartCopy / UploadPart /
    // CompleteMultipartUpload dance.
    let summary = vfs.commit().expect("commit via s3 writer");
    assert_eq!(summary.dirty, 1, "exactly one dirty entry should have flushed");
    assert_eq!(summary.tombstoned, 1, "original entry tombstone");

    // The mock's current body is now the newly-composed archive.
    // Re-opening a fresh reader must see the new entry body.
    let opened2 = reader::open_archive(archive_spec)
        .expect("re-open after commit");
    let mut arch2 = opened2.into_archive();
    let entries: Vec<(usize, String)> = arch2
        .iter_entries()
        .enumerate()
        .map(|(i, e)| (i, e.name.clone()))
        .collect();
    let (idx, _) = entries
        .iter()
        .find(|(_, n)| n == "orig.txt")
        .expect("orig.txt entry in post-commit archive");
    let mut buf = Vec::new();
    arch2.stream_entry_to(*idx, None, &mut buf).unwrap();
    assert_eq!(&buf, new_body, "post-commit archive must carry the new body");

    // Clean up env vars so other tests don't inherit them.
    for (k, _) in &env {
        std::env::remove_var(k);
    }
}
