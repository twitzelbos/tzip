//! Integration tests for `tzip chunk/embed/graphrag ingest
//! --with-manifest` on `s3://` archives (#265).
//!
//! Each test runs the shell `tzip` binary against the mock S3 server
//! from `mock_s3.rs`, exercising the full dispatch chain:
//!
//!   1. `update_remote_sidecar::inject_sidecar_via_update` sees
//!      `s3://…`, builds Options with `--delete <sidecar_name>` and
//!      hands them to `update_s3::run_update_s3`.
//!   2. The S3 writer path takes the `delete + add` branch
//!      (`run_update_s3_delete` → `encode_delete_tail` →
//!      `multipart_rebuild_with_deletes`) when a prior sidecar exists,
//!      or the pure-add branch otherwise.
//!   3. `CompleteMultipartUpload` swaps the live object server-side;
//!      a fresh reader sees every prior entry PLUS the new sidecar.
//!
//! Lives alongside `mount_s3_rw.rs` / `mount_s3_rw_pqc.rs` and reuses
//! the same mock harness. Only `s3://` is exercised at the integration
//! layer — the http(s):// dispatch runs the same shared helper and is
//! covered end-to-end by `writer_s3.rs`'s tzip-serve tests.

#![cfg(all(feature = "rag", unix))]

#[path = "mock_s3.rs"]
mod mock;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use mock::*;
use tzip::reader;

/// Small corpus — well below the 32 MiB `SINGLE_PUT_MAX_TOTAL`, so
/// the add-only sidecar injection dispatches through the single-PUT
/// fallback (`run_update_s3 → run_update_remote_mpu → single_put_
/// fallback`). Fine — the helper under test doesn't care which S3
/// sub-path runs; it just needs to land the sidecar atomically.
fn make_small_corpus(root: &Path) {
    fs::create_dir_all(root).unwrap();
    fs::write(
        root.join("alice.txt"),
        "Alice met Bob at the library.\nThey discussed a paper.\n",
    )
    .unwrap();
    fs::write(
        root.join("charlie.txt"),
        "Charlie worked at the same lab.\nHe wrote the follow-up.\n",
    )
    .unwrap();
}

