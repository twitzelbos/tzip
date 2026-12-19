//! Integration coverage for `tzip x --identity` and `tzip grep
//! --identity` on PQC-recipient-encrypted archives (#234 phase 2
//! follow-up). The `tzip cat --identity` path is covered by
//! [`create_cat`]; this file exercises the two remaining reader
//! subcommands that gained `--identity` at the same time.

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
    (pub_p, priv_p)
}

/// Seeds `src/a.txt`, `src/b.log`, `src/nested/c.md` under `dir`.
/// Returned triple is `(a_bytes, b_bytes, c_bytes)`.
fn seed_multi(dir: &Path) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let src = dir.join("src");
    fs::create_dir_all(src.join("nested")).unwrap();
    let a = b"alpha alpha alpha\n".to_vec();
    let b = b"the quick brown fox\njumps over\nthe lazy dog\n".to_vec();
    let c = b"# heading\n\nbody body body\nneedle token here\n".to_vec();
    fs::write(src.join("a.txt"), &a).unwrap();
    fs::write(src.join("b.log"), &b).unwrap();
    fs::write(src.join("nested/c.md"), &c).unwrap();
    (a, b, c)
}

/// `tzip x --identity`: extract every entry from a multi-entry
/// recipient-encrypted archive. Every file on disk afterwards must
/// match the original plaintext bytes.
#[test]
fn extract_multi_entry_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (a, b, c) = seed_multi(dir);
    let (pub_p, priv_p) = keygen_recipient(dir, "alice");

    let arch = dir.join("multi.zip");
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
        "tzip create --recipient (multi-entry)",
    );

    let out_dir = dir.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    expect_success(
        dir,
        &[
            "x",
            arch.to_str().unwrap(),
            "--to",
            out_dir.to_str().unwrap(),
            "--identity",
            priv_p.to_str().unwrap(),
            "-q",
        ],
        "tzip x --identity",
    );

    assert_eq!(fs::read(out_dir.join("src/a.txt")).unwrap(), a);
    assert_eq!(fs::read(out_dir.join("src/b.log")).unwrap(), b);
    assert_eq!(fs::read(out_dir.join("src/nested/c.md")).unwrap(), c);
}

/// `tzip x` without `--identity` on the same archive must refuse,
/// not silently emit garbage.
#[test]
fn extract_without_identity_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    seed_multi(dir);
    let (pub_p, _priv_p) = keygen_recipient(dir, "alice");

    let arch = dir.join("needs_id.zip");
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

    let out_dir = dir.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let (_stdout, stderr) = expect_failure(
        dir,
        &[
            "x",
            arch.to_str().unwrap(),
            "--to",
            out_dir.to_str().unwrap(),
            "-q",
        ],
    );
    assert!(
        stderr.to_lowercase().contains("identity")
            || stderr.to_lowercase().contains("pqc"),
        "stderr should mention --identity requirement, got: {}",
        stderr
    );
}

/// `tzip grep --identity`: regex match across recipient-encrypted
/// bodies. Must find the needle inside the encrypted entry, which
/// means the decrypt-then-scan path has to run end-to-end.
#[test]
fn grep_finds_match_in_encrypted_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    seed_multi(dir);
    let (pub_p, priv_p) = keygen_recipient(dir, "alice");

    let arch = dir.join("grepped.zip");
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
        "tzip create --recipient (for grep)",
    );

    let stdout = expect_success(
        dir,
        &[
            "grep",
            "needle",
            arch.to_str().unwrap(),
            "--identity",
            priv_p.to_str().unwrap(),
            "-q",
        ],
        "tzip grep --identity",
    );
    assert!(
        stdout.contains("src/nested/c.md") && stdout.contains("needle"),
        "grep should emit a match for the encrypted entry, got: {}",
        stdout
    );
}

/// `tzip grep` without `--identity` on the same archive — individual
/// entry errors are per-entry and reported on stderr (grep does not
/// bail the whole run). The run still exits non-zero when nothing
/// could be scanned.
#[test]
fn grep_without_identity_surfaces_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    seed_multi(dir);
    let (pub_p, _priv_p) = keygen_recipient(dir, "alice");

    let arch = dir.join("needs_id_grep.zip");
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

    let (_ok, _stdout, stderr) = run(
        dir,
        &[
            "grep",
            "needle",
            arch.to_str().unwrap(),
            "-q",
        ],
    );
    assert!(
        stderr.to_lowercase().contains("identity")
            || stderr.to_lowercase().contains("pqc"),
        "grep without --identity should surface the PQC error on stderr, got: {}",
        stderr
    );
}
