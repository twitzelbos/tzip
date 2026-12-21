//! `tzip query` end-to-end:
//!   * vector-only round trip with the mock embedder
//!   * hybrid retrieval with a graphrag stub producing richer entity +
//!     community parquets (graph side actually affects ranking)
//!   * graph-only mode returns chunks backed by matched entities
//!   * embedder/model mismatch fails loudly instead of silently
//!     returning garbage
//!   * jsonl output is machine-readable (parses line by line)
//!   * byte-identical output across two runs (determinism contract)

#![cfg(all(feature = "rag", unix))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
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

fn pyarrow_available() -> bool {
    Command::new("python3")
        .args(["-c", "import pyarrow"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Build a Python stub that mimics upstream `graphrag index` with
/// enough columns that our `GraphIndex` loader can actually traverse
/// the result (entities with title + text_unit_ids, community_reports
/// with entities list, relationships with source/target). The rewrite
/// pass in `tzip graphrag ingest` will add the `source` column to
/// text_units from the chunks manifest.
fn write_rich_graphrag_stub(dest: &Path, seed_entities: &[(&str, &str, &[&str])]) {
    // Serialise the entity config into literal Python lists so the
    // stub reads self-contained (no external config file).
    let mut py_entities = String::from("[");
    for (i, (id, title, tus)) in seed_entities.iter().enumerate() {
        if i > 0 {
            py_entities.push(',');
        }
        let tus_lit: Vec<String> =
            tus.iter().map(|s| format!("\"{s}\"")).collect();
        py_entities.push_str(&format!(
            "(\"{id}\",\"{title}\",[{}])",
            tus_lit.join(",")
        ));
    }
    py_entities.push(']');

    let py = format!(
        r#"#!/usr/bin/env python3
import sys, pathlib
import pyarrow as pa
import pyarrow.parquet as pq

args = sys.argv[1:]
if len(args) < 3 or args[0] != "index" or args[1] != "--root":
    print(f"stub: unexpected argv: {{args}}", file=sys.stderr)
    sys.exit(3)
root = pathlib.Path(args[2])
input_dir = root / "input"
out_dir = root / "output"
out_dir.mkdir(parents=True, exist_ok=True)

chunk_titles = sorted(p.stem for p in input_dir.iterdir() if p.suffix == ".txt")
# Mirror upstream: one text_unit per input doc, named tu-0, tu-1, …
tu_ids = [f"tu-{{i}}" for i in range(len(chunk_titles))]
doc_ids = [f"doc-{{i}}" for i in range(len(chunk_titles))]

pq.write_table(
    pa.Table.from_pydict({{"id": doc_ids, "title": chunk_titles}}),
    out_dir / "documents.parquet",
)
pq.write_table(
    pa.Table.from_pydict({{
        "id": tu_ids,
        "document_id": doc_ids,
        "n_tokens": [10] * len(tu_ids),
    }}),
    out_dir / "text_units.parquet",
)

# Entities with title + text_unit_ids list column (schema matches
# what tzip's GraphIndex loader expects).
entities = {seed_entities}
ent_schema = pa.schema([
    ("id", pa.string()),
    ("title", pa.string()),
    ("text_unit_ids", pa.list_(pa.string())),
])
pq.write_table(
    pa.Table.from_pydict(
        {{
            "id": [e[0] for e in entities],
            "title": [e[1] for e in entities],
            "text_unit_ids": [list(e[2]) for e in entities],
        }},
        schema=ent_schema,
    ),
    out_dir / "entities.parquet",
)

# One relationship joining the first two entities (if ≥2).
if len(entities) >= 2:
    rel_schema = pa.schema([
        ("source", pa.string()),
        ("target", pa.string()),
        ("text_unit_ids", pa.list_(pa.string())),
    ])
    pq.write_table(
        pa.Table.from_pydict(
            {{
                "source": [entities[0][0]],
                "target": [entities[1][0]],
                "text_unit_ids": [list(entities[0][2])],
            }},
            schema=rel_schema,
        ),
        out_dir / "relationships.parquet",
    )
else:
    pq.write_table(
        pa.Table.from_pydict({{"id": []}}),
        out_dir / "relationships.parquet",
    )

pq.write_table(
    pa.Table.from_pydict({{"id": ["c0"]}}),
    out_dir / "communities.parquet",
)

cr_schema = pa.schema([
    ("id", pa.string()),
    ("title", pa.string()),
    ("summary", pa.string()),
    ("entities", pa.list_(pa.string())),
])
pq.write_table(
    pa.Table.from_pydict(
        {{
            "id": ["r1"],
            "title": ["Community 0"],
            "summary": ["Report over the test entities."],
            "entities": [[e[0] for e in entities]],
        }},
        schema=cr_schema,
    ),
    out_dir / "community_reports.parquet",
)
print("stub: done", file=sys.stderr)
"#,
        seed_entities = py_entities
    );

    fs::write(dest, py).unwrap();
    let mut perm = fs::metadata(dest).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(dest, perm).unwrap();
}

/// Vector-mode smoke: chunk + embed, then `tzip query --mode vector` and
/// confirm the JSONL carries at least one hit with full URI + chunk_id.
#[test]
fn query_vector_mock_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "The quick brown fox jumps over the lazy dog.\n").unwrap();
    fs::write(cwd.join("b.txt"), "Alice met Bob at the library on Tuesday.\n").unwrap();
    fs::write(cwd.join("c.txt"), "Rust is a systems programming language.\n").unwrap();

    let (ok, _, err) =
        run(cwd, &["create", "out.zip", "a.txt", "b.txt", "c.txt", "-m", "store", "-q"]);
    assert!(ok, "create failed: {err}");
    let (ok, _, err) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "embed failed: {err}");

    let (ok, stdout, err) = run(
        cwd,
        &[
            "query",
            "out.zip",
            "quick brown fox",
            "--mode",
            "vector",
            "--top-k",
            "3",
            "--min-score=-1",
            "--format",
            "jsonl",
            "--quiet",
        ],
    );
    assert!(ok, "query failed: {err}");
    assert!(!stdout.trim().is_empty(), "query returned no results");
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert!(lines.len() >= 1 && lines.len() <= 3);
    // Every line should be a valid JSON object with the expected keys.
    for line in &lines {
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| {
            panic!("bad json line {line:?}: {e}");
        });
        assert!(v.get("chunk_id").is_some());
        assert!(v.get("source").is_some());
        assert!(v.get("score").is_some());
        assert!(v.get("provenance").is_some());
        let prov = v["provenance"].as_str().unwrap();
        assert_eq!(prov, "vector", "vector mode should never emit {prov:?}");
    }
}

