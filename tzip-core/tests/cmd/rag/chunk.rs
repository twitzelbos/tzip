//! `tzip chunk` end-to-end:
//!   * basic text chunking → JSONL on stdout
//!   * `--with-manifest` round-trips a `.tzip/chunks.v1.jsonl` into
//!     the archive and leaves it readable via `tzip cat`
//!   * two back-to-back runs produce byte-identical chunk records
//!     (determinism) — only the header's `produced_at` differs

#![cfg(feature = "rag")]

use serde_json::Value;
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

fn parse_jsonl(s: &str) -> Vec<Value> {
    s.lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSONL line"))
        .collect()
}

/// Build a tiny archive with a single text entry and chunk it.
#[test]
fn chunk_basic_emits_jsonl_with_bytes_and_line_ranges() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(
        cwd.join("doc.txt"),
        b"line one\nline two\nline three\nline four\n",
    )
    .unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt"]);
    assert!(ok, "tzip create failed: {err}");

    let (ok, stdout, err) = run(cwd, &["chunk", "arch.zip", "--chunk-size", "20", "--chunk-overlap", "4"]);
    assert!(ok, "tzip chunk failed: {err}");

    let lines = parse_jsonl(&stdout);
    assert!(lines.len() >= 2, "expected header + >=1 chunk, got {}", lines.len());

    // Header has the ca: ref and args block.
    let header = &lines[0];
    assert_eq!(header["schema"], "tzip-chunks");
    assert_eq!(header["version"], "v1");
    assert!(header["archive_ref"].as_str().unwrap().starts_with("ca:"));

    // At least one chunk has a bytes range + line range.
    let chunk = &lines[1];
    assert_eq!(chunk["entry"], "doc.txt");
    assert!(chunk["source"].as_str().unwrap().starts_with("tzip://ca:"));
    assert!(chunk["bytes"].is_array());
    assert!(chunk["line"].is_array());
    let text = chunk["text"].as_str().unwrap();
    assert!(text.starts_with("line one"), "unexpected chunk text {text:?}");
}

/// `--with-manifest` must inject `.tzip/chunks.v1.jsonl` at the
/// archive root (not under a staging tempdir basename).
#[test]
fn chunk_with_manifest_injects_sidecar_at_archive_root() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), b"content for a").unwrap();
    fs::write(cwd.join("b.txt"), b"content for b").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "a.txt", "b.txt"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--with-manifest", "--quiet"]);
    assert!(ok, "chunk --with-manifest: {err}");

    // Archive now carries .tzip/chunks.v1.jsonl at the ROOT.
    let (ok, ls_out, err) = run(cwd, &["ls", "arch.zip"]);
    assert!(ok, "ls: {err}");
    assert!(
        ls_out.lines().any(|l| l.contains(".tzip/chunks.v1.jsonl")),
        "sidecar not at root: {ls_out}"
    );
    // And NOT nested under a tmp-prefix.
    assert!(
        !ls_out.lines().any(|l| l.contains(".tmp") && l.contains("chunks.v1.jsonl")),
        "sidecar landed under tmp-prefix: {ls_out}"
    );

    // Cat it back and verify it's valid JSONL with a header + chunks.
    let (ok, cat_out, err) = run(cwd, &["cat", "arch.zip", ".tzip/chunks.v1.jsonl"]);
    assert!(ok, "cat sidecar: {err}");
    let lines = parse_jsonl(&cat_out);
    assert!(lines.len() >= 3, "expected header + >=2 chunks (one per entry)");
    assert_eq!(lines[0]["schema"], "tzip-chunks");
}

