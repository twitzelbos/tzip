//! #183: content-addressed dedup. `tzip create --content-addressed`
//! writes a single LFH+body for duplicate plaintexts; subsequent
//! entries get CDR records pointing at the shared offset.
//!
//! Verified by: (a) archive byte size is substantially smaller than
//! 2× the body size when two large duplicate files are archived,
//! (b) standard-ZIP extraction still materialises both files with
//! the correct bytes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run_tzip(cwd: &Path, args: &[&str]) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip");
    assert!(
        out.status.success(),
        "tzip failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn extract_with_zip_crate(archive: &Path, out_dir: &Path) {
    let f = fs::File::open(archive).unwrap();
    let mut zf = zip::ZipArchive::new(f).unwrap();
    for i in 0..zf.len() {
        let mut e = zf.by_index(i).unwrap();
        let out_path = out_dir.join(e.name());
        if e.is_dir() {
            fs::create_dir_all(&out_path).unwrap();
            continue;
        }
        if let Some(p) = out_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let mut w = fs::File::create(&out_path).unwrap();
        std::io::copy(&mut e, &mut w).unwrap();
    }
}

// Deterministic-but-poorly-compressible body so dedup savings (not
// compression) dominate the archive-size signal.
fn dup_body() -> Vec<u8> {
    let mut rng = 0x1234_5678_u32;
    let mut out = Vec::with_capacity(256 * 1024);
    for _ in 0..(256 * 1024) {
        rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
        out.push((rng >> 16) as u8);
    }
    out
}

fn make_dup_corpus(root: &Path) -> Vec<u8> {
    fs::create_dir_all(root).unwrap();
    let body = dup_body();
    fs::write(root.join("a.bin"), &body).unwrap();
    fs::write(root.join("b.bin"), &body).unwrap();
    fs::write(root.join("c.bin"), &body).unwrap();
    fs::write(root.join("unique.bin"), b"this one is different\n").unwrap();
    body
}

#[test]
fn content_addressed_dedups_bodies() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    let body = make_dup_corpus(&src);

    // Baseline: without --content-addressed, three copies of the
    // body hit disk.
    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "store", "-q"],
    );
    let plain_size = fs::metadata(tmp.path().join("plain.zip")).unwrap().len();

    // Dedup on: a single body should back all three a/b/c entries.
    run_tzip(
        tmp.path(),
        &[
            "create",
            "dedup.zip",
            "corpus",
            "-m",
            "store",
            "--content-addressed",
            "-q",
        ],
    );
    let dedup_size = fs::metadata(tmp.path().join("dedup.zip")).unwrap().len();

    // Dedup should save at least ~1.5× the body size (we drop 2 of
    // 3 copies, ~512 KB). Leaves plenty of room for CDR overhead
    // without the test going flaky.
    let saved = plain_size.saturating_sub(dedup_size);
    assert!(
        saved as usize >= body.len() + body.len() / 2,
        "expected ≥1.5× body saved; plain={}, dedup={}, saved={}, body={}",
        plain_size,
        dedup_size,
        saved,
        body.len(),
    );

    // Extract with a standard ZIP reader: all three dup entries +
    // the unique one must round-trip bytewise.
    let out = tmp.path().join("extracted");
    fs::create_dir(&out).unwrap();
    extract_with_zip_crate(&tmp.path().join("dedup.zip"), &out);
    for name in ["a.bin", "b.bin", "c.bin"] {
        let got = fs::read(out.join("corpus").join(name)).unwrap();
        assert_eq!(got, body, "{} body mismatch after dedup", name);
    }
    let unique_bytes = fs::read(out.join("corpus").join("unique.bin")).unwrap();
    assert_eq!(unique_bytes, b"this one is different\n");
}

#[test]
fn content_addressed_without_dups_matches_plain_size() {
    // Sanity check: when nothing dedups, the archive isn't any
    // smaller — we should pay no size penalty for flipping the flag
    // on a corpus of unique bodies.
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"alpha\n").unwrap();
    fs::write(src.join("b.txt"), b"beta\n").unwrap();
    fs::write(src.join("c.txt"), b"gamma\n").unwrap();

    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "store", "-q"],
    );
    run_tzip(
        tmp.path(),
        &[
            "create",
            "dedup.zip",
            "corpus",
            "-m",
            "store",
            "--content-addressed",
            "-q",
        ],
    );
    let plain = fs::metadata(tmp.path().join("plain.zip")).unwrap().len();
    let dedup = fs::metadata(tmp.path().join("dedup.zip")).unwrap().len();
    // Dedup archive may be slightly larger (SHA-256 extra fields on
    // every entry) but not drastically so. Allow 1 KB slack.
    assert!(
        dedup <= plain + 1024,
        "dedup={} exceeded plain={} + 1 KB slack",
        dedup,
        plain,
    );
}

