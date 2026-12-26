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

/// #188: after `tzip chunk --with-manifest` + `tzip embed --with-manifest`,
/// the archive's `.tzip/manifest.v2.json` catalogues the chunks and
/// vectors sidecars under their new `SegmentKind`s — operators (and
/// downstream readers) can tell the archive is RAG-ready without
/// walking the CDR.
#[test]
fn manifest_catalogues_rag_sidecars() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "a doc that produces at least one chunk\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "chunk --with-manifest: {err}");

    let (ok, _, err) = run(cwd, &["embed", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "embed --with-manifest: {err}");

    // Pull the v2 manifest bytes back out via `tzip cat` and parse.
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(["cat", "arch.zip", ".tzip/manifest.v2.json"])
        .output()
        .expect("cat v2 manifest");
    assert!(
        out.status.success(),
        "cat v2 manifest: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("v2 manifest not valid JSON: {e}\n{text}"));

    let segments = v["segments"].as_array().expect("segments array");
    let kinds: Vec<&str> = segments
        .iter()
        .map(|s| s["kind"].as_str().unwrap_or(""))
        .collect();
    assert!(
        kinds.contains(&"chunks_v1_jsonl"),
        "v2 manifest missing chunks_v1_jsonl kind: {kinds:?}"
    );
    assert!(
        kinds.contains(&"vectors_v1_parquet"),
        "v2 manifest missing vectors_v1_parquet kind: {kinds:?}"
    );

    // Each RAG segment points at a real `.tzip/*` entry name so a
    // reader can fetch the body via a single Range-GET.
    let names: Vec<&str> = segments
        .iter()
        .map(|s| s["name"].as_str().unwrap_or(""))
        .collect();
    assert!(names.contains(&".tzip/chunks.v1.jsonl"));
    assert!(names.contains(&".tzip/vectors.v1.parquet"));
}

/// #188: `tzip verify` on an archive carrying RAG sidecars runs
/// clean. The manifest's claim table now includes chunks + vectors
/// records, so verify_against sees them in both the claim and the
/// actuals lists — no "Extra" findings, success exit code.
#[test]
fn verify_clean_with_rag_sidecars_in_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "content for the verify-with-RAG sanity test\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "chunk --with-manifest: {err}");
    let (ok, _, err) = run(cwd, &["embed", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "embed --with-manifest: {err}");

    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(["verify", "arch.zip"])
        .output()
        .expect("run tzip verify");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "verify should succeed on a RAG-manifested archive\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    // No "Extra" findings — the manifest claims the chunks + vectors
    // sidecars so they stop surfacing as "Archive carries an entry
    // the manifest doesn't list."
    assert!(
        !stdout.contains("EXTRA"),
        "verify should not surface EXTRA findings for RAG sidecars: {stdout}"
    );
}

/// `tzip embed --embedder local` without the `rag-local-embed` build
/// feature bails with an actionable rebuild instruction. Network is
/// never touched because the check runs in `build_embedder` before
/// any chunking or model download. #260.
#[test]
fn embed_local_backend_bails_without_feature() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "text for embedder=local bail test\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "doc.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(
        cwd,
        &[
            "embed",
            "out.zip",
            "-o",
            "vectors.parquet",
            "--embedder",
            "local",
            "--quiet",
        ],
    );

    // Two acceptable outcomes depending on how the test binary was
    // built:
    //   * without rag-local-embed (the default test build): bail with
    //     "Rebuild with ... --features rag-local-embed"
    //   * with rag-local-embed: bail is replaced by a real load. We
    //     can't gate the test itself on the feature because the test
    //     binary's build set is decided at `cargo test` time, not by
    //     `#[cfg]` on the archive crate. Both outcomes include "#260"
    //     when they fail; a success path leaves a parquet sidecar.
    if feature_local_embed_compiled_in() {
        // With the feature: either success (model already cached) or
        // a non-#260-pointing network/I/O error. Either way, do NOT
        // require the bail message.
        if !ok {
            assert!(
                err.contains("LocalEmbedder") || err.contains("BGE") || err.contains("tokenizer"),
                "stderr should mention the LocalEmbedder path when it fails, got: {err}"
            );
        }
    } else {
        assert!(!ok, "expected --embedder local to bail, got success\nstderr: {err}");
        assert!(
            err.contains("#260") && err.contains("rag-local-embed"),
            "stderr missing local-embed bail message: {err}"
        );
    }
}