/// Hybrid mode: after graphrag ingest with a stub that entity-matches
/// one of the chunks, hybrid ranking should mark that chunk `hybrid`
/// provenance when the query text matches the entity title.
#[test]
fn query_hybrid_with_graphrag_stub_boosts_matched_chunk() {
    if !pyarrow_available() {
        eprintln!("skipping: pyarrow not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "Alice met Bob at the library on Tuesday.\n").unwrap();
    fs::write(cwd.join("b.txt"), "Unrelated text about kites and sailing.\n").unwrap();

    let (ok, _, err) =
        run(cwd, &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"]);
    assert!(ok, "create failed: {err}");
    let (ok, _, err) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "chunk failed: {err}");
    let (ok, _, err) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "embed failed: {err}");

    // Stub: entity "Alice" backed by tu-0 (which rewrite joins to a.txt).
    let stub = cwd.join("stub.py");
    write_rich_graphrag_stub(&stub, &[("e1", "Alice", &["tu-0"])]);

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "out.zip",
            "--llm-url",
            "http://x",
            "--llm-model",
            "stub",
            "--graphrag-bin",
            stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(ok, "graphrag ingest failed: {err}");

    let (ok, stdout, err) = run(
        cwd,
        &[
            "query",
            "out.zip",
            "Alice",
            "--mode",
            "hybrid",
            "--top-k",
            "5",
            "--min-score=-1",
            "--graph-boost",
            "0.5",
            "--format",
            "jsonl",
            "--quiet",
        ],
    );
    assert!(ok, "query failed: {err}");
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert!(!lines.is_empty());

    // At least one hit should carry hybrid provenance and reference a.txt.
    let mut saw_hybrid_for_a = false;
    for line in &lines {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v["provenance"].as_str() == Some("hybrid")
            && v["source"].as_str().unwrap_or("").contains("a.txt")
        {
            saw_hybrid_for_a = true;
            // Graph context should list the matched entity.
            let gctx = v.get("graph_context").expect("hybrid hit needs graph_context");
            let entities = gctx["entities"].as_array().unwrap();
            assert!(
                entities.iter().any(|e| e.as_str() == Some("Alice")),
                "entities should list Alice: {entities:?}"
            );
        }
    }
    assert!(saw_hybrid_for_a, "no hybrid provenance for a.txt: {stdout}");
}

/// Graph-only: should return exactly the URIs the entity match surfaces.
#[test]
fn query_graph_only_returns_entity_backed_chunks() {
    if !pyarrow_available() {
        eprintln!("skipping: pyarrow not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "Entity-backed content.\n").unwrap();
    fs::write(cwd.join("b.txt"), "Unrelated content.\n").unwrap();

    let (ok, _, _) = run(cwd, &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"]);
    assert!(ok);
    let (ok, _, _) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok);
    let (ok, _, _) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok);

    let stub = cwd.join("stub.py");
    write_rich_graphrag_stub(&stub, &[("e1", "UniqueEntityName", &["tu-0"])]);

    let (ok, _, _) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "out.zip",
            "--llm-url",
            "http://x",
            "--llm-model",
            "s",
            "--graphrag-bin",
            stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(ok);

    let (ok, stdout, err) = run(
        cwd,
        &[
            "query",
            "out.zip",
            "UniqueEntityName",
            "--mode",
            "graph",
            "--top-k",
            "5",
            "--format",
            "jsonl",
            "--quiet",
        ],
    );
    assert!(ok, "query failed: {err}");
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 1, "expected exactly one graph hit: {stdout}");
    let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(v["provenance"].as_str(), Some("graph"));
    assert!(v["source"].as_str().unwrap_or("").contains("a.txt"));
}

/// Embedder/sidecar model mismatch MUST hard-fail — mismatched embedders
/// silently return garbage results, so the only safe default is refusal.
#[test]
fn query_embedder_mismatch_fails_loud() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "content\n").unwrap();
    let (ok, _, _) = run(cwd, &["create", "out.zip", "a.txt", "-m", "store", "-q"]);
    assert!(ok);
    let (ok, _, _) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok);

    // Sidecar was built with mock-blake3-384. Asking with --embedder api
    // and a different --api-model string should trigger the hard fail.
    let (ok, _, err) = run(
        cwd,
        &[
            "query",
            "out.zip",
            "anything",
            "--embedder",
            "api",
            "--api-url",
            "http://invalid.example",
            "--api-model",
            "some-other-model",
            "--format",
            "jsonl",
            "--quiet",
        ],
    );
    assert!(!ok, "mismatched embedder should fail");
    assert!(
        err.contains("embedder model") && err.contains("sidecar model"),
        "err explains the mismatch: {err}"
    );
}

