//! #242 writable PQC mount preserves per-entry recipient set.
//!
//! Pre-#242 (= #240 replacement semantics): a writable mount's
//! commit path re-wrapped every dirty entry for the MOUNT-LEVEL
//! `--recipient` set, potentially narrowing (or in weird cases
//! widening) each entry's recipient list.
//!
//! #242 adds a fingerprint-per-recipient to the wrap extra (v2)
//! and a resolver that matches those fingerprints to supplied
//! pubkeys at mount open. On commit each dirty entry re-wraps for
//! the SAME recipient set its original carried, preserving per-
//! entry access control.
//!
//! This test exercises the happy path (case 1 from the issue's test
//! matrix): a three-recipient archive, mount with all three pubkeys
//! supplied via `--recipient` files, edit one entry, verify the
//! committed entry still carries all three fingerprints.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tzip::mount::vfs::VirtualFs;
use tzip::pqc::keys::{read_hybrid_priv_file, read_hybrid_pub_file};
use tzip::zipreader::Archive;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run_cmd(cwd: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn tzip");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn must_succeed(cwd: &Path, args: &[&str], ctx: &str) {
    let (ok, stdout, stderr) = run_cmd(cwd, args);
    assert!(
        ok,
        "{} failed\n  args: {:?}\n  stdout: {}\n  stderr: {}",
        ctx, args, stdout, stderr
    );
}

fn keygen_hybrid(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let pub_p = dir.join(format!("{}.pub", name));
    let priv_p = dir.join(format!("{}.key", name));
    must_succeed(
        dir,
        &[
            "keygen",
            "--pq-hybrid",
            "-q",
            pub_p.to_str().unwrap(),
            priv_p.to_str().unwrap(),
        ],
        "keygen --pq-hybrid",
    );
    (pub_p, priv_p)
}

fn method_and_fingerprints(
    archive_path: &Path,
    entry_name: &str,
) -> (u16, Vec<[u8; 16]>) {
    let arch = Archive::open(archive_path).expect("open for inspect");
    for entry in arch.iter_entries() {
        if entry.name == entry_name {
            let method = entry.method_on_wire;
            let fps = entry
                .pqc_recipient_fingerprints()
                .map(|r| r.expect("parse wrap fingerprints"))
                .unwrap_or_default();
            return (method, fps);
        }
    }
    panic!("entry {} missing from archive", entry_name);
}

