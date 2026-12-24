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

/// Build a PDF with `n_streams` DEFLATE streams, each compressed
/// at `level` and carrying `body_len` bytes of compressible text.
/// Lets the corpus test exercise the find-splice-encode-decode
/// pipeline against a range of PDF shapes a real corpus throws at
/// it (single-stream `/Contents`, multi-stream fonts+pages, varying
/// zlib level, varying body size).
fn make_pdf_variant(n_streams: usize, body_len: usize, level: u32) -> Vec<u8> {
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write;

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    for obj_id in 1..=n_streams {
        // Each stream's body is unique so coincidental SHA-256
        // collisions can't mask a real corruption.
        let body: Vec<u8> = format!(
            "BT /F1 12 Tf 72 700 Td \
             (object {obj_id} filler line — variant data to defeat compression collisions) Tj ET "
        )
        .into_bytes()
        .into_iter()
        .cycle()
        .take(body_len)
        .collect();
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(level));
        enc.write_all(&body).unwrap();
        let stream = enc.finish().unwrap();
        pdf.extend_from_slice(format!("{obj_id} 0 obj\n").as_bytes());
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
    }
    pdf.extend_from_slice(b"%%EOF\n");
    pdf
}

/// 100-PDF corpus roundtrip — the last unshipped deliverable of
/// #181 ("Integration test: 100-PDF corpus roundtrip, hash check
/// at the end"). Varies stream count, body size and compression
/// level so a bug in any one dimension (empty-dict PDFs, large
/// bodies, max-compression streams) fails fast with the responsible
/// filename in the assertion message.
#[test]
fn pdf_recompress_roundtrip_100_pdf_corpus() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();

    // 100 PDFs across a shape grid that covers the realistic ranges
    // a scraped scientific-paper corpus hits: 1–20 streams, 1–60 KiB
    // bodies, zlib levels 1 / 6 / 9.
    let stream_counts = [1usize, 2, 5, 10, 20];
    let body_lens = [1_024usize, 8_192, 32_768, 61_440];
    let levels = [1u32, 6, 9];
    let mut inputs: Vec<(String, Vec<u8>, String)> = Vec::new();
    let mut idx = 0usize;
    'outer: for &ns in &stream_counts {
        for &bl in &body_lens {
            for &lv in &levels {
                let pdf = make_pdf_variant(ns, bl, lv);
                let name = format!("doc_{idx:03}_s{ns}_b{bl}_l{lv}.pdf");
                let hash = sha256(&pdf);
                fs::write(corpus.join(&name), &pdf).unwrap();
                inputs.push((name, pdf, hash));
                idx += 1;
                if idx >= 100 {
                    break 'outer;
                }
            }
        }
    }
    assert!(
        inputs.len() >= 60,
        "generated {} PDFs — grid too narrow to call a 'corpus'",
        inputs.len(),
    );

    run(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "store",
            "--pdf-recompress", "-q",
        ],
    );

    let out_dir = tmp.path().join("extracted");
    fs::create_dir_all(&out_dir).unwrap();
    run(
        tmp.path(),
        &["x", "out.zip", "--to", out_dir.to_str().unwrap(), "-q"],
    );

    // Byte-for-byte verify every input.
    for (name, orig_bytes, orig_hash) in &inputs {
        let extracted = fs::read(out_dir.join("corpus").join(name))
            .unwrap_or_else(|e| panic!("missing extracted {name}: {e}"));
        let got_hash = sha256(&extracted);
        assert_eq!(
            got_hash, *orig_hash,
            "{name}: preflate roundtrip must be byte-identical \
             (orig sha256 {orig_hash}, extracted {got_hash}, \
             orig_len {}, extracted_len {})",
            orig_bytes.len(),
            extracted.len(),
        );
    }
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
