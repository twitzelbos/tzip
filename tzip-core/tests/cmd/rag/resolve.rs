//! `tzip resolve` end-to-end:
//!   * resolve_roundtrip: chunk → pick a URI → resolve returns the
//!     exact bytes the chunker recorded in that chunk's `text` field
//!   * resolve_signed: `tzip sign` an archive, then `tzip resolve`
//!     succeeds and `--signer` succeeds under the right pubkey
//!   * resolve rejects a wrong `ca:` SHA; `--no-verify` overrides
//!   * bare `ca:` URI with no `--archive` flag errors cleanly

#![cfg(feature = "rag")]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run(cwd: &Path, args: &[&str]) -> (bool, Vec<u8>, String) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip");
    (
        out.status.success(),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_ok_stdout_str(cwd: &Path, args: &[&str]) -> String {
    let (ok, stdout, err) = run(cwd, args);
    assert!(ok, "tzip {args:?} failed: {err}");
    String::from_utf8(stdout).expect("stdout utf8")
}

fn parse_jsonl(s: &str) -> Vec<Value> {
    s.lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSONL line"))
        .collect()
}

/// End-to-end roundtrip: a chunk record's `source` URI MUST resolve
/// back to the exact bytes stored in that chunk's `text` field.
#[test]
fn resolve_returns_exactly_what_the_chunker_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), b"alpha bravo\ncharlie delta\necho foxtrot\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt"]);
    assert!(ok, "create: {err}");

    let jsonl = run_ok_stdout_str(cwd, &["chunk", "arch.zip", "--chunk-size", "16", "--chunk-overlap", "0"]);
    let lines = parse_jsonl(&jsonl);
    assert!(lines.len() >= 2);

    // Walk every chunk record; each one's URI must resolve to exactly
    // its `text` field (which is the source-of-truth plaintext slice).
    for chunk in &lines[1..] {
        let uri = chunk["source"].as_str().expect("chunk source string");
        let want = chunk["text"].as_str().expect("chunk text string").as_bytes();
        let got = {
            let (ok, bytes, err) = run(cwd, &["resolve", uri, "--archive", "arch.zip", "--quiet"]);
            assert!(ok, "resolve {uri}: {err}");
            bytes
        };
        assert_eq!(
            got, want,
            "resolve({uri}) returned {:?}, chunker recorded {:?}",
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(want)
        );
    }
}

/// `tzip resolve` on a signed archive should succeed by default;
/// `--signer <pub.pem>` should also succeed under the right pubkey;
/// a WRONG `--signer` should fail cleanly.
#[test]
fn resolve_honours_sig_sentinel_and_signer_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("payload.txt"), b"signed payload body\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "payload.txt"]);
    assert!(ok, "create: {err}");

    // Generate an ML-DSA signing key. `tzip keygen` uses positional
    // <PUBLIC_KEY_PATH> <PRIVATE_KEY_PATH>, not --out flags.
    let (ok, _, err) = run(
        cwd,
        &["keygen", "--sign", "ml-dsa", "signer.pub.pem", "signer.priv.pem"],
    );
    assert!(ok, "keygen: {err}");

    let (ok, _, err) = run(cwd, &["sign", "arch.zip", "--identity", "signer.priv.pem"]);
    assert!(ok, "sign: {err}");

    // Grab a URI to resolve from a chunk record.
    let jsonl = run_ok_stdout_str(cwd, &["chunk", "arch.zip"]);
    let lines = parse_jsonl(&jsonl);
    let uri = lines
        .iter()
        .skip(1)
        .find(|c| c["entry"] == "payload.txt")
        .expect("payload chunk present")["source"]
        .as_str()
        .unwrap()
        .to_string();

    // Default: verifies root_hash integrity, succeeds.
    let (ok, _, err) = run(cwd, &["resolve", &uri, "--archive", "arch.zip", "--quiet"]);
    assert!(ok, "resolve default: {err}");

    // With correct --signer: still succeeds.
    let (ok, _, err) = run(
        cwd,
        &["resolve", &uri, "--archive", "arch.zip", "--signer", "signer.pub.pem", "--quiet"],
    );
    assert!(ok, "resolve --signer OK: {err}");

    // With a WRONG --signer: fails loudly.
    let (ok, _, err) = run(
        cwd,
        &["keygen", "--sign", "ml-dsa", "other.pub.pem", "other.priv.pem"],
    );
    assert!(ok, "second keygen: {err}");
    let (ok, _, err) = run(
        cwd,
        &["resolve", &uri, "--archive", "arch.zip", "--signer", "other.pub.pem", "--quiet"],
    );
    assert!(!ok, "resolve with wrong --signer must fail; stderr was: {err}");
    assert!(
        err.contains("none matched") || err.contains("no") || err.contains("sig"),
        "wrong --signer: unexpected error: {err}"
    );
}

/// `ca:<wrong-sha>` must fail by default and succeed under --no-verify.
#[test]
fn resolve_rejects_wrong_ca_sha_unless_no_verify() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("x.txt"), b"body\n").unwrap();
    let (ok, _, err) = run(cwd, &["create", "arch.zip", "x.txt"]);
    assert!(ok, "create: {err}");

    let zero_sha = "0".repeat(64);
    let bad_uri = format!("tzip://ca:{zero_sha}#entry=x.txt");

    let (ok, _, err) = run(cwd, &["resolve", &bad_uri, "--archive", "arch.zip", "--quiet"]);
    assert!(!ok, "wrong-SHA resolve must fail; stderr: {err}");
    assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");

    let (ok, stdout, err) = run(
        cwd,
        &["resolve", &bad_uri, "--archive", "arch.zip", "--no-verify", "--quiet"],
    );
    assert!(ok, "--no-verify should bypass SHA check: {err}");
    assert_eq!(stdout, b"body\n");
}

/// A bare `ca:` URI with no `--archive` flag MUST error cleanly (we
/// have no CAS lookup in increment 1).
#[test]
fn resolve_bare_ca_without_archive_flag_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = format!("tzip://ca:{}#entry=foo.txt", "a".repeat(64));
    let (ok, _, err) = run(tmp.path(), &["resolve", &uri]);
    assert!(!ok, "bare ca: without --archive must fail");
    assert!(
        err.contains("--archive") || err.contains("no on-disk anchor"),
        "unexpected error: {err}"
    );
}
