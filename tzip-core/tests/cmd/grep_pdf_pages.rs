//! #182 phase 2 follow-up end-to-end: `tzip grep` consults the
//! `.tzip/pdf-pages.v1` sidecar for `.pdf` entries and emits
//! `page N` tagged hits instead of line-scanning raw PDF bytes.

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
fn grep_pdf_with_sidecar_emits_page_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(
        corpus.join("paper.pdf"),
        build_pdf("salamander diaspora", "turpentine quartile"),
    )
    .unwrap();
    // Plain text so the non-PDF path also runs.
    fs::write(corpus.join("notes.txt"), b"nothing interesting here\n").unwrap();

    run(
        tmp.path(),
        &[
            "create",
            "a.zip",
            "corpus",
            "-m",
            "store",
            "--pdf-fulltext",
            "-q",
        ],
    );

    // Page 2 of paper.pdf has `turpentine`; sidecar + grep should
    // emit a `page 2` tag.
    let out = run(tmp.path(), &["grep", "turpentine", "a.zip"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(":page 2:"),
        "expected `page 2` tag in grep output; got {stdout:?}",
    );
    assert!(
        stdout.contains("paper.pdf"),
        "expected paper.pdf in grep output; got {stdout:?}",
    );

    // Same via JSON output: the record must carry a `"page":2`
    // field alongside the regular fields.
    let out = run(tmp.path(), &["grep", "--json", "turpentine", "a.zip"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"page\":2"),
        "expected `page:2` in JSON output; got {stdout:?}",
    );
}

#[test]
fn grep_pdf_without_sidecar_falls_back_to_line_scan() {
    // Without --pdf-fulltext, there's no sidecar → PDF entries go
    // through the normal line scanner. The test here just verifies
    // the page-aware branch doesn't fire (no `page N` tag) and the
    // grep still exits 0.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(
        corpus.join("paper.pdf"),
        build_pdf("molybdenum rotisserie", "escalator bifurcate"),
    )
    .unwrap();

    run(tmp.path(), &["create", "a.zip", "corpus", "-m", "store", "-q"]);
    let out = run(tmp.path(), &["grep", "molybdenum", "a.zip"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    // No `page N` tag in the fallback path. (The regex also won't
    // find the term in raw PDF bytes, but that's expected — the key
    // assertion is the page-aware branch is off without a sidecar.)
    assert!(
        !stdout.contains(":page "),
        "unexpected `page` tag without sidecar; got {stdout:?}",
    );
}

/// Sidecar-driven page pruning (#182 follow-up): when the query is
/// a plain literal, grep skips pages the sidecar says don't contain
/// it — even for a PDF that DOES contain the literal on some
/// pages. Correctness check: the remaining hits are still accurate.
#[test]
fn grep_pdf_prunes_pages_absent_from_sidecar() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    // 2 pages: only page 1 mentions `salamander`, only page 2 the
    // other noun. The sidecar lets grep prune page 2 for a
    // salamander query (and vice versa for turpentine).
    fs::write(
        corpus.join("paper.pdf"),
        build_pdf("salamander alpha", "turpentine beta"),
    )
    .unwrap();
    run(
        tmp.path(),
        &[
            "create", "a.zip", "corpus", "-m", "store",
            "--pdf-fulltext", "-q",
        ],
    );

    // Hit should only mention `page 1` for salamander.
    let out = run(tmp.path(), &["grep", "salamander", "a.zip"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(":page 1:"),
        "expected page 1 hit; got {stdout:?}");
    assert!(!stdout.contains(":page 2:"),
        "pruning should drop page 2; got {stdout:?}");

    // And mirror: only `page 2` for turpentine.
    let out = run(tmp.path(), &["grep", "turpentine", "a.zip"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(":page 2:"),
        "expected page 2 hit; got {stdout:?}");
    assert!(!stdout.contains(":page 1:"),
        "pruning should drop page 1; got {stdout:?}");
}

/// When the literal doesn't appear in the sidecar at ALL, grep must
/// not scan ANY page — the body fetch + lopdf extraction is skipped
/// entirely. We assert the exit is clean and stdout empty.
#[test]
fn grep_pdf_skips_entry_when_literal_absent_from_sidecar() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(
        corpus.join("paper.pdf"),
        build_pdf("salamander alpha", "turpentine beta"),
    )
    .unwrap();
    run(
        tmp.path(),
        &[
            "create", "a.zip", "corpus", "-m", "store",
            "--pdf-fulltext", "-q",
        ],
    );
    let out = run(tmp.path(), &["grep", "notpresenthere", "a.zip"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "sidecar-absent literal should produce no hits; got {:?}",
        String::from_utf8_lossy(&out.stdout),
    );
}