/// Two back-to-back `tzip chunk` runs on an unchanged archive must
/// produce byte-identical chunk lines — only the header's
/// produced_at timestamp differs.
#[test]
fn chunk_is_deterministic_across_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), b"deterministic content block\n".repeat(20)).unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt"]);
    assert!(ok, "create: {err}");

    let (ok, out_a, err_a) =
        run(cwd, &["chunk", "arch.zip", "--chunk-size", "64", "--chunk-overlap", "8"]);
    assert!(ok, "chunk A: {err_a}");
    let (ok, out_b, err_b) =
        run(cwd, &["chunk", "arch.zip", "--chunk-size", "64", "--chunk-overlap", "8"]);
    assert!(ok, "chunk B: {err_b}");

    let lines_a = parse_jsonl(&out_a);
    let lines_b = parse_jsonl(&out_b);
    assert_eq!(lines_a.len(), lines_b.len());

    // All chunk lines (index 1..) must be byte-identical.
    for (i, (a, b)) in lines_a.iter().zip(lines_b.iter()).enumerate().skip(1) {
        assert_eq!(
            a, b,
            "chunk line {i} differs between runs:\n  run A: {a}\n  run B: {b}"
        );
    }

    // The header's produced_at MUST have moved forward (or stayed
    // equal — both are fine; the invariant is per-chunk determinism).
    assert_eq!(lines_a[0]["schema"], lines_b[0]["schema"]);
    assert_eq!(lines_a[0]["archive_ref"], lines_b[0]["archive_ref"]);
}

/// `tzip chunk --with-manifest --incremental` on an archive whose
/// chunks haven't changed should report added=0, removed=0,
/// unchanged=N in the header's `incremental_delta` block.
#[test]
fn chunk_incremental_noop_reports_zero_delta() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("a.txt"), b"content of a that gets chunked\n").unwrap();
    fs::write(cwd.join("b.txt"), b"content of b for incremental test\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "a.txt", "b.txt", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "chunk 1: {err}");

    // Re-run with --incremental against the unchanged archive.
    let (ok, _stdout, err) = run(
        cwd,
        &["chunk", "arch.zip", "--with-manifest", "--incremental"],
    );
    assert!(ok, "chunk --incremental: {err}");
    assert!(
        err.contains("added=0 removed=0"),
        "stderr missing zero-delta diagnostic: {err}"
    );

    // Cat the updated sidecar and verify the header carries an
    // `incremental_delta` block with zero counts.
    let (ok, cat_out, err) = run(cwd, &["cat", "arch.zip", ".tzip/chunks.v1.jsonl"]);
    assert!(ok, "cat sidecar: {err}");
    let lines = parse_jsonl(&cat_out);
    let header = &lines[0];
    let delta = &header["incremental_delta"];
    assert!(!delta.is_null(), "header missing incremental_delta: {header}");
    assert_eq!(delta["added"], 0);
    assert_eq!(delta["removed"], 0);
    assert!(delta["unchanged"].as_u64().unwrap() >= 2);
}

/// `tzip chunk --incremental` after an entry has been added to the
/// archive should report that entry's chunk as newly added while
/// pre-existing entries stay in `unchanged`.
///
/// NOTE: `tzip u --delete` rewalks the cwd and strips any archive
/// entry whose name isn't present on disk, which includes `.tzip/`
/// sidecars — so the removal flank of the delta can't be tested
/// through the `tzip u` CLI without workaround. The `removed`
/// bucket is independently covered by the chunk-set diff unit tests
/// in `tzip-rag::incremental`.
#[test]
fn chunk_incremental_detects_added_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("keep.txt"), b"this file stays identical across runs\n").unwrap();
    fs::write(cwd.join("other.txt"), b"another file that also stays unchanged\n").unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "keep.txt", "other.txt", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--with-manifest", "-q"]);
    assert!(ok, "chunk baseline: {err}");

    // Add a new entry via `tzip u`; this preserves the sidecar.
    fs::write(cwd.join("add.txt"), b"brand new chunk that wasn't in prior run\n").unwrap();
    let (ok, _, err) = run(cwd, &["u", "arch.zip", "add.txt", "-q"]);
    assert!(ok, "tzip u add: {err}");

    let (ok, _stdout, err) = run(
        cwd,
        &["chunk", "arch.zip", "--with-manifest", "--incremental"],
    );
    assert!(ok, "chunk --incremental: {err}");
    assert!(
        err.contains("added=1") && err.contains("unchanged="),
        "stderr missing expected delta: {err}"
    );

    let (ok, cat_out, err) = run(cwd, &["cat", "arch.zip", ".tzip/chunks.v1.jsonl"]);
    assert!(ok, "cat sidecar: {err}");
    let lines = parse_jsonl(&cat_out);
    let delta = &lines[0]["incremental_delta"];
    assert!(!delta.is_null(), "no incremental_delta: {}", lines[0]);
    assert_eq!(delta["added"].as_u64().unwrap(), 1, "added mismatch: {delta}");
    assert!(
        delta["unchanged"].as_u64().unwrap() >= 2,
        "expected unchanged>=2, got {delta}"
    );
    assert_eq!(delta["removed"].as_u64().unwrap(), 0, "removed should be 0: {delta}");
}