/// chunk → embed round-trip on s3://. After both calls the remote
/// archive must carry both sidecars plus the original entries, and
/// `tzip resolve` on a URI the sidecar points at must return the
/// original bytes (end-to-end provenance check for #265 acceptance).
#[test]
fn rag_with_manifest_s3_chunk_embed_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_small_corpus(&corpus);
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);

    let archive_url = "s3://mybucket/out.zip";

    // 1. `tzip chunk --with-manifest s3://…`
    let (ok, _, err) = run_tzip(
        tmp.path(),
        &["chunk", archive_url, "--with-manifest", "--quiet"],
        &env_ref,
    );
    assert!(ok, "chunk --with-manifest s3:// failed: {err}");

    // 2. `tzip embed --with-manifest s3://…` — this reads the prior
    //    archive back from S3, finds the chunks sidecar we just put
    //    there, embeds it, and re-writes the archive with the new
    //    vectors sidecar added alongside.
    let (ok, _, err) = run_tzip(
        tmp.path(),
        &["embed", archive_url, "--with-manifest", "--quiet"],
        &env_ref,
    );
    assert!(ok, "embed --with-manifest s3:// failed: {err}");

    // 3. Re-open the archive from the mock and verify both sidecars
    //    are present along with the original entries.
    for (k, v) in &env {
        std::env::set_var(k, v);
    }
    let opened = reader::open_archive(archive_url).expect("re-open after embed");
    let mut arch = opened.into_archive();
    let names: Vec<String> = arch.iter_entries().map(|e| e.name.clone()).collect();
    for want in &[
        "corpus/alice.txt",
        "corpus/charlie.txt",
        ".tzip/chunks.v1.jsonl",
        ".tzip/vectors.v1.parquet",
    ] {
        assert!(
            names.iter().any(|n| n == want),
            "entry {want} missing from post-embed archive; have {:?}",
            names
        );
    }

    // 4. Sanity: both sidecars decode to non-empty bodies with the
    //    expected magic. chunks.v1.jsonl is JSONL (first byte `{`),
    //    vectors.v1.parquet is a Parquet file (PAR1 header + footer).
    let chunks_idx = names.iter().position(|n| n == ".tzip/chunks.v1.jsonl").unwrap();
    let mut chunks_body = Vec::new();
    arch.stream_entry_to(chunks_idx, None, &mut chunks_body).unwrap();
    assert!(
        chunks_body.starts_with(b"{"),
        "chunks sidecar should start with a JSON object: {:?}",
        &chunks_body[..chunks_body.len().min(32)],
    );

    let vectors_idx = names
        .iter()
        .position(|n| n == ".tzip/vectors.v1.parquet")
        .unwrap();
    let mut vectors_body = Vec::new();
    arch.stream_entry_to(vectors_idx, None, &mut vectors_body).unwrap();
    assert_eq!(&vectors_body[..4], b"PAR1", "vectors parquet magic head");
    assert_eq!(
        &vectors_body[vectors_body.len() - 4..],
        b"PAR1",
        "vectors parquet magic tail",
    );

    // 5. Round-trip `tzip resolve` on a URI pulled from the chunks
    //    sidecar. The source URI points at the ORIGINAL corpus
    //    entry; resolve must stream the matching bytes back from S3.
    //    This closes the acceptance item on #265 for remote URIs.
    drop(arch);
    let uri = extract_first_chunk_source(&chunks_body);
    let (ok, stdout, err) = run_tzip(
        tmp.path(),
        &["resolve", "--archive", archive_url, &uri],
        &env_ref,
    );
    assert!(ok, "resolve failed: {err}");
    // Resolve's default output is the entry bytes; alice.txt and
    // charlie.txt both have deterministic known contents, so the
    // chunker returned a URI that must point at a prefix of one of
    // them.
    let out = String::from_utf8(stdout).expect("resolve stdout utf-8");
    assert!(
        out.contains("Alice") || out.contains("Charlie"),
        "resolve output should contain original corpus text: {out:?}",
    );

    for (k, _) in &env {
        std::env::remove_var(k);
    }
}

