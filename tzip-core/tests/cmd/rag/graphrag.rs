//! `tzip graphrag ingest` end-to-end, stub-based (no network, no LLM).
//!
//! The tests swap out upstream's Python `graphrag` with a bash stub
//! that mimics its contract: read `<root>/input/*.txt`, emit the six
//! expected `<root>/output/<name>.parquet` files with the minimal
//! schema upstream produces. Zero API calls, deterministic, runnable
//! in any CI environment.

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

/// Build a Python stub that stands in for the real `graphrag` CLI.
///
/// The stub:
///   * accepts `index --root <ROOT>` argv (upstream's actual shape)
///   * reads every `<ROOT>/input/*.txt` to learn the chunk_ids
///   * writes `<ROOT>/output/{documents,text_units,entities,
///     relationships,communities,community_reports}.parquet`
///   * exits 0
///
/// `documents.parquet` carries `id` + `title` columns where title is
/// the input filename sans `.txt` (= chunk_id). `text_units.parquet`
/// carries `id` + `document_id` + `n_tokens`, one row per input doc
/// linked to that doc's id. The remaining four tables are present
/// but empty-schema parquets — enough for the rewrite pass to pick
/// them up and inject.
fn write_graphrag_stub(dest: &Path) {
    // The stub uses Python because we need to write valid parquet
    // and bash alone can't. Python 3 is universally present on CI
    // runners we target.
    let py = r#"#!/usr/bin/env python3
import sys, os, pathlib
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

print("stub: scanning input/", file=sys.stderr)
chunk_ids = []
for p in sorted(input_dir.iterdir()):
    if p.suffix == ".txt":
        chunk_ids.append(p.stem)

# documents.parquet(id, title)
doc_ids = [f"doc-{i}" for i in range(len(chunk_ids))]
pq.write_table(
    pa.Table.from_pydict({"id": doc_ids, "title": chunk_ids}),
    out_dir / "documents.parquet",
)
print(f"stub: wrote documents.parquet ({len(doc_ids)} rows)", file=sys.stderr)

# text_units.parquet(id, document_id, n_tokens)
tu_ids = [f"tu-{i}" for i in range(len(chunk_ids))]
tu_doc_ids = list(doc_ids)
n_tokens = [10 + i for i in range(len(chunk_ids))]
pq.write_table(
    pa.Table.from_pydict({"id": tu_ids, "document_id": tu_doc_ids, "n_tokens": n_tokens}),
    out_dir / "text_units.parquet",
)
print(f"stub: wrote text_units.parquet ({len(tu_ids)} rows)", file=sys.stderr)

# entities/relationships/communities/community_reports: minimal
# parquets with a single string column. Rewrite pass passes them
# through untouched.
for name in ("entities", "relationships", "communities", "community_reports"):
    pq.write_table(
        pa.Table.from_pydict({"id": [f"{name}-0"]}),
        out_dir / f"{name}.parquet",
    )
    print(f"stub: wrote {name}.parquet", file=sys.stderr)

print("stub: done", file=sys.stderr)
"#;
    fs::write(dest, py).unwrap();
    let mut perm = fs::metadata(dest).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(dest, perm).unwrap();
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

/// Happy-path end-to-end: build an archive, chunk --with-manifest,
/// graphrag ingest with the stub, verify six sidecars land.
#[test]
fn graphrag_ingest_stub_round_trip() {
    if !pyarrow_available() {
        eprintln!("skipping: pyarrow not installed (test needs it to drive the stub)");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();

    // Small corpus → chunks sidecar.
    fs::write(cwd.join("a.txt"), "Alice met Bob at the library.\n").unwrap();
    fs::write(cwd.join("b.txt"), "Charlie discovered a new paper.\n").unwrap();

    let (ok, _, err) = run(
        cwd,
        &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"],
    );
    assert!(ok, "create failed: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "chunk failed: {err}");

    // Stub binary.
    let stub = cwd.join("graphrag-stub.py");
    write_graphrag_stub(&stub);

    // Run ingest.
    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "out.zip",
            "--llm-url",
            "https://not-used-by-stub.example.com/v1",
            "--llm-model",
            "stub-model",
            "--graphrag-bin",
            stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(ok, "graphrag ingest failed: {err}");

    // Verify the six sidecars landed inside the archive via `tzip cat`.
    for name in [
        "documents",
        "text_units",
        "entities",
        "relationships",
        "communities",
        "community_reports",
    ] {
        let entry = format!(".tzip/graphrag/{name}.v1.parquet");
        let out = Command::new(tzip_bin())
            .current_dir(cwd)
            .args(["cat", "out.zip", &entry])
            .output()
            .expect("tzip cat");
        assert!(
            out.status.success(),
            "cat {entry} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let body = out.stdout;
        assert_eq!(&body[..4], b"PAR1", "{entry} parquet magic head");
        assert_eq!(&body[body.len() - 4..], b"PAR1", "{entry} parquet magic tail");
    }
}

/// `tzip graphrag ingest` with a stub that exits non-zero → wrapper
/// surfaces exit code + tail of stderr. Also covers the "keep-staging
/// to inspect" hint.
#[test]
fn graphrag_ingest_subprocess_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "content\n").unwrap();

    let (ok, _, _) = run(
        cwd,
        &["create", "out.zip", "a.txt", "-m", "store", "-q"],
    );
    assert!(ok);
    let (ok, _, _) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok);

    let stub = cwd.join("fail.sh");
    fs::write(
        &stub,
        "#!/bin/sh\necho \"catastrophic failure\" >&2\nexit 7\n",
    )
    .unwrap();
    let mut perm = fs::metadata(&stub).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(&stub, perm).unwrap();

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "out.zip",
            "--llm-url",
            "http://x",
            "--llm-model",
            "m",
            "--graphrag-bin",
            stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(!ok, "expected failure");
    assert!(err.contains("status 7"), "exit code in err: {err}");
    assert!(
        err.contains("catastrophic failure"),
        "stderr tail in err: {err}"
    );
    assert!(
        err.contains("--keep-staging"),
        "operator hint in err: {err}"
    );
}

/// Missing chunks sidecar → clear error, says to run `tzip chunk`.
#[test]
fn graphrag_ingest_missing_chunks_sidecar() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "content\n").unwrap();
    let (ok, _, _) = run(
        cwd,
        &["create", "out.zip", "a.txt", "-m", "store", "-q"],
    );
    assert!(ok);

    // Deliberately skip `tzip chunk`.
    // Still need a stub so bin resolution passes — we're testing a
    // different error path.
    let stub = cwd.join("stub.sh");
    fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
    let mut perm = fs::metadata(&stub).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(&stub, perm).unwrap();

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "out.zip",
            "--llm-url",
            "http://x",
            "--llm-model",
            "m",
            "--graphrag-bin",
            stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(!ok);
    assert!(
        err.contains(".tzip/chunks.v1.jsonl") || err.contains("chunks.v1.jsonl"),
        "err names sidecar: {err}"
    );
    assert!(err.contains("tzip chunk"), "err hints `tzip chunk`: {err}");
}

