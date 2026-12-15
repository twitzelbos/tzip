//! #182 phase 2 end-to-end: `tzip create --pdf-fulltext` produces a
//! `.tzip/pdf-pages.v1` sidecar that `tzip pdf-search` can read
//! back and the search reports the correct `file.pdf\tpage N` hits.

#![cfg(feature = "pdf-metadata")]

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

// Minimal 2-page PDF with distinct page-level text so lopdf's
// extract_text round-trips to the tokens we check for. Built with
// lopdf's own Document builder; the `pdf-metadata` feature pulls in
// lopdf, so this test can depend on it.
fn build_pdf(page_a: &str, page_b: &str) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::dictionary;
    use lopdf::{Document, Object, Stream};

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });

    let make_page = |doc: &mut Document, text: &str| -> lopdf::ObjectId {
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal(text.to_string())]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id =
            doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        })
    };
    let a = make_page(&mut doc, page_a);
    let b = make_page(&mut doc, page_b);
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![a.into(), b.into()],
        "Count" => 2,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut buf = Vec::new();
    doc.save_to(&mut buf).unwrap();
    buf
}

#[test]
fn pdf_search_reports_correct_page() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();

    // Two PDFs. Each has a word unique to one page so the search
    // result pins down both the entry AND the page.
    fs::write(
        corpus.join("alpha.pdf"),
        build_pdf("salamander diaspora", "turpentine quartile"),
    )
    .unwrap();
    fs::write(
        corpus.join("beta.pdf"),
        build_pdf("molybdenum rotisserie", "escalator bifurcate"),
    )
    .unwrap();
    // A non-PDF: must not appear in the index.
    fs::write(corpus.join("notes.txt"), b"salamander lives here too\n").unwrap();

    // Build with --pdf-fulltext.
    run(
        tmp.path(),
        &[
            "create",
            "archive.zip",
            "corpus",
            "-m",
            "store",
            "--pdf-fulltext",
            "-q",
        ],
    );

    // Query a term from page 2 of alpha.pdf.
    let out = run(
        tmp.path(),
        &["pdf-search", "turpentine", "archive.zip"],
    );
    let hits = String::from_utf8_lossy(&out.stdout);
    assert!(
        hits.contains("corpus/alpha.pdf\tpage 2"),
        "expected alpha.pdf page 2 hit; got stdout={hits:?}",
    );
    assert!(
        !hits.contains("beta.pdf"),
        "turpentine should not hit beta.pdf; got stdout={hits:?}",
    );

    // Query a term from page 1 of beta.pdf.
    let out = run(
        tmp.path(),
        &["pdf-search", "molybdenum", "archive.zip"],
    );
    let hits = String::from_utf8_lossy(&out.stdout);
    assert!(
        hits.contains("corpus/beta.pdf\tpage 1"),
        "expected beta.pdf page 1 hit; got stdout={hits:?}",
    );

    // Query a term present in a non-PDF: the PDF index must not
    // report it (it indexes only PDFs).
    let out = run(
        tmp.path(),
        &["pdf-search", "lives", "archive.zip"],
    );
    let hits = String::from_utf8_lossy(&out.stdout);
    assert!(
        hits.trim().is_empty(),
        "pdf-search of a non-PDF term should return no hits; got {hits:?}",
    );
}

#[test]
fn pdf_search_without_sidecar_is_graceful() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(corpus.join("a.txt"), b"nothing here\n").unwrap();

    // Build WITHOUT --pdf-fulltext: no sidecar should land.
    run(
        tmp.path(),
        &["create", "archive.zip", "corpus", "-m", "store", "-q"],
    );

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["pdf-search", "anything", "archive.zip"])
        .output()
        .expect("spawn tzip");
    // Succeeds (empty stdout) but prints a hint to stderr. Non-zero
    // exit on "no sidecar" would be a UX bug.
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("pdf-pages.v1"),
        "stderr should mention the missing sidecar; got {err:?}",
    );
}

// ── #182 follow-up: update-mode pdf-fulltext ─────────────────────────────

/// `tzip u --pdf-fulltext`: appending a PDF to an archive that
/// already carries a `.tzip/pdf-pages.v1` sidecar produces a new
/// `.tzip/pdf-pages.v1.segN` that covers the newly-added PDF. The
/// base sidecar stays intact; `tzip pdf-search` now returns hits
/// for terms on BOTH the original AND the newly-added PDF.
#[test]
fn update_pdf_fulltext_appends_segment() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(
        corpus.join("alpha.pdf"),
        build_pdf("salamander diaspora", "turpentine quartile"),
    )
    .unwrap();
    // Initial archive carries the base `.tzip/pdf-pages.v1` sidecar.
    run(
        tmp.path(),
        &[
            "create", "a.zip", "corpus", "-m", "store",
            "--pdf-fulltext", "-q",
        ],
    );

    // Append a second PDF with per-page indexing on.
    fs::write(
        tmp.path().join("beta.pdf"),
        build_pdf("molybdenum rotisserie", "escalator bifurcate"),
    )
    .unwrap();
    // Append mode (no --atomic): parent sidecar stays untouched,
    // new entry gets its own `.tzip/pdf-pages.v1.seg1`.
    run(
        tmp.path(),
        &[
            "u", "a.zip", "beta.pdf",
            "-m", "store",
            "--pdf-fulltext", "-q",
        ],
    );

    // The appended PDF is searchable via the sidecar.
    let out = run(
        tmp.path(),
        &["pdf-search", "molybdenum", "a.zip"],
    );
    let hits = String::from_utf8_lossy(&out.stdout);
    assert!(
        hits.contains("beta.pdf\tpage 1"),
        "expected beta.pdf page 1 hit after update; got stdout={hits:?}",
    );

    // Original PDF still searchable from the base sidecar.
    let out = run(
        tmp.path(),
        &["pdf-search", "turpentine", "a.zip"],
    );
    let hits = String::from_utf8_lossy(&out.stdout);
    assert!(
        hits.contains("corpus/alpha.pdf\tpage 2"),
        "expected alpha.pdf page 2 hit via base sidecar; got stdout={hits:?}",
    );
}