#[test]
fn write_identity_with_full_keyring_preserves_three_recipient_wrap() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // Three recipients. Alice's identity is the mount's --identity.
    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let (bob_pub, _bob_priv) = keygen_hybrid(dir, "bob");
    let (carol_pub, _carol_priv) = keygen_hybrid(dir, "carol");

    // Two entries: one we'll edit, one we'll leave untouched.
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("edited.txt"), b"original body\n").unwrap();
    fs::write(src.join("carried.txt"), b"carry body\n").unwrap();

    let arch = dir.join("archive.zip");
    must_succeed(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            alice_pub.to_str().unwrap(),
            "--recipient",
            bob_pub.to_str().unwrap(),
            "--recipient",
            carol_pub.to_str().unwrap(),
            "-q",
        ],
        "create 3-recipient PQC archive",
    );

    // Snapshot the original recipient-fingerprint sets so we can
    // compare post-commit.
    let (pre_method_e, pre_fps_e) = method_and_fingerprints(&arch, "src/edited.txt");
    let (pre_method_c, pre_fps_c) = method_and_fingerprints(&arch, "src/carried.txt");
    assert_eq!(pre_method_e, tzip::zipformat::METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(pre_method_c, tzip::zipformat::METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(pre_fps_e.len(), 3);
    assert_eq!(pre_fps_c.len(), 3);
    let pre_set: HashSet<[u8; 16]> = pre_fps_e.iter().copied().collect();

    // Resolve the full keyring for the mount. In the FUSE adapter
    // this happens inside `pqc_keyring::resolve_recipients`; here we
    // drive it directly since we don't have a FUSE kernel in CI.
    let alice_pk = read_hybrid_pub_file(&alice_pub).unwrap();
    let bob_pk = read_hybrid_pub_file(&bob_pub).unwrap();
    let carol_pk = read_hybrid_pub_file(&carol_pub).unwrap();
    let mut resolved = std::collections::HashMap::new();
    resolved.insert(alice_pk.fingerprint(), alice_pk);
    resolved.insert(bob_pk.fingerprint(), bob_pk);
    resolved.insert(carol_pk.fingerprint(), carol_pk);

    // Open writable VFS with alice's identity and the full keyring
    // resolved. Mount-level `recipients` (alice.pub) is only a
    // fallback for NEW files — not used in this test's flow.
    let identities = vec![read_hybrid_priv_file(&alice_priv).unwrap()];
    let archive = Archive::open(&arch).unwrap();
    let vfs = VirtualFs::new_full_v2(
        archive,
        None,
        8,
        false,
        true, // writable
        arch.clone(),
        identities,
        vec![alice_pub.clone()],
        resolved,
    )
    .expect("writable VirtualFs with resolved keyring");

    // Edit src/edited.txt.
    let root_kids = vfs.readdir(1).expect("readdir root");
    let src_ino = root_kids
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"src")
        .map(|(i, _, _)| *i)
        .expect("src/ missing");
    let src_kids = vfs.readdir(src_ino).expect("readdir src/");
    let edited_ino = src_kids
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"edited.txt")
        .map(|(i, _, _)| *i)
        .expect("src/edited.txt missing");

    vfs.truncate(edited_ino, 0).unwrap();
    vfs.write(edited_ino, 0, b"REPLACED body with new bytes\n")
        .unwrap();
    let summary = vfs.commit().unwrap();
    assert_eq!(summary.dirty, 1);
    drop(vfs);

    // Load the committed archive. Per-entry preservation invariant:
    //   * edited.txt (dirty) → still wrapped for the ORIGINAL 3
    //     fingerprints, not narrowed to the mount-level alice-only.
    //   * carried.txt → bit-for-bit wrap preserved by the carry path.
    let (post_method_e, post_fps_e) = method_and_fingerprints(&arch, "src/edited.txt");
    let (post_method_c, post_fps_c) = method_and_fingerprints(&arch, "src/carried.txt");
    assert_eq!(
        post_method_e,
        tzip::zipformat::METHOD_TZIP_PQC_AES_GCM,
        "edited entry must stay PQC-wrapped"
    );
    assert_eq!(
        post_method_c,
        tzip::zipformat::METHOD_TZIP_PQC_AES_GCM,
        "carried entry must stay PQC-wrapped"
    );
    assert_eq!(
        post_fps_e.len(),
        3,
        "edited entry must re-wrap for all 3 original recipients (got {})",
        post_fps_e.len()
    );
    let post_set_e: HashSet<[u8; 16]> = post_fps_e.iter().copied().collect();
    assert_eq!(
        post_set_e, pre_set,
        "edited entry's recipient set must equal the original"
    );
    // Carried entry's fingerprint set is byte-for-byte unchanged (the
    // carry path doesn't touch the wrap extra at all).
    assert_eq!(post_fps_c, pre_fps_c);
}

// ── #244 matrix cases ─────────────────────────────────────────────────