/// Missing `--graphrag-bin` → clear error mentioning `pip install
/// graphrag`.
#[test]
fn graphrag_ingest_missing_bin() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "content\n").unwrap();
    let (ok, _, _) = run(
        cwd,
        &["create", "out.zip", "a.txt", "-m", "store", "-q"],
    );
    assert!(ok);
    let (ok, _, _) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok);

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "out.zip",
            "--llm-url",
            "http://x",
            "--llm-model",
            "m",
            "--graphrag-bin",
            "/does/not/exist/graphrag",
            "--quiet",
        ],
    );
    assert!(!ok);
    assert!(
        err.contains("not found") && err.contains("graphrag"),
        "err hints missing bin: {err}"
    );
}

/// Missing `--llm-model` → clap-level enforcement (required flag).
#[test]
fn graphrag_ingest_missing_llm_model() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "content\n").unwrap();
    let (ok, _, _) = run(
        cwd,
        &["create", "out.zip", "a.txt", "-m", "store", "-q"],
    );
    assert!(ok);

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "out.zip",
            "--llm-url",
            "http://x",
            "--quiet",
        ],
    );
    assert!(!ok);
    assert!(
        err.contains("--llm-model") || err.contains("required"),
        "err mentions required flag: {err}"
    );
}

/// S3 archive URL → bail with a clear "not supported in this
/// increment" error, same shape as `tzip chunk --with-manifest`.
#[test]
fn graphrag_ingest_rejects_remote_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag",
            "ingest",
            "s3://bucket/key.zip",
            "--llm-url",
            "http://x",
            "--llm-model",
            "m",
            "--quiet",
        ],
    );
    assert!(!ok);
    assert!(
        err.contains("remote archives") && err.contains("not supported"),
        "err rejects remote: {err}"
    );
}