/// `tzip graphrag ingest --with-manifest s3://…` round-trip. Uses a
/// Python stub binary that mimics upstream's `graphrag index --root`
/// contract (same stub shape as the local `rag_graphrag` test suite)
/// so no real LLM is involved.
#[test]
fn rag_with_manifest_s3_graphrag_ingest() {
    if !pyarrow_available() {
        eprintln!("skipping: pyarrow not installed (stub needs it to drive the ingest)");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_small_corpus(&corpus);
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let archive_url = "s3://mybucket/out.zip";

    // 1. Chunk first — graphrag reads the chunks sidecar from the
    //    archive. On a remote archive this itself exercises the #265
    //    chunk path.
    let (ok, _, err) = run_tzip(
        tmp.path(),
        &["chunk", archive_url, "--with-manifest", "--quiet"],
        &env_ref,
    );
    assert!(ok, "chunk --with-manifest failed: {err}");

    // 2. Write the Python stub.
    let stub = tmp.path().join("graphrag-stub.py");
    write_graphrag_stub(&stub);

    // 3. Run graphrag ingest.
    let (ok, _, err) = run_tzip(
        tmp.path(),
        &[
            "graphrag",
            "ingest",
            archive_url,
            "--llm-url",
            "https://not-used-by-stub.example.com/v1",
            "--llm-model",
            "stub-model",
            "--graphrag-bin",
            stub.to_str().unwrap(),
            "--quiet",
        ],
        &env_ref,
    );
    assert!(ok, "graphrag ingest --with-manifest s3:// failed: {err}");

    // 4. Verify all six graphrag sidecars landed in the remote
    //    archive alongside the original entries + chunks sidecar.
    for (k, v) in &env {
        std::env::set_var(k, v);
    }
    let opened = reader::open_archive(archive_url).expect("re-open after graphrag");
    let arch = opened.into_archive();
    let names: Vec<String> = arch.iter_entries().map(|e| e.name.clone()).collect();
    for name in &[
        "documents",
        "text_units",
        "entities",
        "relationships",
        "communities",
        "community_reports",
    ] {
        let want = format!(".tzip/graphrag/{name}.v1.parquet");
        assert!(
            names.iter().any(|n| *n == want),
            "entry {want} missing from post-ingest archive; have {:?}",
            names
        );
    }
    // Chunks sidecar + corpus must survive the rebuild too.
    assert!(
        names.iter().any(|n| n == ".tzip/chunks.v1.jsonl"),
        "chunks sidecar dropped across graphrag rebuild",
    );
    assert!(
        names.iter().any(|n| n == "corpus/alice.txt"),
        "original corpus entry dropped: {names:?}",
    );
    for (k, _) in &env {
        std::env::remove_var(k);
    }
}

/// Extract the `source` URI off the first chunk record in a chunks
/// sidecar JSONL body. Skips the run-header line.
fn extract_first_chunk_source(body: &[u8]) -> String {
    let text = std::str::from_utf8(body).expect("chunks sidecar utf-8");
    let mut lines = text.lines();
    // Line 1 is the run header.
    let _ = lines.next();
    let first = lines.next().expect("chunks sidecar has at least one chunk line");
    let v: serde_json::Value = serde_json::from_str(first).expect("chunk line is JSON");
    v.get("source")
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
        .expect("chunk line has a `source` field")
}

fn pyarrow_available() -> bool {
    let out = Command::new("python3")
        .args(["-c", "import pyarrow"])
        .output();
    match out {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

/// Same stub `tests/cmd/rag/graphrag.rs` uses — mirrors upstream
/// Python GraphRAG's `index --root <ROOT>` contract so we can
/// exercise the pipeline without a real LLM. Writes the six parquet
/// files the rewrite pass expects, with a `documents.parquet.title`
/// column spelling out the chunk ids (= staged input filenames,
/// sans .txt).
fn write_graphrag_stub(dest: &Path) {
    let py = r#"#!/usr/bin/env python3
import sys, pathlib
try:
    import pyarrow as pa
    import pyarrow.parquet as pq
except Exception as e:
    print(f"stub: pyarrow missing: {e}", file=sys.stderr)
    sys.exit(2)

args = sys.argv[1:]
if len(args) < 3 or args[0] != "index" or args[1] != "--root":
    print(f"stub: unexpected argv: {args}", file=sys.stderr)
    sys.exit(3)
root = pathlib.Path(args[2])
input_dir = root / "input"
out_dir = root / "output"
out_dir.mkdir(parents=True, exist_ok=True)

chunk_ids = []
for p in sorted(input_dir.iterdir()):
    if p.suffix == ".txt":
        chunk_ids.append(p.stem)

doc_ids = [f"doc-{i}" for i in range(len(chunk_ids))]
pq.write_table(
    pa.Table.from_pydict({"id": doc_ids, "title": chunk_ids}),
    out_dir / "documents.parquet",
)
tu_ids = [f"tu-{i}" for i in range(len(chunk_ids))]
pq.write_table(
    pa.Table.from_pydict({
        "id": tu_ids,
        "document_id": list(doc_ids),
        "n_tokens": [10 + i for i in range(len(chunk_ids))],
    }),
    out_dir / "text_units.parquet",
)
for name in ("entities", "relationships", "communities", "community_reports"):
    pq.write_table(
        pa.Table.from_pydict({"id": [f"{name}-0"]}),
        out_dir / f"{name}.parquet",
    )
"#;
    fs::write(dest, py).unwrap();
    let mut perm = fs::metadata(dest).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(dest, perm).unwrap();
}
