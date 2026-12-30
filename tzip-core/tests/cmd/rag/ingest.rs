//! `tzip rag-ingest` end-to-end (#305):
//!   * runs chunk → embed → cluster in one invocation
//!   * all three sidecars land in the archive
//!   * --skip-chunk / --skip-embed / --skip-cluster run a subset
//!   * re-running completes cleanly (each stage respects incremental)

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

fn setup_corpus(cwd: &Path) {
    fs::write(cwd.join("a.txt"), "first document about alpha beta greek letters\n").unwrap();
    fs::write(cwd.join("b.txt"), "second document about derivatives integrals calculus\n").unwrap();
    fs::write(cwd.join("c.txt"), "third document about planets stars galaxies astronomy\n").unwrap();
    let (ok, _, err) = run(
        cwd,
        &["create", "corpus.zip", "a.txt", "b.txt", "c.txt", "-m", "store", "-q"],
    );
    assert!(ok, "create: {err}");
}

#[test]
fn rag_ingest_runs_all_three_stages_and_injects_sidecars() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_corpus(cwd);

    let (ok, _, err) = run(
        cwd,
        &["rag-ingest", "corpus.zip", "--embedder", "mock", "--k", "2", "--no-verify", "-q"],
    );
    assert!(ok, "rag-ingest: {err}");

    // All three sidecars present.
    let (_, listing, _) = run(cwd, &["ls", "corpus.zip"]);
    for sidecar in [
        ".tzip/chunks.v1.jsonl",
        ".tzip/vectors.v1.parquet",
        ".tzip/cluster.v1.clusters.parquet",
    ] {
        assert!(
            listing.contains(sidecar),
            "missing {sidecar} after rag-ingest; listing was:\n{listing}"
        );
    }
}

#[test]
fn rag_ingest_reports_stage_timings_in_summary() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_corpus(cwd);

    let (ok, _, err) = run(
        cwd,
        &["rag-ingest", "corpus.zip", "--embedder", "mock", "--k", "2", "--no-verify"],
    );
    assert!(ok, "rag-ingest: {err}");
    assert!(
        err.contains("chunk=") && err.contains("embed=") && err.contains("cluster="),
        "summary must list per-stage timings: {err}"
    );
}

#[test]
fn rag_ingest_skip_flags_run_subset() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_corpus(cwd);

    // Bootstrap chunks + vectors via a full run.
    let (ok, _, err) = run(
        cwd,
        &["rag-ingest", "corpus.zip", "--embedder", "mock", "--k", "2", "--no-verify", "-q"],
    );
    assert!(ok, "bootstrap rag-ingest: {err}");

    // Cluster-only re-run: different k, no chunk/embed work.
    let (ok, _, err) = run(
        cwd,
        &[
            "rag-ingest", "corpus.zip",
            "--skip-chunk", "--skip-embed",
            "--embedder", "mock", "--k", "3",
            "--no-verify",
        ],
    );
    assert!(ok, "cluster-only rag-ingest: {err}");
    assert!(
        err.contains("cluster=") && !err.contains("chunk=") && !err.contains("embed="),
        "summary should only report cluster: {err}"
    );
}

#[test]
fn rag_ingest_is_rerunnable() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_corpus(cwd);

    for round in 1..=2 {
        let (ok, _, err) = run(
            cwd,
            &["rag-ingest", "corpus.zip", "--embedder", "mock", "--k", "2", "--no-verify", "-q"],
        );
        assert!(ok, "rag-ingest round {round}: {err}");
    }

    // Final state: all sidecars present.
    let (_, listing, _) = run(cwd, &["ls", "corpus.zip"]);
    assert!(listing.contains(".tzip/chunks.v1.jsonl"));
    assert!(listing.contains(".tzip/vectors.v1.parquet"));
    assert!(listing.contains(".tzip/cluster.v1.clusters.parquet"));
}