// ── #183 follow-up: update-mode dedup ─────────────────────────────────────

/// `tzip u --content-addressed` on an archive created with
/// `--content-addressed`: adding a new entry whose body matches a
/// kept entry (same method) collapses into the existing LFH. All
/// three logical entries extract to the correct bytes.
#[test]
fn update_content_addressed_dedups_new_entry_against_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    let body = make_dup_corpus(&src);
    run_tzip(
        tmp.path(),
        &[
            "create", "dedup.zip", "corpus", "-m", "store",
            "--content-addressed", "-q",
        ],
    );
    // Prepare one more file with identical body outside the corpus.
    fs::write(tmp.path().join("new.bin"), &body).unwrap();
    run_tzip(
        tmp.path(),
        &[
            "u", "dedup.zip", "new.bin", "-m", "store",
            "--content-addressed", "--atomic", "-q",
        ],
    );
    // find --duplicates should report ONE cluster of size 4
    // (a.bin, b.bin, c.bin all kept + new.bin added), sharing 3 copies.
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["find", "--duplicates", "dedup.zip"])
        .output()
        .expect("spawn tzip");
    assert!(out.status.success(),
        "find --duplicates failed: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let cluster_lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(cluster_lines.len(), 1,
        "expected a single dup cluster; got {stdout:?}");
    assert!(cluster_lines[0].contains("new.bin"),
        "new.bin must land in the kept cluster: {}", cluster_lines[0]);
    assert!(cluster_lines[0].contains("4 copies"),
        "expected `4 copies` after update merged new.bin in: {}", cluster_lines[0]);

    // Extract and verify every body matches the original.
    let out = tmp.path().join("extracted");
    fs::create_dir(&out).unwrap();
    extract_with_zip_crate(&tmp.path().join("dedup.zip"), &out);
    for name in ["corpus/a.bin", "corpus/b.bin", "corpus/c.bin", "new.bin"] {
        let got = fs::read(out.join(name)).unwrap();
        assert_eq!(got, body, "{} body mismatch after update dedup", name);
    }
}

/// #283: `tzip u <archive> --content-addressed` with no new entries
/// does an in-place dedup rebuild. Archives built without
/// `--write-sha256` get their kept entries hashed on-the-fly so the
/// rebuild loop can collapse same-body entries. Verifies: the
/// output archive is substantially smaller than the input, every
/// entry still extracts to its original bytes, the user-visible
/// progress line reports the "saved N bytes" summary.
#[test]
fn update_content_addressed_rebuilds_dedups_existing_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    let body = make_dup_corpus(&src);
    // Plain create — no --content-addressed, no --write-sha256. The
    // archive carries three copies of the 256 KiB body.
    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "store", "-q"],
    );
    let before = fs::metadata(tmp.path().join("plain.zip")).unwrap().len();

    // In-place dedup rebuild.
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", "plain.zip", "--content-addressed"])
        .output()
        .expect("run tzip u --content-addressed");
    assert!(
        out.status.success(),
        "tzip u --content-addressed failed: stderr={}",
        String::from_utf8_lossy(&out.stderr),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("hashing"),
        "expected pre-hash progress line, got: {stderr}"
    );
    assert!(
        stderr.contains("dedup saved"),
        "expected dedup saved summary, got: {stderr}"
    );

    let after = fs::metadata(tmp.path().join("plain.zip")).unwrap().len();
    // Two of the three 256 KiB duplicates collapse. Savings should be
    // roughly 2 × 256 KiB = 512 KiB; the archive should shrink by at
    // least 400 KiB (allows some CDR + manifest slack).
    assert!(
        before > after,
        "archive should shrink: before={before} after={after}"
    );
    assert!(
        before - after > 400_000,
        "dedup savings too small: before={before} after={after} delta={}",
        before - after
    );

    // Every entry still extracts to its original body.
    let extracted = tmp.path().join("extracted");
    fs::create_dir(&extracted).unwrap();
    extract_with_zip_crate(&tmp.path().join("plain.zip"), &extracted);
    for name in ["corpus/a.bin", "corpus/b.bin", "corpus/c.bin"] {
        let got = fs::read(extracted.join(name)).unwrap();
        assert_eq!(got, body, "{name} body mismatch after dedup rebuild");
    }
    // unique.bin stays as itself.
    let got_unique = fs::read(extracted.join("corpus/unique.bin")).unwrap();
    assert_eq!(got_unique, b"this one is different\n");
}

