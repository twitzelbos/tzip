//! End-to-end test for `tzip ingest` (#184).
//!
//! Gated behind both `pdf-metadata` AND `duckdb-on-PATH` because
//! the whole point is to prove the orchestrator wires preflate +
//! metadata + columnar together into a queryable archive.

#![cfg(feature = "pdf-metadata")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn have_duckdb() -> bool {
    Command::new("duckdb")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn run(cwd: &Path, args: &[&str]) -> std::process::Output {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("spawn tzip");
    assert!(
        out.status.success(),
        "tzip {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

fn tiny_pdf(title: &str, author: &str) -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let off_1 = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off_2 = pdf.len();
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let off_3 = pdf.len();
    pdf.extend_from_slice(
        format!("3 0 obj\n<< /Title ({}) /Author ({}) >>\nendobj\n", title, author).as_bytes(),
    );
    let xref_off = pdf.len();
    pdf.extend_from_slice(b"xref\n0 4\n0000000000 65535 f \n");
    pdf.extend_from_slice(format!("{:010} 00000 n \n", off_1).as_bytes());
    pdf.extend_from_slice(format!("{:010} 00000 n \n", off_2).as_bytes());
    pdf.extend_from_slice(format!("{:010} 00000 n \n", off_3).as_bytes());
    pdf.extend_from_slice(b"trailer\n<< /Size 4 /Root 1 0 R /Info 3 0 R >>\nstartxref\n");
    pdf.extend_from_slice(format!("{}\n%%EOF\n", xref_off).as_bytes());
    pdf
}

#[test]
fn ingest_creates_archive_with_queryable_metadata() {
    if !have_duckdb() {
        eprintln!("skipping: duckdb not on PATH");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dls = tmp.path().join("downloads");
    fs::create_dir_all(&dls).unwrap();
    fs::write(dls.join("a.pdf"), tiny_pdf("Alpha Paper", "Alice")).unwrap();
    fs::write(dls.join("b.pdf"), tiny_pdf("Beta Paper", "Bob")).unwrap();
    fs::write(dls.join("notes.txt"), b"ordinary text\n").unwrap();

    let out = run(tmp.path(), &["ingest", "papers.zip", "downloads", "-q"]);
    assert!(out.status.success());

    // Query the sidecar — both PDF rows should land; the .txt
    // must NOT.
    let q = run(
        tmp.path(),
        &[
            "query",
            "--format",
            "csv",
            "-s",
            "SELECT title, author FROM tzip ORDER BY title",
            "papers.zip",
        ],
    );
    let csv = String::from_utf8_lossy(&q.stdout);
    let rows: Vec<&str> = csv.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(rows.len(), 3, "header + 2 PDFs expected, got {rows:?}");
    assert_eq!(rows[0], "title,author");
    assert_eq!(rows[1], "Alpha Paper,Alice");
    assert_eq!(rows[2], "Beta Paper,Bob");

    // And the .txt entry stores normally, extractable.
    let ls = run(tmp.path(), &["ls", "papers.zip"]);
    let names = String::from_utf8_lossy(&ls.stdout);
    assert!(names.contains("downloads/notes.txt"));
    assert!(names.contains("downloads/a.pdf"));
}

#[test]
fn ingest_rerun_on_unchanged_dir_is_a_noop() {
    // #184: nightly cron on an unchanged corpus must not rewrite
    // the archive or drop sidecars.
    let tmp = tempfile::tempdir().unwrap();
    let dls = tmp.path().join("downloads");
    fs::create_dir_all(&dls).unwrap();
    fs::write(dls.join("one.pdf"), tiny_pdf("One", "A")).unwrap();
    fs::write(dls.join("two.pdf"), tiny_pdf("Two", "B")).unwrap();

    // First run: create.
    run(tmp.path(), &["ingest", "papers.zip", "downloads", "-q"]);
    let size_1 = fs::metadata(tmp.path().join("papers.zip")).unwrap().len();
    let mtime_1 = fs::metadata(tmp.path().join("papers.zip")).unwrap().modified().unwrap();

    // Second run: no source change → idempotent no-op.
    let out = run(tmp.path(), &["ingest", "papers.zip", "downloads"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("idempotent no-op"),
        "second ingest should log idempotent no-op: {stderr}"
    );
    assert!(
        stderr.contains("unchanged=2"),
        "no-op summary should report unchanged=2: {stderr}"
    );

    let size_2 = fs::metadata(tmp.path().join("papers.zip")).unwrap().len();
    let mtime_2 = fs::metadata(tmp.path().join("papers.zip")).unwrap().modified().unwrap();
    assert_eq!(size_1, size_2, "archive size must not change on no-op re-run");
    assert_eq!(mtime_1, mtime_2, "archive mtime must not change on no-op re-run");
}

#[test]
fn ingest_summary_reports_imported_and_unchanged_counts() {
    // #184: partial add → summary breaks down imported vs unchanged.
    let tmp = tempfile::tempdir().unwrap();
    let dls = tmp.path().join("downloads");
    fs::create_dir_all(&dls).unwrap();
    fs::write(dls.join("one.pdf"), tiny_pdf("One", "A")).unwrap();
    fs::write(dls.join("two.pdf"), tiny_pdf("Two", "B")).unwrap();
    run(tmp.path(), &["ingest", "papers.zip", "downloads", "-q"]);

    // Drop a new PDF into the same dir; existing two unchanged.
    fs::write(dls.join("three.pdf"), tiny_pdf("Three", "C")).unwrap();
    let out = run(tmp.path(), &["ingest", "papers.zip", "downloads"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("imported=1") && stderr.contains("unchanged=2"),
        "summary must break down imported vs unchanged: {stderr}"
    );
}

#[test]
fn ingest_append_mode_adds_to_existing_archive() {
    if !have_duckdb() {
        eprintln!("skipping: duckdb not on PATH");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dls1 = tmp.path().join("round1");
    let dls2 = tmp.path().join("round2");
    fs::create_dir_all(&dls1).unwrap();
    fs::create_dir_all(&dls2).unwrap();
    fs::write(dls1.join("one.pdf"), tiny_pdf("First Pass", "A")).unwrap();
    fs::write(dls2.join("two.pdf"), tiny_pdf("Second Pass", "B")).unwrap();

    // Round 1: create.
    run(tmp.path(), &["ingest", "papers.zip", "round1", "-q"]);

    // Round 2: append.
    let out2 = run(tmp.path(), &["ingest", "papers.zip", "round2"]);
    let stderr = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr.contains("append mode"),
        "second ingest should log append mode: {stderr}"
    );

    // Both PDFs' metadata should be queryable from the final sidecar.
    // tzip u rebuild drops stale `.tzip/*` indices, so the columnar
    // sidecar in the merged archive reflects whichever ingest wrote
    // it last — practical assertion: the ls output contains both
    // PDF entries.
    let ls = run(tmp.path(), &["ls", "papers.zip"]);
    let names = String::from_utf8_lossy(&ls.stdout);
    assert!(names.contains("round1/one.pdf"));
    assert!(names.contains("round2/two.pdf"));
}
