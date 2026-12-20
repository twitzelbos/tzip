//! End-to-end integration test for #181 phase 2b2: `tzip create
//! --pdf-recompress` + `tzip x` must roundtrip a PDF byte-identical.
//!
//! Only compiled with `--features pdf-preflate`; the entry method
//! 65533 is tzip-native and the reader needs preflate-rs linked to
//! reverse it.

#![cfg(feature = "pdf-preflate")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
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

/// Build a synthetic PDF with one real DEFLATE stream containing
/// ~40 KiB of compressible text. Reflects the shape of a real
/// PDF's `/Contents` stream well enough to exercise the full
/// find → decompose → store → extract → reconstruct pipeline.
fn make_synthetic_pdf() -> Vec<u8> {
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    // ~40 KiB of PDF-ish text content. The payload matters only
    // insofar as it compresses well under DEFLATE AND the preflate
    // round-trip stays byte-identical.
    let body: Vec<u8> =
        b"BT /F1 12 Tf 72 700 Td (The quick brown fox jumps over the lazy dog) Tj ET "
            .repeat(500);
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&body).unwrap();
    let stream = enc.finish().unwrap();

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    pdf.extend_from_slice(b"1 0 obj\n");
    pdf.extend_from_slice(
        format!(
            "<< /Length {} /Filter /FlateDecode >>\n",
            stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(b"stream\n");
    pdf.extend_from_slice(&stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(b"%%EOF\n");
    pdf
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write as _;
        write!(s, "{b:02x}").unwrap();
        s
    })
}

#[test]
fn pdf_recompress_roundtrip_sha256_equal() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();

    let pdf = make_synthetic_pdf();
    let input_hash = sha256(&pdf);
    fs::write(corpus.join("doc.pdf"), &pdf).unwrap();

    // `-m store` so the non-pdf fallback stores verbatim; the PDF
    // itself still routes through the preflate pipeline because of
    // `--pdf-recompress` + the `.pdf` suffix.
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "store",
            "--pdf-recompress",
            "-q",
        ],
    );

    // ls should surface the tzip-pdf method so operators can see
    // which entries went through the pipeline.
    let listing = run(tmp.path(), &["ls", "out.zip"]);
    let listing_text = String::from_utf8_lossy(&listing.stdout);
    assert!(
        listing_text.contains("tzip-pdf"),
        "expected `tzip-pdf` method label in ls output:\n{listing_text}"
    );

    // Extract.
    let out_dir = tmp.path().join("extracted");
    fs::create_dir_all(&out_dir).unwrap();
    run(
        tmp.path(),
        &["x", "out.zip", "--to", out_dir.to_str().unwrap(), "-q"],
    );

    // Byte-for-byte equality via SHA-256.
    let extracted = fs::read(out_dir.join("corpus/doc.pdf")).unwrap();
    let out_hash = sha256(&extracted);
    assert_eq!(
        out_hash, input_hash,
        "preflate roundtrip must produce byte-identical PDF \
         (input sha256 {input_hash}, extracted {out_hash})"
    );
    assert_eq!(extracted.len(), pdf.len(), "lengths must match too");
    assert_eq!(extracted, pdf);
}

/// `tzip cat` on a preflate-recompressed PDF must reconstruct it
/// too (not just `tzip x`). Both go through
/// `stream_entry_source_to`; the test guards that invariant
/// against regressions in reader-path refactors.
#[test]
fn tzip_cat_reconstructs_preflated_pdf() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();

    let pdf = make_synthetic_pdf();
    let want = sha256(&pdf);
    fs::write(corpus.join("doc.pdf"), &pdf).unwrap();
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "store",
            "--pdf-recompress",
            "-q",
        ],
    );

    let cat = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["cat", "out.zip", "corpus/doc.pdf"])
        .output()
        .expect("spawn tzip cat");
    assert!(cat.status.success(), "tzip cat failed: {}",
        String::from_utf8_lossy(&cat.stderr));
    let got = sha256(&cat.stdout);
    assert_eq!(got, want, "tzip cat must reconstruct byte-identical PDF");
}