/// #283: `tzip u <archive> --content-addressed` on an archive that
/// ALREADY carries `--write-sha256` extras skips the on-the-fly
/// hash pass (no "hashing N kept entries" progress line) and
/// still dedups correctly.
#[test]
fn update_content_addressed_uses_stored_sha256() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    let _body = make_dup_corpus(&src);
    run_tzip(
        tmp.path(),
        &[
            "create", "with-sha.zip", "corpus", "-m", "store",
            "--write-sha256", "-q",
        ],
    );
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", "with-sha.zip", "--content-addressed"])
        .output()
        .expect("run tzip u --content-addressed");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    // No on-the-fly hash pass because sha256_digest is already in
    // every CDR entry's extra field.
    assert!(
        !stderr.contains("hashing"),
        "unexpected pre-hash pass: {stderr}"
    );
    assert!(
        stderr.contains("dedup saved"),
        "expected dedup saved summary: {stderr}"
    );
}

/// #283: `tzip u s3://... --content-addressed` with no new entries
/// drives the server-side rebuild — the hybrid
/// `UploadPartCopy` + `UploadPart` path tested end-to-end in
/// `writer_s3.rs::s3_content_addressed_*`. This test only asserts
/// that the CLI accepts the invocation (no nonexistent bucket →
/// network error, since we can't reach AWS from a unit test without
/// a mock).
#[test]
fn update_content_addressed_s3_dispatches_without_cli_bail() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", "s3://nonexistent-bucket/x.zip", "--content-addressed"])
        .output()
        .expect("run tzip u on s3:// --content-addressed");
    // Expected to fail — the bucket doesn't exist — but the error
    // must come from the S3 client (DNS / HTTP / auth), not from a
    // front-door CLI bail about the feature being unsupported.
    assert!(!out.status.success(), "expected a network error, got success");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("not yet supported"),
        "CLI must no longer bail with #283-style pointer: {stderr}"
    );
}

/// `tzip u --content-addressed --dedup-dry-run` reports planned
/// savings without touching the archive. Local-path mirror of the
/// s3 dry-run behaviour (same flag semantics).
#[test]
fn update_content_addressed_dedup_dry_run_reports_without_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    let _body = make_dup_corpus(&src);
    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "store", "-q"],
    );
    let before_bytes = fs::read(tmp.path().join("plain.zip")).unwrap();

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", "plain.zip", "--content-addressed", "--dedup-dry-run"])
        .output()
        .expect("run tzip u --dedup-dry-run");
    assert!(
        out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("would collapse"),
        "expected `would collapse` in local dry-run output: {stderr}"
    );
    assert!(
        stderr.contains("--dedup-dry-run"),
        "expected dry-run marker: {stderr}"
    );

    // Archive file must be byte-identical.
    let after_bytes = fs::read(tmp.path().join("plain.zip")).unwrap();
    assert_eq!(
        before_bytes, after_bytes,
        "dry-run must not mutate the archive file",
    );
}

/// `--dedup-dry-run` requires `--content-addressed` — CLI rejects
/// the orphan flag.
#[test]
fn update_dedup_dry_run_requires_content_addressed() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"alpha\n").unwrap();
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "a.txt", "-q"],
    );
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", "out.zip", "--dedup-dry-run"])
        .output()
        .expect("run tzip u --dedup-dry-run (no --content-addressed)");
    assert!(
        !out.status.success(),
        "orphan --dedup-dry-run should be rejected",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("content-addressed") || stderr.contains("content_addressed"),
        "expected CLI error naming content-addressed: {stderr}"
    );
}

/// Dedup-aware `tzip u` on an archive that was NOT created with
/// `--content-addressed` still works — kept entries without
/// stamped SHA-256 are simply copied, new entries dedup among
/// themselves, and extraction is correct.
#[test]
fn update_content_addressed_on_plain_archive_still_correct() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    let body = make_dup_corpus(&src);
    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "store", "-q"],
    );
    // Add two more duplicates via update. Content-addressed is on,
    // but kept entries have no SHA-256 extra, so the new entries
    // only dedup against each other.
    fs::write(tmp.path().join("n1.bin"), &body).unwrap();
    fs::write(tmp.path().join("n2.bin"), &body).unwrap();
    run_tzip(
        tmp.path(),
        &[
            "u", "plain.zip", "n1.bin", "n2.bin", "-m", "store",
            "--content-addressed", "--atomic", "-q",
        ],
    );
    // Extract and verify every body is correct.
    let out = tmp.path().join("extracted");
    fs::create_dir(&out).unwrap();
    extract_with_zip_crate(&tmp.path().join("plain.zip"), &out);
    for name in ["corpus/a.bin", "corpus/b.bin", "corpus/c.bin", "n1.bin", "n2.bin"] {
        let got = fs::read(out.join(name)).unwrap();
        assert_eq!(got, body, "{} body mismatch", name);
    }
}
