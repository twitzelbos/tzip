//! #244 case 6: S3 round-trip variant of the per-entry PQC recipient
//! preservation path (#242) proven end-to-end against the S3 mock.
//!
//! The sibling test `mount_s3_rw_pqc.rs` proved the #240 replacement
//! semantics work over S3 (`VirtualFs::new_full`). This file proves the
//! #242 per-entry preservation path works over S3 too
//! (`VirtualFs::new_full_v2` with a populated `resolved_recipients`):
//!
//!   1. A 3-recipient hybrid-PQC archive is served by the S3 mock.
//!   2. A writable VFS opens with alice's identity + all 3 pubkeys
//!      resolved (full keyring) + mount-level `--recipient` set to
//!      alice.pub (replacement fallback for anything unresolved).
//!   3. One entry is mutated; commit routes through
//!      `update::run_update_s3_delete → encode_delete_tail →
//!      encode_items_into_writer`, which honours the per-item
//!      `pqc_recipient_override` the VFS attaches for entries whose
//!      fingerprint set resolves fully.
//!   4. The post-commit archive keeps BOTH entries at method 65532,
//!      the edited entry carries all three ORIGINAL fingerprints
//!      (no narrowing despite the 1-key mount-level fallback), and
//!      the edited body decodes via alice's identity.
//!
//! Scope note: this covers the happy-path S3 case. The adapter-level
//! bail paths (missing-fingerprint, no-recipient) live in `fuse3.rs`
//! and are identical for s3:// and local archives — covered by the
//! Linux-gated CLI tests in `tests/cmd/pqc/mount_preserve_recipients.rs`.

#[path = "mock_s3.rs"]
mod mock;

use std::collections::HashSet;
use std::fs;

use mock::*;
use tzip::mount::vfs::VirtualFs;
use tzip::pqc::kem::{generate_hybrid_keypair, HybridIdentity};
use tzip::pqc::keys::encode_hybrid_pub;
use tzip::reader;
use tzip::zipformat::METHOD_TZIP_PQC_AES_GCM;
use tzip::zipreader::Archive;

/// Pull (method_on_wire, fingerprint list) for the named entry from a
/// local archive. Mirrors the helper in the cross-platform
/// `mount_preserve_recipients` cases.
fn method_and_fps(archive_path: &std::path::Path, name: &str) -> (u16, Vec<[u8; 16]>) {
    let arch = Archive::open(archive_path).expect("open for inspect");
    for entry in arch.iter_entries() {
        if entry.name == name {
            let method = entry.method_on_wire;
            let fps = entry
                .pqc_recipient_fingerprints()
                .map(|r| r.expect("parse wrap fingerprints"))
                .unwrap_or_default();
            return (method, fps);
        }
    }
    panic!("entry {} missing from archive", name);
}

