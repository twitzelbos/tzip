//! Integration test for writable `tzip mount s3://...` on a PQC-
//! encrypted archive (#238 follow-up, task #18).
//!
//! Proves end-to-end that the S3 writable-mount commit path preserves
//! PQC wrapping across both modified and carried-through entries:
//!
//!   1. A hybrid-PQC archive (method 65532 on every body) is served
//!      by the S3 mock.
//!   2. A writable `VirtualFs` is opened with `identities` (decrypt)
//!      and `recipients` (re-wrap on commit) populated.
//!   3. One entry is mutated through the VFS; commit routes through
//!      `update::run_update_s3` → `encode_delete_tail` →
//!      `encode_items_into_writer`, which reads `opts.recipients`
//!      and re-wraps the touched entry.
//!   4. The post-commit archive carries BOTH entries as method 65532
//!      and the edited entry decodes to the new body via the hybrid
//!      identity. (No LFH-offset check: the S3 delete-tail path
//!      compacts kept entries to shifted offsets, unlike the local
//!      truncate-append path.)
//!
//! Lives alongside `mount_s3_rw.rs` and reuses the same mock.

#[path = "mock_s3.rs"]
mod mock;

use std::fs;

use mock::*;
use tzip::mount::vfs::VirtualFs;
use tzip::pqc::kem::{generate_hybrid_keypair, HybridIdentity};
use tzip::pqc::keys::encode_hybrid_pub;
use tzip::reader;
use tzip::zipformat::METHOD_TZIP_PQC_AES_GCM;

