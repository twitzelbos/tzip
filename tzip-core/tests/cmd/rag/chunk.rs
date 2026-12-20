//! `tzip chunk` end-to-end:
//!   * basic text chunking → JSONL on stdout
//!   * `--with-manifest` round-trips a `.tzip/chunks.v1.jsonl` into
//!     the archive and leaves it readable via `tzip cat`
//!   * two back-to-back runs produce byte-identical chunk records
//!     (determinism) — only the header's `produced_at` differs

#![cfg(feature = "rag")]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run(cwd: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn parse_jsonl(s: &str) -> Vec<Value> {
    s.lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSONL line"))
        .collect()
}

/// Build a tiny archive with a single text entry and chunk it.
#[test]
fn chunk_basic_emits_jsonl_with_bytes_and_line_ranges() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(
        cwd.join("doc.txt"),
        b"line one\nline two\nline three\nline four\n",
    )
    .unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt"]);
    assert!(ok, "tzip create failed: {err}");

    let (ok, stdout, err) = run(cwd, &["chunk", "arch.zip", "--chunk-size", "20", "--chunk-overlap", "4"]);
    assert!(ok, "tzip chunk failed: {err}");

    let lines = parse_jsonl(&stdout);
    assert!(lines.len() >= 2, "expected header + >=1 chunk, got {}", lines.len());

    // Header has the ca: ref and args block.
    let header = &lines[0];
    assert_eq!(header["schema"], "tzip-chunks");
    assert_eq!(header["version"], "v1");
    assert!(header["archive_ref"].as_str().unwrap().starts_with("ca:"));

    // At least one chunk has a bytes range + line range.
    let chunk = &lines[1];
    assert_eq!(chunk["entry"], "doc.txt");
    assert!(chunk["source"].as_str().unwrap().starts_with("tzip://ca:"));
    assert!(chunk["bytes"].is_array());
    assert!(chunk["line"].is_array());
    let text = chunk["text"].as_str().unwrap();
    assert!(text.starts_with("line one"), "unexpected chunk text {text:?}");
}

/// `--with-manifest` must inject `.tzip/chunks.v1.jsonl` at the
/// archive root (not under a staging tempdir basename).
#[test]
fn chunk_with_manifest_injects_sidecar_at_archive_root() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), b"content for a").unwrap();
    fs::write(cwd.join("b.txt"), b"content for b").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "a.txt", "b.txt"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "chunk --with-manifest: {err}");

    // Archive now carries .tzip/chunks.v1.jsonl at the ROOT.
    let (ok, ls_out, err) = run(cwd, &["ls", "arch.zip"]);
    assert!(ok, "ls: {err}");
    assert!(
        ls_out.lines().any(|l| l.contains(".tzip/chunks.v1.jsonl")),
        "sidecar not at root: {ls_out}"
    );
    // And NOT nested under a tmp-prefix.
    assert!(
        !ls_out.lines().any(|l| l.contains(".tmp") && l.contains("chunks.v1.jsonl")),
        "sidecar landed under tmp-prefix: {ls_out}"
    );

    // Cat it back and verify it's valid JSONL with a header + chunks.
    let (ok, cat_out, err) = run(cwd, &["cat", "arch.zip", ".tzip/chunks.v1.jsonl"]);
    assert!(ok, "cat sidecar: {err}");
    let lines = parse_jsonl(&cat_out);
    assert!(lines.len() >= 3, "expected header + >=2 chunks (one per entry)");
    assert_eq!(lines[0]["schema"], "tzip-chunks");
}

/// Two back-to-back `tzip chunk` runs on an unchanged archive must
/// produce byte-identical chunk lines — only the header's
/// produced_at timestamp differs.
#[test]
fn chunk_is_deterministic_across_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), b"deterministic content block\n".repeat(20)).unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt"]);
    assert!(ok, "create: {err}");

    let (ok, out_a, err_a) =
        run(cwd, &["chunk", "arch.zip", "--chunk-size", "64", "--chunk-overlap", "8"]);
    assert!(ok, "chunk A: {err_a}");
    let (ok, out_b, err_b) =
        run(cwd, &["chunk", "arch.zip", "--chunk-size", "64", "--chunk-overlap", "8"]);
    assert!(ok, "chunk B: {err_b}");

    let lines_a = parse_jsonl(&out_a);
    let lines_b = parse_jsonl(&out_b);
    assert_eq!(lines_a.len(), lines_b.len());

    // All chunk lines (index 1..) must be byte-identical.
    for (i, (a, b)) in lines_a.iter().zip(lines_b.iter()).enumerate().skip(1) {
        assert_eq!(
            a, b,
            "chunk line {i} differs between runs:\n  run A: {a}\n  run B: {b}"
        );
    }

    // The header's produced_at MUST have moved forward (or stayed
    // equal — both are fine; the invariant is per-chunk determinism).
    assert_eq!(lines_a[0]["schema"], lines_b[0]["schema"]);
    assert_eq!(lines_a[0]["archive_ref"], lines_b[0]["archive_ref"]);
}