/// Build a tiny single-page PDF with real text via lopdf. Shared by
/// the pdf-skip tests below; mirrors `pdf_fulltext::tests::two_page_pdf`
/// so these tests don't depend on a third-party PDF toolchain.
fn tiny_pdf_with_text(text: &str) -> Vec<u8> {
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
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![100.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal(text.to_string())]),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        content.encode().unwrap(),
    ));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![page_id.into()],
        "Count" => 1,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut buf: Vec<u8> = Vec::new();
    doc.save_to(&mut buf).unwrap();
    buf
}

/// A PDF whose text is extractable produces real-text chunks (not the
/// raw FlateDecode / xref bytes that the pre-#296 fallback emitted).
#[test]
fn chunk_pdf_extracts_real_text_not_container_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("paper.pdf"), tiny_pdf_with_text("ribosome biogenesis review")).unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "paper.pdf", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, stdout, err) = run(cwd, &["chunk", "arch.zip", "-q"]);
    assert!(ok, "chunk: {err}");

    let lines = parse_jsonl(&stdout);
    assert!(lines.len() >= 2, "expected header + >=1 chunk, got {}", lines.len());
    let chunk = &lines[1];
    let text = chunk["text"].as_str().unwrap();
    assert!(
        text.contains("ribosome"),
        "PDF text not extracted — got container bytes instead: {text:?}"
    );
    // Guard against the old fallback regressing: raw PDF container
    // always starts with `%PDF-` or contains FlateDecode markers.
    assert!(
        !text.contains("%PDF-") && !text.contains("FlateDecode"),
        "chunk text looks like raw PDF container bytes: {text:?}"
    );
}

/// A PDF with no extractable text (image-only / malformed streams)
/// is skipped with a stderr warning. The resulting JSONL has no
/// chunks for that entry — rather than polluting with raw bytes.
#[test]
fn chunk_pdf_with_no_text_is_skipped_with_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    // A "PDF" header with no page content stream — lopdf parses it
    // but extract_pages returns an empty list.
    fs::write(cwd.join("blank.pdf"), b"%PDF-1.4\n%garbage not a real pdf\n").unwrap();
    // Plus a real PDF so we can confirm only the blank one is skipped.
    fs::write(cwd.join("real.pdf"), tiny_pdf_with_text("real paper content here")).unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "blank.pdf", "real.pdf", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, stdout, err) = run(cwd, &["chunk", "arch.zip"]);
    assert!(ok, "chunk: {err}");

    assert!(
        err.contains("no extractable text in") && err.contains("blank.pdf"),
        "expected skip warning for blank.pdf, got stderr: {err}"
    );
    assert!(
        err.contains("skipped 1 PDFs"),
        "expected summary line to mention 1 skip, got: {err}"
    );

    // Only real.pdf should have chunks in the JSONL.
    let lines = parse_jsonl(&stdout);
    let entries: std::collections::HashSet<&str> = lines
        .iter()
        .skip(1)
        .map(|v| v["entry"].as_str().unwrap())
        .collect();
    assert!(entries.contains("real.pdf"), "real.pdf missing from chunks: {entries:?}");
    assert!(!entries.contains("blank.pdf"), "blank.pdf should have been skipped: {entries:?}");
}

