//! End-to-end `tzip keygen --pq-hybrid` → `tzip create --recipient` →
//! `tzip cat --identity` round-trip for #234 phase 2 recipient
//! encryption. Exercises:
//!
//! - fresh single-recipient encrypt + decrypt
//! - multi-recipient (two recipients, either identity can decrypt)
//! - wrong-identity rejection (expected failure path)
//! - --recipient + --password are mutually exclusive on create
//!
//! These form the shippable baseline for the cat reader path;
//! `tzip x` / `tzip grep` / `tzip mount` support for identities is
//! deferred (see PR body).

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

fn keygen_recipient(dir: &Path, prefix: &str) -> (PathBuf, PathBuf) {
    let pub_p = dir.join(format!("{}.pub", prefix));
    let priv_p = dir.join(format!("{}.key", prefix));
    expect_success(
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
    assert!(pub_p.exists(), "recipient public key not written");
    assert!(priv_p.exists(), "recipient private key not written");
    (pub_p, priv_p)
}

/// Seeds `src/{a.txt,b.log}` under `dir`. Returns the plaintext
/// bodies; the caller passes `"src"` as a RELATIVE path to tzip
/// so entries land as `src/a.txt` / `src/b.log` — absolute paths
/// would be stripped of their leading `/` and gain the full host
/// prefix, which varies per CI runner.
fn seed_src(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    let a = b"alpha contents\n".to_vec();
    let b = b"beta\nlog\nlines\n".to_vec();
    fs::write(src.join("a.txt"), &a).unwrap();
    fs::write(src.join("b.log"), &b).unwrap();
    (a, b)
}

#[test]
fn single_recipient_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (a_bytes, _b_bytes) = seed_src(dir);
    let (pub_p, priv_p) = keygen_recipient(dir, "alice");

    let arch = dir.join("out.zip");
    expect_success(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            pub_p.to_str().unwrap(),
            "-q",
        ],
        "tzip create --recipient",
    );

    let out = expect_success(
        dir,
        &[
            "cat",
            arch.to_str().unwrap(),
            "src/a.txt",
            "--identity",
            priv_p.to_str().unwrap(),
        ],
        "tzip cat --identity",
    );
    assert_eq!(out.as_bytes(), a_bytes.as_slice(), "decrypted body mismatch");
}

#[test]
fn multi_recipient_either_decrypts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (a_bytes, _) = seed_src(dir);
    let (pub_a, priv_a) = keygen_recipient(dir, "alice");
    let (pub_b, priv_b) = keygen_recipient(dir, "bob");

    let arch = dir.join("multi.zip");
    expect_success(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            pub_a.to_str().unwrap(),
            "--recipient",
            pub_b.to_str().unwrap(),
            "-q",
        ],
        "tzip create --recipient × 2",
    );

    for (who, key) in [("alice", &priv_a), ("bob", &priv_b)] {
        let out = expect_success(
            dir,
            &[
                "cat",
                arch.to_str().unwrap(),
                "src/a.txt",
                "--identity",
                key.to_str().unwrap(),
            ],
            &format!("tzip cat --identity ({})", who),
        );
        assert_eq!(
            out.as_bytes(),
            a_bytes.as_slice(),
            "decrypted body mismatch for {}",
            who
        );
    }
}

#[test]
fn wrong_identity_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (_a, _b) = seed_src(dir);
    let (pub_a, _priv_a) = keygen_recipient(dir, "alice");
    let (_pub_b, priv_b) = keygen_recipient(dir, "bob");

    let arch = dir.join("alice_only.zip");
    expect_success(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            pub_a.to_str().unwrap(),
            "-q",
        ],
        "tzip create --recipient alice",
    );

    let (_stdout, stderr) = expect_failure(
        dir,
        &[
            "cat",
            arch.to_str().unwrap(),
            "src/a.txt",
            "--identity",
            priv_b.to_str().unwrap(),
        ],
    );
    assert!(
        stderr.to_lowercase().contains("unwrap") || stderr.to_lowercase().contains("pqc")
            || stderr.to_lowercase().contains("identity"),
        "stderr should mention the PQC decrypt failure, got: {}",
        stderr
    );
}

#[test]
fn recipient_and_password_mutually_exclusive() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (_a, _b) = seed_src(dir);
    let (pub_a, _priv_a) = keygen_recipient(dir, "alice");

    let arch = dir.join("conflict.zip");
    let (_stdout, stderr) = expect_failure(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            pub_a.to_str().unwrap(),
            "--password",
            "hunter2",
        ],
    );
    assert!(
        stderr.to_lowercase().contains("cannot be used with")
            || stderr.to_lowercase().contains("conflict"),
        "stderr should reject --recipient + --password, got: {}",
        stderr
    );
}

#[test]
fn missing_identity_fails_with_clear_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (_a, _b) = seed_src(dir);
    let (pub_a, _priv_a) = keygen_recipient(dir, "alice");

    let arch = dir.join("needs_id.zip");
    expect_success(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "src",
            "--recipient",
            pub_a.to_str().unwrap(),
            "-q",
        ],
        "tzip create --recipient",
    );

    // `tzip cat` with no --identity: clear "need --identity" error.
    let (_stdout, stderr) = expect_failure(
        dir,
        &["cat", arch.to_str().unwrap(), "src/a.txt"],
    );
    assert!(
        stderr.to_lowercase().contains("identity")
            || stderr.to_lowercase().contains("pqc-encrypted"),
        "stderr should say to pass --identity, got: {}",
        stderr
    );
}