/// Two runs over the same archive + query → byte-identical stdout.
#[test]
fn query_determinism_byte_identical_across_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "deterministic content for repeatability\n").unwrap();
    fs::write(cwd.join("b.txt"), "a second entry to widen the result pool\n").unwrap();
    let (ok, _, _) = run(cwd, &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"]);
    assert!(ok);
    let (ok, _, _) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok);

    let args = &[
        "query",
        "out.zip",
        "deterministic",
        "--mode",
        "vector",
        "--top-k",
        "2",
        "--min-score=-1",
        "--format",
        "jsonl",
        "--no-color",
        "--quiet",
    ];
    let (ok1, out1, _) = run(cwd, args);
    let (ok2, out2, _) = run(cwd, args);
    assert!(ok1 && ok2);
    assert_eq!(out1, out2, "two runs should be byte-identical");
}

/// The default `text` format auto-disables color when stdout is piped.
#[test]
fn query_text_format_pipe_safe_no_ansi_escapes() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "pipe safety check content\n").unwrap();
    let (ok, _, _) = run(cwd, &["create", "out.zip", "a.txt", "-m", "store", "-q"]);
    assert!(ok);
    let (ok, _, _) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok);

    let (ok, stdout, err) = run(
        cwd,
        &[
            "query",
            "out.zip",
            "pipe",
            "--mode",
            "vector",
            "--top-k",
            "1",
            "--min-score=-1",
            "--quiet",
        ],
    );
    assert!(ok, "query failed: {err}");
    // Captured stdout is not a TTY → no color even without --no-color.
    assert!(!stdout.contains('\x1b'), "piped output should have no ANSI: {stdout}");
    assert!(stdout.contains("tzip://"), "piped output should still show URI: {stdout}");
}