/// `tzip chunk --signer <key>` on an unsigned archive must bail —
/// otherwise a user who thinks they've asked for authenticity gets
/// silent pass-through. Mirrors `tzip resolve`'s contract. #302.
#[test]
fn chunk_signer_flag_bails_on_unsigned_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), b"hello world\n").unwrap();
    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt", "-q"]);
    assert!(ok, "create: {err}");

    // Signer path doesn't need to exist — the sig sentinel is missing,
    // so the verifier short-circuits before loading the key.
    let (ok, _, err) = run(cwd, &["chunk", "arch.zip", "--signer", "nonexistent.pem", "-q"]);
    assert!(!ok, "expected chunk to fail with --signer on unsigned archive");
    assert!(
        err.contains("--signer") || err.contains("sentinel"),
        "unexpected error: {err}"
    );
}

/// `tzip chunk --incremental` must refuse to merge against a prior
/// sidecar built with different chunking params — otherwise every
/// chunk id rotates and downstream embedders silently re-embed the
/// whole corpus. #303.
#[test]
fn chunk_incremental_refuses_params_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(
        cwd.join("doc.txt"),
        b"one two three four five six seven eight nine ten eleven twelve\n",
    )
    .unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt", "-q"]);
    assert!(ok, "create: {err}");

    // Baseline chunk with chunk-size=20.
    let (ok, _, err) = run(
        cwd,
        &["chunk", "arch.zip", "--with-manifest", "--chunk-size", "20",
          "--chunk-overlap", "4", "-q"],
    );
    assert!(ok, "baseline chunk: {err}");

    // Incremental with chunk-size=40 — different params → every id rotates.
    let (ok, _, err) = run(
        cwd,
        &["chunk", "arch.zip", "--with-manifest", "--incremental",
          "--chunk-size", "40", "--chunk-overlap", "4"],
    );
    assert!(!ok, "expected chunk --incremental to refuse param change");
    assert!(
        err.contains("chunking_params_hash") || err.contains("--force"),
        "unexpected error for params mismatch: {err}"
    );
}

/// `tzip chunk --incremental --force` must accept the params change
/// even though every chunk id rotates. The operator is acknowledging
/// that they expect a full re-encode downstream.
#[test]
fn chunk_incremental_force_accepts_params_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(
        cwd.join("doc.txt"),
        b"one two three four five six seven eight nine ten eleven twelve\n",
    )
    .unwrap();

    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt", "-q"]);
    assert!(ok, "create: {err}");

    let (ok, _, err) = run(
        cwd,
        &["chunk", "arch.zip", "--with-manifest", "--chunk-size", "20",
          "--chunk-overlap", "4", "-q"],
    );
    assert!(ok, "baseline chunk: {err}");

    let (ok, _, err) = run(
        cwd,
        &["chunk", "arch.zip", "--with-manifest", "--incremental", "--force",
          "--chunk-size", "40", "--chunk-overlap", "4", "-q"],
    );
    assert!(ok, "chunk --incremental --force should succeed: {err}");
}

/// `tzip chunk --no-verify` lets the operator opt out explicitly.
/// Covers the escape hatch for exploratory / read-only cases.
#[test]
fn chunk_no_verify_bypasses_signature_check() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    fs::write(cwd.join("doc.txt"), b"hello world\n").unwrap();
    let (ok, _, err) = run(cwd, &["create", "arch.zip", "doc.txt", "-q"]);
    assert!(ok, "create: {err}");

    // Even with --signer set to a bogus path, --no-verify should
    // bypass the sig check entirely.
    let (ok, _, err) = run(
        cwd,
        &["chunk", "arch.zip", "--no-verify", "--signer", "nonexistent.pem", "-q"],
    );
    assert!(ok, "chunk with --no-verify should succeed: {err}");
}
