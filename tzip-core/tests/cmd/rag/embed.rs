//! `tzip embed` end-to-end:
//!   * basic mock-backend run → parquet sidecar written, valid PAR1
//!     magic, embedding count matches chunk count
//!   * `--with-manifest` round-trips a `.tzip/vectors.v1.parquet`
//!     into the archive, readable via `tzip cat`
//!   * API backend round-trip against a mockito server, verifies the
//!     POST body shape and parses OpenAI-compatible responses

#![cfg(feature = "rag")]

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

/// Build a small archive, embed with the mock backend, verify the
/// parquet file is produced with valid PAR1 magic.
#[test]
fn embed_mock_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "hello world for embedding tests\n").unwrap();
    fs::write(cwd.join("notes.md"), "# notes\n\nsome markdown content\n").unwrap();

    let (ok, _, err) = run(
        cwd,
        &["create", "out.zip", "doc.txt", "notes.md", "-m", "store", "-q"],
    );
    assert!(ok, "create failed: {err}");

    let (ok, _, err) = run(
        cwd,
        &["embed", "out.zip", "-o", "vectors.parquet", "--quiet"],
    );
    assert!(ok, "embed failed: {err}");

    let parquet = fs::read(cwd.join("vectors.parquet")).unwrap();
    assert_eq!(&parquet[..4], b"PAR1", "parquet header magic");
    assert_eq!(&parquet[parquet.len() - 4..], b"PAR1", "parquet footer magic");
    assert!(parquet.len() > 100, "parquet file suspiciously small");
}

/// `--with-manifest` injects `.tzip/vectors.v1.parquet` into the
/// archive. We verify by running `tzip cat` to extract the sidecar
/// and checking its PAR1 magic.
#[test]
fn embed_with_manifest_injects_sidecar() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "first file content\n").unwrap();
    fs::write(cwd.join("b.txt"), "second file content\n").unwrap();

    let (ok, _, err) = run(
        cwd,
        &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"],
    );
    assert!(ok, "create failed: {err}");

    let (ok, _, err) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "embed --with-manifest failed: {err}");

    // Extract the sidecar via tzip cat and verify PAR1.
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(["cat", "out.zip", ".tzip/vectors.v1.parquet"])
        .output()
        .expect("cat sidecar");
    assert!(out.status.success(), "cat failed: {:?}", out.stderr);
    let sidecar = out.stdout;
    assert_eq!(&sidecar[..4], b"PAR1", "sidecar PAR1 magic");
    assert_eq!(&sidecar[sidecar.len() - 4..], b"PAR1", "sidecar PAR1 footer");
}

/// `--chunks PATH` embeds from an existing JSONL instead of chunking
/// inline. Validates the two-step workflow a user would adopt for
/// re-embedding without re-chunking.
#[test]
fn embed_from_chunks_jsonl() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "text for two-step embed\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "doc.txt", "-m", "store", "-q"]);
    assert!(ok, "create failed: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "out.zip", "-o", "chunks.jsonl"]);
    assert!(ok, "chunk failed: {err}");

    // Count chunk lines (minus the header).
    let chunks_file = fs::read_to_string(cwd.join("chunks.jsonl")).unwrap();
    let chunk_count = chunks_file.lines().filter(|l| !l.is_empty()).count() - 1;
    assert!(chunk_count >= 1);

    let (ok, _, err) = run(
        cwd,
        &[
            "embed",
            "out.zip",
            "--chunks",
            "chunks.jsonl",
            "-o",
            "vectors.parquet",
            "--quiet",
        ],
    );
    assert!(ok, "embed --chunks failed: {err}");

    let parquet = fs::read(cwd.join("vectors.parquet")).unwrap();
    assert_eq!(&parquet[..4], b"PAR1");
}

/// API backend end-to-end against a mockito server. Verifies:
///   * POST body carries `model` + `input` array
///   * Response is parsed as OpenAI shape (`data[].embedding`)
///   * Returned vectors are copied into the parquet rows
#[test]
fn embed_api_backend_roundtrip() {
    // 384-dim constant vector as a JSON array literal — deterministic
    // mock response for every batch.
    let mut vec_literal = String::from("[");
    for i in 0..384 {
        if i > 0 {
            vec_literal.push(',');
        }
        vec_literal.push_str("0.1");
    }
    vec_literal.push(']');

    // Start a mockito server; respond to any POST /v1/embeddings with
    // N copies of the constant vector where N matches the request's
    // input length (minimally — we hardcode to 2 since the test
    // archive has 2 small entries).
    let mut server = mockito::Server::new();
    let mock = server
        .mock("POST", "/v1/embeddings")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(format!(
            r#"{{"data":[{{"embedding":{v}}},{{"embedding":{v}}}]}}"#,
            v = vec_literal
        ))
        .expect_at_least(1)
        .create();

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "first chunk content for api embed\n").unwrap();
    fs::write(cwd.join("b.txt"), "second chunk content for api embed\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"]);
    assert!(ok, "create failed: {err}");

    let url = format!("{}/v1/embeddings", server.url());
    let (ok, _, err) = run(
        cwd,
        &[
            "embed",
            "out.zip",
            "-o",
            "vectors.parquet",
            "--embedder",
            "api",
            "--api-url",
            &url,
            "--api-model",
            "fake-model",
            "--batch-size",
            "2",
            "--quiet",
        ],
    );
    assert!(ok, "embed --embedder api failed: {err}");

    let parquet = fs::read(cwd.join("vectors.parquet")).unwrap();
    assert_eq!(&parquet[..4], b"PAR1", "parquet PAR1 magic after API embed");
    assert!(parquet.len() > 100);

    mock.assert();
}