/// Case 2 (narrowing opt-in behavior): a 3-recipient archive mounted
/// with only 2 of 3 pubkeys resolved. `build_pqc_overrides` detects the
/// incomplete resolution for the edited entry and omits the override,
/// so the commit falls back to the mount-level `--recipient` set (just
/// alice). The edited entry comes back narrowed to 1 fingerprint.
///
/// This exercises the same codepath `--allow-recipient-narrowing`
/// enables at the adapter level: the adapter would allow this partial
/// resolution through instead of bailing, and the commit reproduces it.
#[test]
fn write_identity_with_narrowed_keyring_rewraps_for_mount_level_set() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let (bob_pub, _bob_priv) = keygen_hybrid(dir, "bob");
    let (carol_pub, _carol_priv) = keygen_hybrid(dir, "carol");

    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("edited.txt"), b"original body\n").unwrap();
    fs::write(src.join("carried.txt"), b"carry body\n").unwrap();

    let arch = dir.join("archive.zip");
    must_succeed(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            alice_pub.to_str().unwrap(),
            "--recipient",
            bob_pub.to_str().unwrap(),
            "--recipient",
            carol_pub.to_str().unwrap(),
            "-q",
        ],
        "create 3-recipient PQC archive",
    );

    let (_, pre_fps_c) = method_and_fingerprints(&arch, "src/carried.txt");

    // Drive the narrowing path: resolve only alice + bob, leave carol
    // unresolved. The adapter with `--allow-recipient-narrowing` would
    // produce exactly this state.
    let alice_pk = read_hybrid_pub_file(&alice_pub).unwrap();
    let bob_pk = read_hybrid_pub_file(&bob_pub).unwrap();
    let mut resolved = std::collections::HashMap::new();
    resolved.insert(alice_pk.fingerprint(), alice_pk);
    resolved.insert(bob_pk.fingerprint(), bob_pk);

    let identities = vec![read_hybrid_priv_file(&alice_priv).unwrap()];
    let archive = Archive::open(&arch).unwrap();
    let vfs = VirtualFs::new_full_v2(
        archive,
        None,
        8,
        false,
        true,
        arch.clone(),
        identities,
        // Mount-level recipient = alice only. Narrowed entries land
        // here.
        vec![alice_pub.clone()],
        resolved,
    )
    .unwrap();

    let root_kids = vfs.readdir(1).unwrap();
    let src_ino = root_kids
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"src")
        .map(|(i, _, _)| *i)
        .unwrap();
    let src_kids = vfs.readdir(src_ino).unwrap();
    let edited_ino = src_kids
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"edited.txt")
        .map(|(i, _, _)| *i)
        .unwrap();

    vfs.truncate(edited_ino, 0).unwrap();
    vfs.write(edited_ino, 0, b"NARROWED body\n").unwrap();
    assert_eq!(vfs.commit().unwrap().dirty, 1);
    drop(vfs);

    let (post_method_e, post_fps_e) = method_and_fingerprints(&arch, "src/edited.txt");
    let (post_method_c, post_fps_c) = method_and_fingerprints(&arch, "src/carried.txt");
    assert_eq!(post_method_e, tzip::zipformat::METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(post_method_c, tzip::zipformat::METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(
        post_fps_e.len(),
        1,
        "narrowed entry should re-wrap for the mount-level recipient only (alice), got {}",
        post_fps_e.len()
    );
    // Narrowed wrap is alice's fingerprint.
    assert_eq!(
        post_fps_e[0],
        read_hybrid_pub_file(&alice_pub).unwrap().fingerprint(),
        "narrowed entry must carry alice's fingerprint"
    );
    // Carried entry is byte-for-byte unchanged.
    assert_eq!(post_fps_c, pre_fps_c, "carry path never narrows");
}

/// Case 4 (mixed commit): 1 edit + 1 new + 1 carried entry in a single
/// commit. Full keyring resolves all 3 original recipients; mount-level
/// `--recipient` adds a 4th (dave) for new files. Verify:
///   * edited entry re-wraps for the ORIGINAL 3 (per-entry preservation)
///   * new file wraps for the mount-level 4 (fallback to `recipients`)
///   * carried entry byte-for-byte untouched
#[test]
fn write_identity_mixed_commit_edit_new_and_carry() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let (bob_pub, _bob_priv) = keygen_hybrid(dir, "bob");
    let (carol_pub, _carol_priv) = keygen_hybrid(dir, "carol");
    let (dave_pub, _dave_priv) = keygen_hybrid(dir, "dave");

    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("edited.txt"), b"edit me\n").unwrap();
    fs::write(src.join("carried.txt"), b"keep me\n").unwrap();

    let arch = dir.join("archive.zip");
    must_succeed(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            alice_pub.to_str().unwrap(),
            "--recipient",
            bob_pub.to_str().unwrap(),
            "--recipient",
            carol_pub.to_str().unwrap(),
            "-q",
        ],
        "create 3-recipient PQC archive",
    );

    let (_, pre_fps_e) = method_and_fingerprints(&arch, "src/edited.txt");
    let (_, pre_fps_c) = method_and_fingerprints(&arch, "src/carried.txt");
    let pre_set_e: HashSet<[u8; 16]> = pre_fps_e.iter().copied().collect();

    // Full keyring = alice + bob + carol.
    let alice_pk = read_hybrid_pub_file(&alice_pub).unwrap();
    let bob_pk = read_hybrid_pub_file(&bob_pub).unwrap();
    let carol_pk = read_hybrid_pub_file(&carol_pub).unwrap();
    let mut resolved = std::collections::HashMap::new();
    resolved.insert(alice_pk.fingerprint(), alice_pk);
    resolved.insert(bob_pk.fingerprint(), bob_pk.clone());
    resolved.insert(carol_pk.fingerprint(), carol_pk.clone());

    // Mount-level: alice + dave. New files wrap for these 2; edited
    // entry still re-wraps for the ORIGINAL 3 because its override
    // resolves fully from the keyring.
    let mount_recipients = vec![alice_pub.clone(), dave_pub.clone()];

    let identities = vec![read_hybrid_priv_file(&alice_priv).unwrap()];
    let archive = Archive::open(&arch).unwrap();
    let vfs = VirtualFs::new_full_v2(
        archive,
        None,
        8,
        false,
        true,
        arch.clone(),
        identities,
        mount_recipients,
        resolved,
    )
    .unwrap();

    let root_kids = vfs.readdir(1).unwrap();
    let src_ino = root_kids
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"src")
        .map(|(i, _, _)| *i)
        .unwrap();
    let src_kids = vfs.readdir(src_ino).unwrap();
    let edited_ino = src_kids
        .iter()
        .find(|(_, _, n)| n.as_slice() == b"edited.txt")
        .map(|(i, _, _)| *i)
        .unwrap();

    // Edit existing entry.
    vfs.truncate(edited_ino, 0).unwrap();
    vfs.write(edited_ino, 0, b"edited body v2\n").unwrap();

    // Create brand-new file under src/. Writes 1 entry that has no
    // archive origin, so no `entry_fingerprints` entry and no override.
    let new_attr = vfs.create(src_ino, b"fresh.txt").unwrap();
    vfs.write(new_attr.ino, 0, b"fresh contents\n").unwrap();

    let summary = vfs.commit().unwrap();
    assert_eq!(summary.dirty, 2, "edited + new file flushed");
    drop(vfs);

    // ── Post-commit assertions ────────────────────────────────────
    let (post_method_e, post_fps_e) = method_and_fingerprints(&arch, "src/edited.txt");
    let (post_method_n, post_fps_n) = method_and_fingerprints(&arch, "src/fresh.txt");
    let (post_method_c, post_fps_c) = method_and_fingerprints(&arch, "src/carried.txt");

    assert_eq!(post_method_e, tzip::zipformat::METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(post_method_n, tzip::zipformat::METHOD_TZIP_PQC_AES_GCM);
    assert_eq!(post_method_c, tzip::zipformat::METHOD_TZIP_PQC_AES_GCM);

    // Edit: 3 fingerprints matching the original set.
    assert_eq!(
        post_fps_e.len(),
        3,
        "edited entry must preserve all 3 original recipients"
    );
    let post_set_e: HashSet<[u8; 16]> = post_fps_e.iter().copied().collect();
    assert_eq!(post_set_e, pre_set_e);

    // New file: 2 fingerprints matching the mount-level set (alice, dave).
    assert_eq!(
        post_fps_n.len(),
        2,
        "new file should wrap for mount-level recipients only (alice + dave)"
    );
    let post_set_n: HashSet<[u8; 16]> = post_fps_n.iter().copied().collect();
    let expected_new: HashSet<[u8; 16]> = [
        read_hybrid_pub_file(&alice_pub).unwrap().fingerprint(),
        read_hybrid_pub_file(&dave_pub).unwrap().fingerprint(),
    ]
    .into_iter()
    .collect();
    assert_eq!(post_set_n, expected_new);

    // Carried entry: byte-for-byte unchanged.
    assert_eq!(post_fps_c, pre_fps_c);
}

