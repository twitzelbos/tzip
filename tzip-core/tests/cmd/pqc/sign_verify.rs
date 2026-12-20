//! End-to-end `tzip keygen` + `tzip sign` + `tzip verify --signer`
//! for #234 archive signing. Exercises:
//!
//! - fresh single-signer roundtrip,
//! - multi-signer (two identities, either signer's pubkey verifies),
//! - tampered-body detection (verify rejects after an entry is
//!   rewritten via `tzip u`),
//! - wrong-signer rejection,
//! - missing-sentinel rejection (`--signer` on an unsigned archive).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run(cwd: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run tzip");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn expect_success(cwd: &Path, args: &[&str], ctx: &str) -> String {
    let (ok, stdout, stderr) = run(cwd, args);
    assert!(
        ok,
        "{} failed\n  args: {:?}\n  stdout: {}\n  stderr: {}",
        ctx, args, stdout, stderr
    );
    stdout
}

fn expect_failure(cwd: &Path, args: &[&str]) -> (String, String) {
    let (ok, stdout, stderr) = run(cwd, args);
    assert!(
        !ok,
        "expected failure, got success\n  args: {:?}\n  stdout: {}\n  stderr: {}",
        args, stdout, stderr
    );
    (stdout, stderr)
}

fn seed_archive(dir: &Path, name: &str) -> PathBuf {
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"alpha contents\n").unwrap();
    fs::write(src.join("b.log"), b"beta\nlog\nlines\n").unwrap();
    let arch = dir.join(name);
    expect_success(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            src.to_str().unwrap(),
        ],
        "create seed archive",
    );
    arch
}

fn keygen_sign_pair(dir: &Path, prefix: &str) -> (PathBuf, PathBuf) {
    let pub_p = dir.join(format!("{}.pub", prefix));
    let priv_p = dir.join(format!("{}.key", prefix));
    expect_success(
        dir,
        &[
            "keygen",
            "--sign",
            "ml-dsa",
            "-q",
            pub_p.to_str().unwrap(),
            priv_p.to_str().unwrap(),
        ],
        "keygen --sign ml-dsa",
    );
    assert!(pub_p.exists(), "public key not written");
    assert!(priv_p.exists(), "private key not written");
    (pub_p, priv_p)
}

#[test]
fn single_signer_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let arch = seed_archive(dir, "out.zip");
    let (pub_p, priv_p) = keygen_sign_pair(dir, "alice");

    expect_success(
        dir,
        &[
            "sign",
            arch.to_str().unwrap(),
            "--identity",
            priv_p.to_str().unwrap(),
            "-q",
        ],
        "tzip sign",
    );

    // Verify with the correct signer: exit 0.
    let out = expect_success(
        dir,
        &[
            "verify",
            arch.to_str().unwrap(),
            "--signer",
            pub_p.to_str().unwrap(),
        ],
        "tzip verify --signer",
    );
    assert!(
        out.contains("signature OK"),
        "verify output should confirm signature: {}",
        out
    );
}

#[test]
fn multi_signer_either_pubkey_verifies() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let arch = seed_archive(dir, "out.zip");
    let (alice_pub, alice_priv) = keygen_sign_pair(dir, "alice");
    let (bob_pub, bob_priv) = keygen_sign_pair(dir, "bob");

    expect_success(
        dir,
        &[
            "sign",
            arch.to_str().unwrap(),
            "--identity",
            alice_priv.to_str().unwrap(),
            "--identity",
            bob_priv.to_str().unwrap(),
            "-q",
        ],
        "sign with two identities",
    );

    // Alice alone verifies.
    expect_success(
        dir,
        &[
            "verify",
            arch.to_str().unwrap(),
            "--signer",
            alice_pub.to_str().unwrap(),
        ],
        "verify under alice",
    );
    // Bob alone verifies.
    expect_success(
        dir,
        &[
            "verify",
            arch.to_str().unwrap(),
            "--signer",
            bob_pub.to_str().unwrap(),
        ],
        "verify under bob",
    );
}

#[test]
fn wrong_signer_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let arch = seed_archive(dir, "out.zip");
    let (_alice_pub, alice_priv) = keygen_sign_pair(dir, "alice");
    let (eve_pub, _eve_priv) = keygen_sign_pair(dir, "eve");

    expect_success(
        dir,
        &[
            "sign",
            arch.to_str().unwrap(),
            "--identity",
            alice_priv.to_str().unwrap(),
            "-q",
        ],
        "sign under alice",
    );

    let (_stdout, stderr) = expect_failure(
        dir,
        &[
            "verify",
            arch.to_str().unwrap(),
            "--signer",
            eve_pub.to_str().unwrap(),
        ],
    );
    assert!(
        stderr.contains("none matched"),
        "expected `none matched` in stderr, got: {}",
        stderr
    );
}

#[test]
fn missing_sentinel_fails_signer_check() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let arch = seed_archive(dir, "out.zip");
    let (alice_pub, _priv) = keygen_sign_pair(dir, "alice");

    // Did NOT sign. `tzip verify` without --signer should still
    // pass (nothing to check); with --signer it should fail loud.
    expect_success(
        dir,
        &["verify", arch.to_str().unwrap()],
        "verify without --signer passes on unsigned archive",
    );

    let (_stdout, stderr) = expect_failure(
        dir,
        &[
            "verify",
            arch.to_str().unwrap(),
            "--signer",
            alice_pub.to_str().unwrap(),
        ],
    );
    assert!(
        stderr.contains("carries no"),
        "expected `carries no` in stderr, got: {}",
        stderr
    );
}

#[test]
fn tampered_archive_fails_verify() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let arch = seed_archive(dir, "out.zip");
    let (alice_pub, alice_priv) = keygen_sign_pair(dir, "alice");

    expect_success(
        dir,
        &[
            "sign",
            arch.to_str().unwrap(),
            "--identity",
            alice_priv.to_str().unwrap(),
            "-q",
        ],
        "sign",
    );

    // Modify a file and re-add it via `tzip u` so the entry's
    // CRC / size change. The sentinel is either stripped (rebuild
    // mode, append-mode without `--delete`) or stale (root_hash
    // mismatch). Either way, `verify --signer` must fail.
    fs::write(dir.join("src").join("a.txt"), b"TAMPERED contents\n").unwrap();
    expect_success(
        dir,
        &[
            "u",
            arch.to_str().unwrap(),
            dir.join("src").join("a.txt").to_str().unwrap(),
        ],
        "tzip u tampered file",
    );

    let (stdout, stderr) = expect_failure(
        dir,
        &[
            "verify",
            arch.to_str().unwrap(),
            "--signer",
            alice_pub.to_str().unwrap(),
        ],
    );
    let joined = format!("{}\n{}", stdout, stderr);
    assert!(
        joined.contains("root_hash mismatch")
            || joined.contains("carries no .tzip/sig.v1")
            || joined.contains("none matched"),
        "expected a sig-rejection reason, got:\n{}",
        joined
    );
}
