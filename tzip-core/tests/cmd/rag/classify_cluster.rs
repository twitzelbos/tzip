//! `tzip classify` + `tzip cluster` end-to-end:
//!   * build a small archive, embed with mock, classify + cluster
//!   * round-trip via `--with-manifest` (sidecars injected back)
//!   * `--output-dir` emits external parquet files with PAR1 magic
//!   * model-mismatch between labels embedder and sidecar bails
//!   * cluster handles k <= rows cleanly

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

fn setup_archive_with_vectors(cwd: &Path) {
    fs::write(cwd.join("doc1.txt"), "the first greek letter is alpha, used in angles and ratios\n").unwrap();
    fs::write(cwd.join("doc2.txt"), "the second greek letter is beta, used in beta testing and finance\n").unwrap();
    fs::write(cwd.join("doc3.txt"), "the third greek letter is gamma, used in radiation and distributions\n").unwrap();

    let (ok, _, err) = run(
        cwd,
        &["create", "corpus.zip", "doc1.txt", "doc2.txt", "doc3.txt", "-m", "store", "-q"],
    );
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "corpus.zip", "--with-manifest", "-q"]);
    assert!(ok, "chunk: {err}");

    let (ok, _, err) = run(cwd, &["embed", "corpus.zip", "--with-manifest", "-q"]);
    assert!(ok, "embed: {err}");
}

#[test]
fn classify_with_manifest_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_archive_with_vectors(cwd);

    fs::write(
        cwd.join("themes.yml"),
        "labels:\n  - name: greek-letters\n    description: alpha beta gamma delta greek letters\n  - name: finance\n    description: stocks bonds interest money markets\n",
    )
    .unwrap();

    let (ok, _, err) = run(
        cwd,
        &[
            "classify",
            "corpus.zip",
            "--labels",
            "themes.yml",
            "--with-manifest",
            "--min-score",
            "0.0",
            "-q",
        ],
    );
    assert!(ok, "classify --with-manifest: {err}");

    // Verify both sidecars landed inside the archive.
    let (ok, stdout, err) = run(cwd, &["ls", "corpus.zip"]);
    assert!(ok, "ls: {err}");
    assert!(
        stdout.contains(".tzip/classify.v1.chunks.parquet"),
        "chunks sidecar missing: {stdout}"
    );
    assert!(
        stdout.contains(".tzip/classify.v1.entries.parquet"),
        "entries sidecar missing: {stdout}"
    );
}

#[test]
fn classify_output_dir_writes_parquet() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_archive_with_vectors(cwd);
    fs::write(
        cwd.join("themes.yml"),
        "labels:\n  - name: greek-letters\n    description: alpha beta gamma greek letters\n",
    )
    .unwrap();
    fs::create_dir_all(cwd.join("out")).unwrap();

    let (ok, _, err) = run(
        cwd,
        &[
            "classify",
            "corpus.zip",
            "--labels",
            "themes.yml",
            "-o",
            "out",
            "--min-score",
            "0.0",
            "-q",
        ],
    );
    assert!(ok, "classify -o: {err}");
    let chunks = fs::read(cwd.join("out/classify.v1.chunks.parquet")).unwrap();
    assert_eq!(&chunks[..4], b"PAR1", "chunks sidecar missing PAR1 header");
    let entries = fs::read(cwd.join("out/classify.v1.entries.parquet")).unwrap();
    assert_eq!(&entries[..4], b"PAR1");
}

#[test]
fn classify_empty_labels_bails() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_archive_with_vectors(cwd);
    fs::write(cwd.join("empty.yml"), "labels: []\n").unwrap();
    let (ok, _, err) = run(
        cwd,
        &[
            "classify",
            "corpus.zip",
            "--labels",
            "empty.yml",
            "-o",
            ".",
            "-q",
        ],
    );
    assert!(!ok);
    assert!(err.contains("empty"), "stderr should mention empty labels: {err}");
}

#[test]
fn cluster_output_dir_writes_three_parquets() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_archive_with_vectors(cwd);
    fs::create_dir_all(cwd.join("out")).unwrap();

    let (ok, _, err) = run(
        cwd,
        &[
            "cluster",
            "corpus.zip",
            "--k",
            "2",
            "--seed",
            "7",
            "-o",
            "out",
            "-q",
        ],
    );
    assert!(ok, "cluster -o: {err}");
    for name in [
        "cluster.v1.chunks.parquet",
        "cluster.v1.entries.parquet",
        "cluster.v1.clusters.parquet",
    ] {
        let p = cwd.join("out").join(name);
        let bytes = fs::read(&p)
            .unwrap_or_else(|e| panic!("missing {}: {e}", p.display()));
        assert_eq!(&bytes[..4], b"PAR1", "{} missing PAR1", p.display());
    }
}

#[test]
fn cluster_with_manifest_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_archive_with_vectors(cwd);

    let (ok, _, err) = run(
        cwd,
        &["cluster", "corpus.zip", "--k", "2", "--seed", "1", "--with-manifest", "-q"],
    );
    assert!(ok, "cluster --with-manifest: {err}");

    let (ok, stdout, err) = run(cwd, &["ls", "corpus.zip"]);
    assert!(ok, "ls: {err}");
    for name in [
        ".tzip/cluster.v1.chunks.parquet",
        ".tzip/cluster.v1.entries.parquet",
        ".tzip/cluster.v1.clusters.parquet",
    ] {
        assert!(stdout.contains(name), "{name} missing from archive: {stdout}");
    }
}

#[test]
fn cluster_k_too_large_bails() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    setup_archive_with_vectors(cwd);

    let (ok, _, err) = run(
        cwd,
        &["cluster", "corpus.zip", "--k", "999", "-o", ".", "-q"],
    );
    assert!(!ok, "expected k > n to bail");
    assert!(err.contains("exceeds") || err.contains("k"), "bail message: {err}");
}