// ── CLI-driven mount-adapter bails (Linux only — `tzip mount` on macOS
// without the `fskit` feature bails with a "requires Linux or FSKit"
// message BEFORE reaching the recipient-resolution code, so these
// assertions would hit the wrong error path). ─────────────────────────

/// Case 1 (missing-fingerprint bail): mount a 3-recipient archive with
/// only 2 of 3 pubkeys supplied via `--recipient`, no
/// `--allow-recipient-narrowing`. The adapter must bail at mount open
/// naming an unresolved fingerprint prefix, BEFORE `fuser::Session::new`.
#[cfg(target_os = "linux")]
#[test]
fn write_identity_without_full_keyring_bails_with_fingerprint_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let (bob_pub, _bob_priv) = keygen_hybrid(dir, "bob");
    let (carol_pub, _carol_priv) = keygen_hybrid(dir, "carol");

    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("edited.txt"), b"body\n").unwrap();
    fs::write(src.join("carried.txt"), b"body\n").unwrap();

    let arch = dir.join("archive.zip");
    must_succeed(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            alice_pub.to_str().unwrap(),
            "--recipient",
            bob_pub.to_str().unwrap(),
            "--recipient",
            carol_pub.to_str().unwrap(),
            "-q",
        ],
        "create 3-recipient PQC archive",
    );

    // Mount writable + alice identity + only 2 of 3 --recipient keys.
    // No --allow-recipient-narrowing → adapter bails at resolve time.
    let mount_dir = dir.join("mnt");
    fs::create_dir_all(&mount_dir).unwrap();
    let (ok, _stdout, stderr) = run_cmd(
        dir,
        &[
            "mount",
            "--write",
            "--identity",
            alice_priv.to_str().unwrap(),
            "--recipient",
            alice_pub.to_str().unwrap(),
            "--recipient",
            bob_pub.to_str().unwrap(),
            arch.to_str().unwrap(),
            mount_dir.to_str().unwrap(),
        ],
    );
    assert!(!ok, "expected mount bail, stderr was: {}", stderr);
    assert!(
        stderr.contains("could not be resolved"),
        "stderr should name the resolution failure:\n{}",
        stderr
    );
    assert!(
        stderr.contains("--allow-recipient-narrowing"),
        "stderr should mention the narrowing escape hatch:\n{}",
        stderr
    );
}

