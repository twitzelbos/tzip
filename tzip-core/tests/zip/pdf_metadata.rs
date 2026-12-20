//! Integration test for #182 phase 2: `tzip create --pdf-metadata
//! --write-columnar --columnar-schema schemas/pdf-paper.json` must
//! produce an archive whose columnar sidecar carries the PDF's
//! /Info dict + page_count + pdf_version as queryable rows.
//!
//! Gated behind both the `pdf-metadata` feature (encoder-side,
//! needed to run the extractor) AND the presence of `duckdb` on
//! PATH (needed for `tzip query` to read the Parquet sidecar).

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

/// Build a minimal PDF with a populated /Info dict + a nonzero
/// page count. Offsets are computed inline so the xref is valid;
/// lopdf refuses malformed xrefs.
fn tiny_pdf(title: &str, author: &str, page_count: u32) -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.7\n");
    let off_1 = pdf.len();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off_2 = pdf.len();
    // Build a Kids array sized to the requested page count — the
    // Count field is what lopdf's get_pages() ultimately totals.
    let kids: Vec<String> = (0..page_count).map(|i| format!("{} 0 R", i + 4)).collect();
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {} >>\nendobj\n",
            kids.join(" "),
            page_count,
        )
        .as_bytes(),
    );
    let off_3 = pdf.len();
    pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Title ({}) /Author ({}) /Creator (tzip test) \
             /CreationDate (D:20260101120000Z) >>\nendobj\n",
            title, author,
        )
        .as_bytes(),
    );
    // Dummy leaf page objects to satisfy the Kids array.
    let mut page_offs = Vec::new();
    for i in 0..page_count {
        page_offs.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
                i + 4
            )
            .as_bytes(),
        );
    }
    let xref_off = pdf.len();
    let n_objs = 3 + page_count;
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", n_objs + 1).as_bytes());
    pdf.extend_from_slice(format!("{:010} 00000 n \n", off_1).as_bytes());
    pdf.extend_from_slice(format!("{:010} 00000 n \n", off_2).as_bytes());
    pdf.extend_from_slice(format!("{:010} 00000 n \n", off_3).as_bytes());
    for off in page_offs {
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{}\n%%EOF\n",
            n_objs + 1,
            xref_off,
        )
        .as_bytes(),
    );
    pdf
}

fn schema_path() -> String {
    // Reuse the shipped schema so we validate what ships to users.
    format!(
        "{}/schemas/pdf-paper.json",
        env!("CARGO_MANIFEST_DIR"),
    )
}

#[test]
fn pdf_metadata_flows_into_columnar_sidecar_queryable_via_duckdb() {
    if !have_duckdb() {
        eprintln!("skipping: duckdb not on PATH");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();

    fs::write(
        corpus.join("paper-a.pdf"),
        tiny_pdf("Zebra Paper", "Alice", 42),
    )
    .unwrap();
    fs::write(
        corpus.join("paper-b.pdf"),
        tiny_pdf("Aardvark Paper", "Bob", 3),
    )
    .unwrap();

    let schema = schema_path();
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "deflate",
            "--pdf-metadata",
            "--write-columnar",
            "--columnar-schema",
            &schema,
            "-q",
        ],
    );

    let listing = run(tmp.path(), &["ls", "out.zip"]);
    let names = String::from_utf8_lossy(&listing.stdout);
    assert!(
        names.contains(".tzip/columnar.v1.parquet"),
        "expected columnar sidecar; got:\n{names}"
    );

    // Query the sidecar: assert both rows land with the right
    // title + author + page_count.
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args([
            "query",
            "--format",
            "csv",
            "-s",
            "SELECT title, author, page_count FROM tzip ORDER BY title",
            "out.zip",
        ])
        .output()
        .expect("spawn tzip query");
    assert!(out.status.success(), "tzip query failed: {}",
        String::from_utf8_lossy(&out.stderr));
    let csv = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = csv.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 3, "header + 2 rows expected, got:\n{csv}");
    assert_eq!(lines[0], "title,author,page_count");
    assert_eq!(lines[1], "Aardvark Paper,Bob,3");
    assert_eq!(lines[2], "Zebra Paper,Alice,42");
}

/// Non-PDF entries in the same corpus must NOT be routed through
/// the PDF-metadata path, even when `--pdf-metadata` is on. They
/// should store normally; the columnar sidecar gets rows only
/// from the PDFs.
#[test]
fn non_pdf_entries_are_skipped_by_pdf_metadata() {
    if !have_duckdb() {
        eprintln!("skipping: duckdb not on PATH");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();

    fs::write(corpus.join("paper.pdf"), tiny_pdf("Only PDF", "Me", 7)).unwrap();
    // A .txt file alongside — must not confuse the metadata path.
    fs::write(corpus.join("notes.txt"), b"ordinary text file\n").unwrap();

    let schema = schema_path();
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "deflate",
            "--pdf-metadata",
            "--write-columnar",
            "--columnar-schema",
            &schema,
            "-q",
        ],
    );

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args([
            "query",
            "--format",
            "csv",
            "-s",
            "SELECT COUNT(*) AS n FROM tzip",
            "out.zip",
        ])
        .output()
        .expect("spawn tzip query");
    assert!(out.status.success(),
        "tzip query failed: {}",
        String::from_utf8_lossy(&out.stderr));
    let csv = String::from_utf8_lossy(&out.stdout);
    // Strip trailing whitespace off each line and match the last
    // non-empty data row.
    let rows: Vec<&str> = csv
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(rows.len(), 2, "expected header + 1 row; got rows: {rows:?}");
    assert_eq!(rows[0], "n");
    assert_eq!(
        rows[1], "1",
        "expected row count = 1 (just the PDF), got rows: {rows:?}"
    );
}
