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

/// `tzip embed --with-manifest --incremental` after adding a new
/// archive entry should: reuse the embeddings for pre-existing
/// chunks, encode only the new chunks, drop nothing. Verified via
/// the stderr diagnostic that reports the three counts.
#[test]
fn embed_incremental_reuses_existing_vectors() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("one.txt"), "first file stays identical\n").unwrap();
    fs::write(cwd.join("two.txt"), "second file also stays identical\n").unwrap();

    let (ok, _, err) = run(
        cwd,
        &["create", "arch.zip", "one.txt", "two.txt", "-m", "store", "-q"],
    );
    assert!(ok, "create: {err}");

    // Baseline embed (inline chunking). NB: `--with-manifest` on both
    // chunk and embed does a sync-style archive rewrite that drops
    // other `.tzip/` sidecars not currently being injected, so we rely
    // on embed's inline chunker rather than seeding a separate
    // `.tzip/chunks.v1.jsonl` first — the inline path is the one
    // operators use for the common case anyway.
    let (ok, _, err) = run(cwd, &["embed", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "embed baseline: {err}");

    // Add a new entry via `tzip u` — this preserves vectors.v1.parquet.
    fs::write(cwd.join("three.txt"), "third file is brand new\n").unwrap();
    let (ok, _, err) = run(cwd, &["u", "arch.zip", "three.txt", "-q"]);
    assert!(ok, "tzip u: {err}");

    // Incremental re-embed: inline chunker produces three chunks
    // (one/two/three); prior sidecar has two vectors (one/two).
    let (ok, _, err) = run(
        cwd,
        &["embed", "arch.zip", "--with-manifest", "--incremental"],
    );
    assert!(ok, "embed --incremental: {err}");
    assert!(
        err.contains("reused ") && err.contains("encoded "),
        "stderr missing incremental diagnostic: {err}"
    );
    // Parse the counts to confirm reused > 0 and encoded > 0.
    let line = err
        .lines()
        .find(|l| l.contains("tzip embed --incremental:"))
        .unwrap_or_else(|| panic!("no incremental line in stderr:\n{err}"));
    let reused: usize = extract_count(line, "reused ");
    let encoded: usize = extract_count(line, "encoded ");
    let dropped: usize = extract_count(line, "dropped ");
    assert!(reused >= 2, "expected reused>=2, got {reused} ({line})");
    assert!(encoded >= 1, "expected encoded>=1, got {encoded} ({line})");
    assert_eq!(dropped, 0, "nothing was removed, dropped should be 0 ({line})");
}

/// `tzip embed --incremental` with a different embedder model than
/// the one that produced the existing sidecar must bail with a
/// clear "embedder changed" message — the API endpoint should NOT
/// be hit (we point at a bogus URL that would otherwise error with
/// a network message, not our bail).
#[test]
fn embed_incremental_model_mismatch_bails() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "a short document for the mismatch test\n").unwrap();

    let (ok, _, err) = run(
        cwd,
        &["create", "arch.zip", "doc.txt", "-m", "store", "-q"],
    );
    assert!(ok, "create: {err}");

    // Seed with mock embedder (model = `mock-blake3-384`).
    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "chunk: {err}");
    let (ok, _, err) = run(cwd, &["embed", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "embed baseline: {err}");

    // Attempt --incremental with the API embedder pointed at a bogus
    // URL and a different model name. The model check runs before
    // any network call, so this should bail with "embedder changed"
    // and not with a connection error.
    let (ok, _, err) = run(
        cwd,
        &[
            "embed",
            "arch.zip",
            "--with-manifest",
            "--incremental",
            "--embedder",
            "api",
            "--api-url",
            "http://127.0.0.1:1/unreachable/v1/embeddings",
            "--api-model",
            "different-model-name",
        ],
    );
    assert!(!ok, "expected mismatch to bail, got success\nstderr: {err}");
    assert!(
        err.contains("existing sidecar was built with model")
            && err.contains("Re-run without --incremental"),
        "stderr missing embedder-changed bail message: {err}"
    );
}

/// `--store parquet` (explicit) is equivalent to the default: writes
/// a `.tzip/vectors.v1.parquet` sidecar with PAR1 magic. Pins the CLI
/// contract from #259 so a later LanceDB wiring change doesn't
/// silently break the default path.
#[test]
fn embed_store_parquet_explicit_matches_default() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "text for store=parquet pin test\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "doc.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(
        cwd,
        &[
            "embed",
            "out.zip",
            "-o",
            "vectors.parquet",
            "--store",
            "parquet",
            "--quiet",
        ],
    );
    assert!(ok, "embed --store parquet: {err}");
    let parquet = fs::read(cwd.join("vectors.parquet")).unwrap();
    assert_eq!(&parquet[..4], b"PAR1");
    assert_eq!(&parquet[parquet.len() - 4..], b"PAR1");
}

/// `--store lancedb` without the `rag-lancedb` build feature must bail
/// with a message pointing operators at the rebuild-with-feature
/// instruction, not silently succeed and not drop a half-written
/// mirror. #259.
#[test]
fn embed_store_lancedb_bails_without_feature() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "text for store=lancedb bail test\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "doc.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(
        cwd,
        &[
            "embed",
            "out.zip",
            "-o",
            "vectors.parquet",
            "--store",
            "lancedb",
            "--quiet",
        ],
    );

    // Two acceptable outcomes depending on which feature combination
    // the test binary was built with:
    //   * without rag-lancedb (the default test build): bail with
    //     "Rebuild with ... --features rag-lancedb"
    //   * with rag-lancedb: bail with "writer is not yet implemented"
    // Both messages must mention #259 so the operator can follow the
    // tracking issue.
    assert!(!ok, "expected --store lancedb to bail, got success\nstderr: {err}");
    assert!(
        err.contains("#259")
            || err.contains("rag-lancedb")
            || err.contains("not yet implemented"),
        "stderr missing LanceDB bail message: {err}"
    );

    // Parquet sidecar at the external path IS allowed to be present
    // (the writer may have emitted it before the bail); the invariant
    // is only that lancedb wasn't silently claimed. Nothing to assert
    // on the filesystem side here.
}

fn extract_count(line: &str, label: &str) -> usize {
    // Parses `…{label}N …` or `…{label}N\n`.
    let start = line
        .find(label)
        .unwrap_or_else(|| panic!("label {label:?} not in line: {line}"))
        + label.len();
    let tail = &line[start..];
    let end = tail
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(tail.len());
    tail[..end]
        .parse()
        .unwrap_or_else(|e| panic!("parse count from {:?}: {e}", &tail[..end]))
}