/// Regression for [#271](https://github.com/twitzelbos/tzip/issues/271):
/// `--with-manifest` across chunk → embed → graphrag ingest MUST
/// preserve the pre-existing RAG sidecars. Before the fix, each
/// injection rebuilt the archive and the rebuild path stripped ALL
/// `.tzip/*` entries indiscriminately (to kill stale CDR-offset
/// indices), taking the content-addressed RAG sidecars with them.
#[test]
fn with_manifest_preserves_prior_rag_sidecars_across_pipeline() {
    if !pyarrow_available() {
        eprintln!("skipping: pyarrow not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "Alice met Bob at the library.\n").unwrap();
    fs::write(cwd.join("b.txt"), "Charlie read a book.\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");
    let (ok, _, err) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "chunk --with-manifest: {err}");
    let (ok, _, err) = run(cwd, &["embed", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "embed --with-manifest: {err}");

    let stub = cwd.join("graphrag-stub.py");
    write_graphrag_stub(&stub);
    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag", "ingest", "out.zip",
            "--llm-url", "http://x",
            "--llm-model", "m",
            "--graphrag-bin", stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(ok, "graphrag ingest --with-manifest: {err}");

    // List the archive contents and assert all three sidecar
    // families survived. Payload entries must survive too.
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(["ls", "out.zip"])
        .output()
        .expect("tzip ls");
    assert!(
        out.status.success(),
        "ls: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listing = String::from_utf8_lossy(&out.stdout);
    for expected in &[
        "a.txt",
        "b.txt",
        ".tzip/chunks.v1.jsonl",
        ".tzip/vectors.v1.parquet",
        ".tzip/graphrag/documents.v1.parquet",
        ".tzip/graphrag/entities.v1.parquet",
        ".tzip/graphrag/relationships.v1.parquet",
        ".tzip/graphrag/communities.v1.parquet",
        ".tzip/graphrag/community_reports.v1.parquet",
        ".tzip/graphrag/text_units.v1.parquet",
    ] {
        assert!(
            listing.lines().any(|l| l.contains(expected)),
            "missing sidecar {expected} from archive listing:\n{listing}"
        );
    }
}

/// `tzip graphrag ingest --incremental` on an archive whose chunks
/// haven't changed since the prior ingest should skip the LLM
/// invocation entirely and emit the "no chunk-set changes" line.
#[test]
fn graphrag_incremental_noop_skips_subprocess() {
    if !pyarrow_available() {
        eprintln!("skipping: pyarrow not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "Alice met Bob at the library.\n").unwrap();
    fs::write(cwd.join("b.txt"), "Charlie read a book.\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "a.txt", "b.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");
    let (ok, _, err) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "chunk: {err}");

    let stub = cwd.join("graphrag-stub.py");
    write_graphrag_stub(&stub);

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag", "ingest", "out.zip",
            "--llm-url", "https://not-used.example.com/v1",
            "--llm-model", "stub-model",
            "--graphrag-bin", stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(ok, "baseline ingest: {err}");

    // Replace stub with one that exits non-zero — proves the
    // incremental path never calls it.
    fs::write(&stub, "#!/bin/sh\necho stub-should-not-run >&2\nexit 7\n").unwrap();
    let mut perm = fs::metadata(&stub).unwrap().permissions();
    perm.set_mode(0o755);
    fs::set_permissions(&stub, perm).unwrap();

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag", "ingest", "out.zip",
            "--llm-url", "https://not-used.example.com/v1",
            "--llm-model", "stub-model",
            "--graphrag-bin", stub.to_str().unwrap(),
            "--incremental",
        ],
    );
    assert!(ok, "incremental no-op must succeed: {err}");
    assert!(
        err.contains("no chunk-set changes") && err.contains("skipping LLM calls"),
        "stderr missing noop diagnostic: {err}"
    );
    assert!(
        !err.contains("stub-should-not-run"),
        "stub was invoked despite noop: {err}"
    );
}

/// `tzip graphrag ingest --incremental` on an archive whose chunks
/// set has drifted (new entry added) must bail with a clear
/// chunk-set-drift message rather than attempting a merge.
#[test]
fn graphrag_incremental_drift_bails() {
    if !pyarrow_available() {
        eprintln!("skipping: pyarrow not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), "Alice met Bob at the library.\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "out.zip", "a.txt", "-m", "store", "-q"]);
    assert!(ok, "create: {err}");
    let (ok, _, err) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "chunk: {err}");

    let stub = cwd.join("graphrag-stub.py");
    write_graphrag_stub(&stub);

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag", "ingest", "out.zip",
            "--llm-url", "https://not-used.example.com/v1",
            "--llm-model", "stub-model",
            "--graphrag-bin", stub.to_str().unwrap(),
            "--quiet",
        ],
    );
    assert!(ok, "baseline ingest: {err}");

    // Add a new entry via `tzip u` (preserves graphrag sidecars).
    fs::write(cwd.join("c.txt"), "Dave appeared in the plot.\n").unwrap();
    let (ok, _, err) = run(cwd, &["u", "out.zip", "c.txt", "-q"]);
    assert!(ok, "tzip u: {err}");

    // Refresh the chunks sidecar via --with-manifest. Post-#271
    // `--with-manifest` preserves other `.tzip/` RAG sidecars across
    // rebuild, so the graphrag sidecars from the baseline ingest stay
    // put and --incremental has prior state to compare against.
    let (ok, _, err) = run(cwd, &["chunk", "out.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "re-chunk --with-manifest: {err}");

    let (ok, _, err) = run(
        cwd,
        &[
            "graphrag", "ingest", "out.zip",
            "--llm-url", "https://not-used.example.com/v1",
            "--llm-model", "stub-model",
            "--graphrag-bin", stub.to_str().unwrap(),
            "--incremental",
        ],
    );
    assert!(!ok, "expected drift bail, got success: {err}");
    assert!(
        err.contains("chunk-set drift detected")
            && err.contains("without --incremental"),
        "stderr missing drift diagnostic: {err}"
    );
}