/// Case 3 (new file without recipient): mount writable + identity but
/// supply no `--recipient` keys at all. The adapter's #238 guard bails
/// before VFS construction, preventing any silent downgrade on a new
/// file created through the mount.
#[cfg(target_os = "linux")]
#[test]
fn write_identity_without_any_recipient_bails_before_vfs_opens() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");

    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("one.txt"), b"body\n").unwrap();

    let arch = dir.join("archive.zip");
    must_succeed(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            alice_pub.to_str().unwrap(),
            "-q",
        ],
        "create 1-recipient PQC archive",
    );

    let mount_dir = dir.join("mnt");
    fs::create_dir_all(&mount_dir).unwrap();
    let (ok, _stdout, stderr) = run_cmd(
        dir,
        &[
            "mount",
            "--write",
            "--identity",
            alice_priv.to_str().unwrap(),
            arch.to_str().unwrap(),
            mount_dir.to_str().unwrap(),
        ],
    );
    assert!(!ok, "expected mount bail, stderr was: {}", stderr);
    // The #238 guard's message mentions both the requirement and the
    // issue tracker; accept either as evidence we hit the right bail.
    assert!(
        stderr.contains("requires at least one")
            && stderr.contains("--recipient"),
        "stderr should name the #238 guard message:\n{}",
        stderr
    );
}