#[test]
fn s3_mount_write_pqc_commit_preserves_wrap() {
    let tmp = tempfile::tempdir().unwrap();

    // Fresh hybrid keypair. The public half is written as a PEM file
    // the CLI can accept via `--recipient`; the private half stays in
    // memory and we hand it directly to `VirtualFs::new_full` since
    // the VFS takes `HybridIdentity` values, not paths.
    let (identity, recipient_pk) = generate_hybrid_keypair();
    let recipient_pem_path = tmp.path().join("recipient.pub");
    fs::write(&recipient_pem_path, encode_hybrid_pub(&recipient_pk)).unwrap();

    // Two entries: `orig.txt` is the one we'll edit; `keeper.txt`
    // stays untouched so `run_update_s3` has at least one kept entry
    // (single-entry archives trip the "delete-every-entry" safety
    // check once the dirty tombstone fires).
    fs::write(tmp.path().join("orig.txt"), b"before mount edit\n").unwrap();
    fs::write(tmp.path().join("keeper.txt"), b"untouched\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "orig.txt",
            "keeper.txt",
            "-m",
            "store",
            "-q",
            "--recipient",
            recipient_pem_path.to_str().unwrap(),
        ],
    );

    // Sanity-check the fixture: both entries must be PQC-wrapped
    // before we even start, otherwise the post-commit assertion is
    // meaningless.
    let initial_body = {
        let bytes = fs::read(tmp.path().join("out.zip")).unwrap();
        let opened = reader::open_archive(tmp.path().join("out.zip").to_str().unwrap())
            .expect("open fixture archive");
        let arch = opened.into_archive();
        let entries: Vec<_> = arch.iter_entries().cloned().collect();
        let orig = entries.iter().find(|e| e.name == "orig.txt").expect("orig.txt");
        let keeper = entries
            .iter()
            .find(|e| e.name == "keeper.txt")
            .expect("keeper.txt");
        assert_eq!(
            orig.method_on_wire, METHOD_TZIP_PQC_AES_GCM,
            "fixture orig.txt should be PQC-wrapped (method 65532)",
        );
        assert_eq!(
            keeper.method_on_wire, METHOD_TZIP_PQC_AES_GCM,
            "fixture keeper.txt should be PQC-wrapped (method 65532)",
        );
        bytes
    };

    // Stand up the mock + point the SDK at it.
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    for (k, v) in &env {
        std::env::set_var(k, v);
    }

    // Writable VFS over s3://mybucket/out.zip with the identity (so
    // the pre-write CoW can decrypt orig.txt) and the recipient path
    // (so the post-write commit re-wraps for the same recipient).
    let archive_spec = "s3://mybucket/out.zip";
    let opened = reader::open_archive(archive_spec)
        .expect("open s3 archive via reader module");
    let archive = opened.into_archive();

    let identities: Vec<HybridIdentity> = vec![identity.clone()];
    let recipients = vec![recipient_pem_path.clone()];

    let vfs = VirtualFs::new_full(
        archive,
        None,
        8,
        false,
        /* writable = */ true,
        archive_spec.into(),
        identities,
        recipients,
    )
    .unwrap();

    // Mutate orig.txt via the VFS write path. The VFS has to decrypt
    // the original body during cow_to_dirty — if the identity wiring
    // is broken that call fails and the test catches it here.
    let ino = vfs
        .readdir(1)
        .expect("readdir root")
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"orig.txt")
        .map(|(i, _, _)| *i)
        .expect("orig.txt missing");
    let new_body: &[u8] = b"AFTER MOUNT EDIT via s3 commit\n";
    vfs.truncate(ino, 0).unwrap();
    vfs.write(ino, 0, new_body).unwrap();
    vfs.truncate(ino, new_body.len() as u64).unwrap();

    let summary = vfs.commit().expect("commit via s3 writer");
    assert_eq!(summary.dirty, 1, "one dirty entry flushed");
    assert_eq!(summary.tombstoned, 1, "original orig.txt tombstoned");

    // Re-read the post-commit archive from the mock. Core assertions:
    //   * both entries still method 65532 — no silent downgrade
    //   * orig.txt's plaintext body round-trips with the identity
    //
    // We deliberately do NOT assert that `keeper.txt` kept its original
    // LFH offset. The S3 commit path for a tombstone+new edit runs
    // through `update::run_update_s3_delete → encode_delete_tail`,
    // which repacks every kept entry at a SHIFTED `new_lfh_offset`
    // (compacting away the deleted entry's bytes). That's the opposite
    // of the LOCAL writable-mount path (`run_update_append` truncate +
    // rewrite-CDR), which does preserve original offsets. Asserting
    // offset-stability here would reject correct S3 behaviour — see
    // `src/update/s3.rs::encode_delete_tail`.
    let opened2 = reader::open_archive(archive_spec)
        .expect("re-open after commit");
    let mut arch2 = opened2.into_archive();
    let entries: Vec<_> = arch2.iter_entries().cloned().collect();

    let post_orig = entries
        .iter()
        .find(|e| e.name == "orig.txt")
        .expect("orig.txt in post-commit archive");
    let post_keeper = entries
        .iter()
        .find(|e| e.name == "keeper.txt")
        .expect("keeper.txt in post-commit archive");

    assert_eq!(
        post_orig.method_on_wire, METHOD_TZIP_PQC_AES_GCM,
        "edited orig.txt must stay PQC-wrapped — if this drops to 8 \
         (deflate) or 0 (store), the commit path silently downgraded \
         (issue #238 regression).",
    );
    assert_eq!(
        post_keeper.method_on_wire, METHOD_TZIP_PQC_AES_GCM,
        "carried keeper.txt must stay PQC-wrapped",
    );

    let orig_idx = entries
        .iter()
        .position(|e| e.name == "orig.txt")
        .unwrap();
    let mut buf = Vec::new();
    arch2
        .stream_entry_to_with_identities(
            orig_idx,
            None,
            Some(std::slice::from_ref(&identity)),
            &mut buf,
        )
        .expect("decrypt + decode orig.txt with identity");
    assert_eq!(
        &buf, new_body,
        "post-commit orig.txt plaintext should match the mount-time edit",
    );

    for (k, _) in &env {
        std::env::remove_var(k);
    }
}