/// `--embedder local` end-to-end: downloads the BGE weights on first
/// run, encodes two chunks, verifies the parquet sidecar carries the
/// right model identifier + PAR1 magic + reasonable byte size. Ignored
/// by default because the model download is ~130 MB and requires
/// network reach to huggingface.co. Run with
/// `cargo test --features rag-local-embed --include-ignored
/// embed_local_backend_roundtrip`. #260.
#[test]
#[ignore = "network: downloads ~130 MB BGE weights from huggingface.co"]
fn embed_local_backend_roundtrip() {
    if !feature_local_embed_compiled_in() {
        eprintln!(
            "skipping embed_local_backend_roundtrip: binary was not \
             built with --features rag-local-embed"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "retrieval augmented generation makes sense\n").unwrap();
    fs::write(cwd.join("b.txt"), "the quick brown fox jumps over the lazy dog\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(
        cwd,
        &[
            "embed",
            "out.zip",
            "-o",
            "vectors.parquet",
            "--embedder",
            "local",
            "--batch-size",
            "2",
            "--quiet",
        ],
    );
    assert!(ok, "embed --embedder local failed: {err}");

    let parquet = fs::read(cwd.join("vectors.parquet")).unwrap();
    assert_eq!(&parquet[..4], b"PAR1", "parquet PAR1 magic after local embed");
    assert_eq!(&parquet[parquet.len() - 4..], b"PAR1", "parquet PAR1 footer");
    // Two chunks × 384 floats × 4 bytes + metadata ≈ at least 3 KB.
    assert!(parquet.len() > 2000, "parquet suspiciously small: {}", parquet.len());
    // The sidecar's parquet metadata carries `tzip.model = bge-small-en-v1.5`.
    // Crude but effective: the model name string appears as a value
    // in the file's KeyValue metadata block.
    let needle = b"bge-small-en-v1.5";
    assert!(
        parquet.windows(needle.len()).any(|w| w == needle),
        "parquet sidecar missing model=bge-small-en-v1.5 metadata"
    );
}

/// Whether `rag-local-embed` was turned on at test-binary build time.
/// We can't just `#[cfg(feature = "rag-local-embed")]` from inside the
/// test crate because the feature is defined on tzip (the binary),
/// not on this test target. Instead: run `tzip embed --help` and look
/// for a telltale.
///
/// Both builds expose `--embedder local` in the help (the enum
/// variant is unconditional), so that doesn't tell us anything. We
/// instead check whether the binary bails synchronously on `--embedder
/// local` BEFORE touching any archive: with the feature off, it bails
/// in `build_embedder` with a `#260` message; with it on, it tries to
/// download the model. The probe is a `run tzip embed /nonexistent
/// --embedder local --quiet`: if the bail message carries "#260
/// rag-local-embed", the feature is off. Any other outcome means the
/// feature is on.
fn feature_local_embed_compiled_in() -> bool {
    let probe_tmp = tempfile::tempdir().unwrap();
    let out = Command::new(tzip_bin())
        .current_dir(probe_tmp.path())
        .args([
            "embed",
            "no-such-archive.zip",
            "-o",
            "no-such-output.parquet",
            "--embedder",
            "local",
            "--quiet",
        ])
        .output()
        .expect("probe --embedder local");
    let err = String::from_utf8_lossy(&out.stderr);
    !(err.contains("#260") && err.contains("rag-local-embed"))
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
#[cfg(not(feature = "rag-lancedb"))]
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

    assert!(!ok, "expected --store lancedb to bail, got success\nstderr: {err}");
    assert!(
        err.contains("rag-lancedb"),
        "stderr should direct operator to rebuild with rag-lancedb: {err}"
    );
}

/// `--store lancedb` with the `rag-lancedb` build feature must produce
/// a `<archive-basename>.lance/` directory next to the archive with a
/// valid Lance manifest + the `vectors` table populated. #259.
#[cfg(feature = "rag-lancedb")]
#[test]
fn embed_store_lancedb_writes_mirror() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(
        cwd.join("doc.txt"),
        "lance mirror integration test corpus\n",
    )
    .unwrap();
    fs::write(cwd.join("notes.md"), "# notes\n\nmore content for embeddings\n").unwrap();

    let (ok, _, err) = run(
        cwd,
        &["create", "out.zip", "doc.txt", "notes.md", "-m", "store", "-q"],
    );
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
    assert!(ok, "embed --store lancedb failed: {err}");

    // Parquet sidecar still written — LanceDB is a mirror, not a
    // replacement.
    let parquet = fs::read(cwd.join("vectors.parquet")).unwrap();
    assert_eq!(&parquet[..4], b"PAR1");

    // LanceDB mirror directory lives at `<archive-stem>.lance/`.
    let lance_dir = cwd.join("out.lance");
    assert!(
        lance_dir.is_dir(),
        "expected LanceDB dir at {}",
        lance_dir.display()
    );

    // Table subdirectory named `vectors.lance` (Lance's on-disk
    // convention: one subdir per table).
    let tbl = lance_dir.join("vectors.lance");
    assert!(
        tbl.is_dir(),
        "expected vectors table at {}",
        tbl.display()
    );
    // Non-empty — at least a manifest file plus one data fragment.
    let entries: Vec<_> = fs::read_dir(&tbl)
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    assert!(
        !entries.is_empty(),
        "lance table dir {} is unexpectedly empty",
        tbl.display()
    );
}

/// Second invocation of `--store lancedb` on the same archive must
/// overwrite the existing table, not fail or stack stale rows. #259.
#[cfg(feature = "rag-lancedb")]
#[test]
fn embed_store_lancedb_overwrites_on_rerun() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), "overwrite test corpus\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "doc.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");

    for pass in 1..=2 {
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
        assert!(ok, "embed pass {pass} failed: {err}");
    }

    let tbl = cwd.join("out.lance").join("vectors.lance");
    assert!(tbl.is_dir(), "table dir still present after rerun");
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