#[test]
fn s3_mount_write_pqc_v2_commit_preserves_per_entry_recipients() {
    let tmp = tempfile::tempdir().unwrap();

    // Three hybrid keypairs. Alice's identity drives the mount; all
    // three pubkeys land in the resolved_recipients map so the edited
    // entry reproduces its original 3-recipient wrap verbatim.
    let (alice_id, alice_pk) = generate_hybrid_keypair();
    let (_bob_id, bob_pk) = generate_hybrid_keypair();
    let (_carol_id, carol_pk) = generate_hybrid_keypair();

    let alice_pub_path = tmp.path().join("alice.pub");
    let bob_pub_path = tmp.path().join("bob.pub");
    let carol_pub_path = tmp.path().join("carol.pub");
    fs::write(&alice_pub_path, encode_hybrid_pub(&alice_pk)).unwrap();
    fs::write(&bob_pub_path, encode_hybrid_pub(&bob_pk)).unwrap();
    fs::write(&carol_pub_path, encode_hybrid_pub(&carol_pk)).unwrap();

    // Two entries: edit `orig.txt`, carry `keeper.txt`. Single-entry
    // archives trip `run_update_s3`'s "deleting every entry" safety.
    fs::write(tmp.path().join("orig.txt"), b"before s3 edit\n").unwrap();
    fs::write(tmp.path().join("keeper.txt"), b"untouched s3\n").unwrap();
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
            alice_pub_path.to_str().unwrap(),
            "--recipient",
            bob_pub_path.to_str().unwrap(),
            "--recipient",
            carol_pub_path.to_str().unwrap(),
        ],
    );

    // Snapshot the original per-entry fingerprint sets so the
    // post-commit assertion can compare set-equality (not Vec order).
    let local_out = tmp.path().join("out.zip");
    let (pre_method_o, pre_fps_o) = method_and_fps(&local_out, "orig.txt");
    let (pre_method_k, pre_fps_k) = method_and_fps(&local_out, "keeper.txt");
    assert_eq!(pre_method_o, METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(pre_method_k, METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(pre_fps_o.len(), 3);
    let pre_set_o: HashSet<[u8; 16]> = pre_fps_o.iter().copied().collect();

    let initial_body = fs::read(&local_out).unwrap();

    // Stand up the mock + point the SDK at it.
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    for (k, v) in &env {
        std::env::set_var(k, v);
    }

    let archive_spec = "s3://mybucket/out.zip";
    let opened = reader::open_archive(archive_spec)
        .expect("open s3 archive via reader module");
    let archive = opened.into_archive();

    // Full keyring resolves all 3 original recipients. Mount-level
    // recipient is alice only (would narrow fallback if any entry's
    // fingerprint set weren't fully resolved — but the full keyring
    // means every PQC entry gets a per-entry override and NEVER hits
    // this fallback).
    let mut resolved = std::collections::HashMap::new();
    resolved.insert(alice_pk.fingerprint(), alice_pk.clone());
    resolved.insert(bob_pk.fingerprint(), bob_pk.clone());
    resolved.insert(carol_pk.fingerprint(), carol_pk.clone());

    let identities: Vec<HybridIdentity> = vec![alice_id.clone()];
    let recipients = vec![alice_pub_path.clone()];

    let vfs = VirtualFs::new_full_v2(
        archive,
        None,
        8,
        false,
        /* writable = */ true,
        archive_spec.into(),
        identities,
        recipients,
        resolved,
    )
    .expect("writable VirtualFs with resolved 3-recipient keyring");

    // Edit orig.txt via the VFS.
    let ino = vfs
        .readdir(1)
        .expect("readdir root")
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"orig.txt")
        .map(|(i, _, _)| *i)
        .expect("orig.txt missing");
    let new_body: &[u8] = b"AFTER mount edit over s3\n";
    vfs.truncate(ino, 0).unwrap();
    vfs.write(ino, 0, new_body).unwrap();
    vfs.truncate(ino, new_body.len() as u64).unwrap();

    let summary = vfs.commit().expect("commit via s3 writer");
    assert_eq!(summary.dirty, 1);
    assert_eq!(summary.tombstoned, 1, "orig.txt tombstoned by CoW");

    // ── Post-commit assertions ────────────────────────────────────
    // Re-read the committed archive from the mock.
    let opened2 = reader::open_archive(archive_spec)
        .expect("re-open after commit");
    let mut arch2 = opened2.into_archive();
    let entries: Vec<_> = arch2.iter_entries().cloned().collect();

    let post_orig = entries.iter().find(|e| e.name == "orig.txt").unwrap();
    let post_keeper = entries.iter().find(|e| e.name == "keeper.txt").unwrap();

    assert_eq!(
        post_orig.method_on_wire, METHOD_TZIP_PQC_AES_GCM,
        "edited entry must stay PQC-wrapped on s3"
    );
    assert_eq!(
        post_keeper.method_on_wire, METHOD_TZIP_PQC_AES_GCM,
        "carried entry must stay PQC-wrapped on s3"
    );

    // Edited entry preserves all 3 ORIGINAL recipient fingerprints —
    // NOT narrowed to the mount-level set (alice only). This is the
    // per-entry preservation invariant #243 shipped, now proven over
    // the S3 commit path.
    let post_fps_o: Vec<[u8; 16]> = post_orig
        .pqc_recipient_fingerprints()
        .expect("orig.txt must have a wrap extra")
        .expect("parse post-commit orig.txt wrap fingerprints");
    assert_eq!(
        post_fps_o.len(),
        3,
        "edited entry must re-wrap for all 3 original recipients (got {}); \
         narrowing to the 1-key mount-level set would mean per-entry \
         preservation isn't threaded through the S3 commit path",
        post_fps_o.len(),
    );
    let post_set_o: HashSet<[u8; 16]> = post_fps_o.iter().copied().collect();
    assert_eq!(post_set_o, pre_set_o);

    // Carried entry's fingerprint list is byte-for-byte unchanged (the
    // carry path never touches the wrap extra).
    let post_fps_k: Vec<[u8; 16]> = post_keeper
        .pqc_recipient_fingerprints()
        .expect("keeper.txt must have a wrap extra")
        .expect("parse post-commit keeper.txt wrap fingerprints");
    assert_eq!(post_fps_k, pre_fps_k);

    // Edited plaintext round-trips via alice's identity.
    let orig_idx = entries.iter().position(|e| e.name == "orig.txt").unwrap();
    let mut buf = Vec::new();
    arch2
        .stream_entry_to_with_identities(
            orig_idx,
            None,
            Some(std::slice::from_ref(&alice_id)),
            &mut buf,
        )
        .expect("decrypt + decode orig.txt with alice's identity");
    assert_eq!(&buf, new_body);

    for (k, _) in &env {
        std::env::remove_var(k);
    }
}
