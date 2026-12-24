//! End-to-end tests for `tzip u s3://...` against a mock S3 server
//! (issue #68). The shared mock S3 implementation lives in the
//! sibling `mock_s3.rs` module; this file stays focused on
//! individual test behaviours.

#[path = "mock_s3.rs"]
mod mock;

use std::fs;
use std::io::Read;
use mock::*;

// ── Tests ──────────────────────────────────────────────────────────────────

#[test]
fn s3_append_mpu_roundtrip() {
    // Build a local archive, serve it at a mock s3:// URL, run
    // `tzip u s3://... new.txt`, then verify:
    //   1. tzip exits 0
    //   2. mock's stored body advanced (new ETag)
    //   3. `tzip ls` sees the new entry alongside the old ones
    //   4. `tzip cat` returns the new entry's content
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    // `-m store`: our fixture bodies are from a cheap PRNG; the
    // default deflate would compress them into < 5 MiB and break
    // the "exercise multipart" invariant. Store keeps the archive
    // roughly the size of the raw corpus.
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let initial_len = initial_body.len();
    assert!(
        initial_len > 5 * 1024 * 1024,
        "fixture must exceed 5 MiB to exercise multipart; got {}",
        initial_len
    );

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body.clone());
    let initial_etag = server.current_etag();

    // Write a new file to append.
    fs::write(tmp.path().join("new.txt"), b"hello from s3 append\n").unwrap();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(ok, "s3 u failed: {}", stderr);

    // Object body must have changed.
    assert_ne!(
        server.current_etag(),
        initial_etag,
        "server etag didn't advance: {}",
        stderr
    );

    // Entry list must include the new file plus every old one.
    let (ok, stdout, stderr) = run_tzip(
        tmp.path(),
        &["ls", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok, "post-append ls failed: {}", stderr);
    let out = String::from_utf8(stdout).unwrap();
    assert!(
        out.contains("new.txt"),
        "listing missing new.txt:\n{}",
        out
    );
    assert!(
        out.contains("corpus/page_000.bin"),
        "listing dropped old entry:\n{}",
        out
    );
    assert!(
        out.contains("corpus/page_019.bin"),
        "listing dropped last old entry:\n{}",
        out
    );

    // And cat on the new entry returns exactly what we wrote.
    let (ok, stdout, stderr) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(ok, "post-append cat failed: {}", stderr);
    assert_eq!(stdout, b"hello from s3 append\n");
}

#[test]
fn s3_append_small_archive_single_put_fallback() {
    // cd_offset below 5 MiB — forces the single-PUT branch. One
    // small entry is enough: the archive will be well under the
    // MIN_PART_SIZE threshold.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"a\n").unwrap();
    run_tzip_create(tmp.path(), &["create", "out.zip", "a.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    assert!(initial_body.len() < 5 * 1024 * 1024);

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let initial_etag = server.current_etag();
    fs::write(tmp.path().join("b.txt"), b"b\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "b.txt"],
        &env_ref,
    );
    assert!(ok, "small-archive s3 u failed: {}", stderr);
    assert!(
        stderr.contains("single-PUT") || stderr.contains("5 MiB"),
        "expected stderr to mention the single-PUT fallback: {}",
        stderr
    );
    assert_ne!(server.current_etag(), initial_etag);

    let (ok, stdout, _) = run_tzip(
        tmp.path(),
        &["ls", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok);
    let out = String::from_utf8(stdout).unwrap();
    assert!(out.contains("a.txt"));
    assert!(out.contains("b.txt"));
}

#[test]
fn s3_append_small_prefix_large_tail_uses_multipart_not_single_put() {
    // Issue #112 regression. Before the fix, the dispatch used
    // `cd_offset < MIN_PART_SIZE` alone to pick the single-PUT
    // fallback, regardless of how big the new tail was. A tiny
    // seed + huge append body therefore produced a single
    // multi-dozen-MiB PutObject that failed with `broken pipe` in
    // the wild.
    //
    // After the fix, when the combined body exceeds
    // `SINGLE_PUT_MAX_TOTAL` (32 MiB) we take the small-prefix
    // multipart path — part 1 carries the small prefix plus the
    // first 16 MiB of tail, subsequent parts stream the rest from
    // the temp file.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("seed.txt"), b"seed\n").unwrap();
    run_tzip_create(tmp.path(), &["create", "out.zip", "seed.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    // Sanity: seed well below MIN_PART_SIZE so we exercise the
    // small-prefix branch.
    assert!(
        initial_body.len() < 5 * 1024 * 1024,
        "seed must be < 5 MiB to hit small-prefix branch, got {} bytes",
        initial_body.len()
    );

    // Build ~40 MiB of inputs — comfortably above
    // SINGLE_PUT_MAX_TOTAL (32 MiB).
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    // 20 × 2 MiB entries = 40 MiB of bodies. Deterministic fill
    // keeps the body incompressible-ish under `-m store`.
    for i in 0u32..20 {
        let mut body = vec![0u8; 2 * 1024 * 1024];
        for (j, b) in body.iter_mut().enumerate() {
            *b = (i.wrapping_mul(37).wrapping_add(j as u32)) as u8;
        }
        fs::write(corpus.join(format!("page_{:03}.bin", i)), &body).unwrap();
    }

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let initial_etag = server.current_etag();
    assert_eq!(
        server.upload_count(),
        0,
        "mock should have no in-flight uploads before tzip runs"
    );

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u",
            "s3://mybucket/out.zip",
            "corpus",
            "-m",
            "store",
        ],
        &env_ref,
    );
    assert!(
        ok,
        "small-prefix large-tail s3 u failed: {}",
        stderr
    );
    // Must have taken the issue #112 branch, NOT the single-PUT
    // branch that the old dispatcher would have taken.
    assert!(
        stderr.contains("small-prefix multipart") || stderr.contains("issue #112"),
        "stderr must mention the small-prefix multipart branch: {}",
        stderr
    );
    assert!(
        !stderr.contains("using single-PUT fallback"),
        "must NOT fall back to single-PUT for a > 32 MiB combined body: {}",
        stderr
    );
    // Must have gone through a multipart lifecycle.
    assert!(
        stderr.contains("multipart upload"),
        "stderr must mention multipart upload: {}",
        stderr
    );
    assert_ne!(
        server.current_etag(),
        initial_etag,
        "object ETag should change after successful append"
    );

    // Archive must list ALL entries now — seed + 20 corpus files.
    let (ls_ok, stdout, _) = run_tzip(
        tmp.path(),
        &["ls", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ls_ok);
    let ls_out = String::from_utf8(stdout).unwrap();
    assert!(ls_out.contains("seed.txt"), "seed missing after append");
    for i in 0u32..20 {
        let name = format!("page_{:03}.bin", i);
        assert!(
            ls_out.contains(&name),
            "{} missing from archive after append",
            name
        );
    }
}

#[test]
fn s3_append_small_prefix_small_tail_still_uses_single_put() {
    // Complementary to the above: ensure we DIDN'T regress the
    // efficient path for everyday small appends. A tiny seed +
    // single-file tail should stay on the single-PUT branch.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"a\n").unwrap();
    run_tzip_create(tmp.path(), &["create", "out.zip", "a.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    assert!(initial_body.len() < 5 * 1024 * 1024);

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    fs::write(tmp.path().join("b.txt"), b"b\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "b.txt"],
        &env_ref,
    );
    assert!(ok, "small append failed: {}", stderr);
    // Must use single-PUT (not multipart) for the tiny combined body.
    assert!(
        stderr.contains("single-PUT"),
        "small-combined-body append must use single-PUT: {}",
        stderr
    );
    assert!(
        !stderr.contains("multipart upload"),
        "small-combined-body append must NOT escalate to multipart: {}",
        stderr
    );
}

#[test]
fn s3_append_fails_cleanly_on_etag_mismatch_without_mutating_object() {
    // Concurrent-writer scenario: tzip opens the archive and
    // captures ETag=e1, another writer flips the object to e2,
    // then tzip's `CompleteMultipartUpload` arrives carrying
    // If-Match=e1 and the server returns 412.
    //
    // Expected: tzip's `tzip u` exits non-zero and the live
    // object's bytes stay what the second writer left there
    // (NOT tzip's composed new tail). This is issue #68's
    // "ETag mismatch → 412 → original unchanged" case.
    //
    // We can't race two real writers in one subprocess test, so
    // the mock has a `force_complete_412` hook that simulates a
    // stale If-Match regardless of what the client actually
    // sends.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body.clone());
    let initial_etag = server.current_etag();

    // Arm the mock before tzip runs.
    server.force_complete_412();

    fs::write(tmp.path().join("new.txt"), b"concurrent-writer-scenario\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(!ok, "tzip u must fail when Complete returns 412");
    assert!(
        stderr.contains("CompleteMultipartUpload")
            || stderr.to_lowercase().contains("precondition")
            || stderr.contains("412"),
        "stderr must surface the CAS failure: {}",
        stderr
    );
    // Critical atomicity invariant: the live object is byte-
    // identical to what it was before the failed append.
    assert_eq!(
        server.current_body(),
        initial_body,
        "object body must not change on a 412"
    );
    assert_eq!(
        server.current_etag(),
        initial_etag,
        "object etag must not change on a 412"
    );
}

#[test]
fn s3_append_fails_cleanly_on_etag_mismatch_single_put_without_mutating_object() {
    // Mirror of `s3_append_fails_cleanly_on_etag_mismatch_without_mutating_object`
    // for the single-PUT branch. The multipart test proves the
    // CAS invariants hold when `tzip u` takes the multipart path;
    // this one proves they also hold when `tzip u` takes the
    // single-PUT fallback (small combined body, per PR #113's
    // SINGLE_PUT_MAX_TOTAL threshold).
    //
    // The invariant we want on BOTH paths:
    //   (1) `tzip u` exits non-zero when the CAS check fails
    //   (2) The live object's body + ETag are byte-identical to
    //       what the second writer left there — no partial
    //       composed-archive bytes leak into S3.
    let tmp = tempfile::tempdir().unwrap();
    // Tiny archive — stays below SINGLE_PUT_MAX_TOTAL (32 MiB)
    // combined with the tiny new entry, so `tzip u` picks the
    // single-PUT branch.
    fs::write(tmp.path().join("a.txt"), b"first-write\n").unwrap();
    run_tzip_create(tmp.path(), &["create", "out.zip", "a.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    assert!(initial_body.len() < 5 * 1024 * 1024);

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body.clone());
    let initial_etag = server.current_etag();

    // Arm the single-PUT 412 hook before tzip runs.
    server.force_put_412();

    fs::write(tmp.path().join("new.txt"), b"concurrent-single-put\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    // (1) non-zero exit
    assert!(
        !ok,
        "tzip u must fail when PutObject returns 412: {}",
        stderr
    );
    assert!(
        stderr.to_lowercase().contains("precondition")
            || stderr.contains("PutObject")
            || stderr.contains("put_object")
            || stderr.contains("412"),
        "stderr must surface the single-PUT CAS failure: {}",
        stderr
    );
    // (2) object body and etag unchanged
    assert_eq!(
        server.current_body(),
        initial_body,
        "object body must not change on a 412 in the single-PUT path"
    );
    assert_eq!(
        server.current_etag(),
        initial_etag,
        "object etag must not change on a 412 in the single-PUT path"
    );
}

#[test]
fn s3_append_leaves_no_in_progress_mpu_after_success() {
    // Clean-exit invariant: a successful `tzip u s3://...` must
    // not leave an in-progress multipart upload dangling.
    // CompleteMultipartUpload removes the upload from the
    // server's tracker; Abort does the same on error. Either
    // way, the "in-progress MPUs" count should return to zero.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    fs::write(tmp.path().join("new.txt"), b"hello\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(ok, "s3 u failed: {}", stderr);
    assert_eq!(
        server.upload_count(),
        0,
        "multipart upload tracker not cleaned up after success"
    );
}

#[test]
fn s3_append_rejects_sort_atomic_and_name_collision_with_kept() {
    // `--delete` moved from "always rejected" to "supported"; see
    // `s3_delete_*` tests below. `--sort`, `--atomic`, and
    // name-collision with a KEPT entry stay rejected.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"a\n").unwrap();
    run_tzip_create(tmp.path(), &["create", "out.zip", "a.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);

    // --sort: unsupported.
    fs::write(tmp.path().join("new.txt"), b"new\n").unwrap();
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "--sort", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(!ok);
    assert!(
        stderr.contains("--sort") && stderr.contains("not supported"),
        "expected --sort rejection: {}",
        stderr
    );

    // --atomic: unsupported (implicit via Complete).
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "--atomic", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(!ok);
    assert!(
        stderr.contains("--atomic") && stderr.contains("implicit"),
        "expected --atomic rejection: {}",
        stderr
    );

    // Collision with existing KEPT entry — still rejected (no
    // in-place replace). Collision with a DELETED entry's name,
    // however, is fine — see `s3_delete_plus_add_can_reuse_name`.
    fs::write(tmp.path().join("a.txt"), b"replacement\n").unwrap();
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "a.txt"],
        &env_ref,
    );
    assert!(!ok);
    assert!(
        stderr.contains("already exists"),
        "expected collision rejection: {}",
        stderr
    );
}

#[test]
fn s3_append_does_not_probe_lfh_per_kept_entry() {
    // P1 audit: the S3 append path doesn't rewrite any kept
    // entry — it ships `[0, cd_offset)` through a single
    // server-side `UploadPartCopy`. `record_existing` reads
    // only CDR-sourced fields. Before this fix, `tzip u`
    // nonetheless fetched every kept LFH (~30 B each) at
    // Range-GET granularity, so a 1 000-entry archive incurred
    // 1 000+ signed round-trips just to warm up.
    //
    // Assert the count of GETs issued during the append is
    // bounded by a small constant (probe + EOCD-scan +
    // CDR-fetch + a handful of per-CDR-span reads for large
    // CDRs), NOT by the number of kept entries.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    // 400 tiny entries — small enough to run quickly, large
    // enough that a per-entry LFH probe would show up as
    // ≥ 400 GETs.
    for i in 0..400u32 {
        fs::write(corpus.join(format!("e{:04}.txt", i)), b"x").unwrap();
    }
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    fs::write(tmp.path().join("new.txt"), b"appended\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(ok, "s3 u failed: {stderr}");

    // Every GET here is one signed Range round-trip. For 400
    // kept entries the pre-fix code path produced ~400+; the
    // post-fix shape is probe + CDR-fetch(es), i.e. a small
    // handful. Give generous slack so a future prefetch tweak
    // or an extra EOCD64-locator read doesn't false-fail; the
    // invariant that matters is "sub-linear in entry count."
    let gets = server.get_count();
    assert!(
        gets < 50,
        "tzip u issued {gets} Range GETs against a 400-entry \
         archive; append path must be O(1), not O(entries)",
    );
}

#[allow(dead_code)]
fn _touch() -> usize {
    std::io::empty().read(&mut [0u8; 1]).unwrap_or(0)
}

// ── Delete-path tests ──────────────────────────────────────────────────────

#[test]
fn s3_delete_single_entry_small_archive() {
    // Simplest delete case: tiny archive, delete one entry, no
    // new entries, archive still has 2+ entries left. Verifies
    // the end-to-end delete roundtrip against the mock.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("keep1.txt"), b"first\n").unwrap();
    fs::write(tmp.path().join("gone.txt"), b"delete me\n").unwrap();
    fs::write(tmp.path().join("keep2.txt"), b"last\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "keep1.txt", "gone.txt", "keep2.txt", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let initial_etag = server.current_etag();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "--delete", "gone.txt", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok, "delete-only s3 u failed: {}", stderr);
    assert!(
        stderr.contains("delete+add") || stderr.contains("delete 1"),
        "stderr should surface the delete path: {}",
        stderr
    );
    assert_ne!(
        server.current_etag(),
        initial_etag,
        "ETag must change after a successful delete"
    );

    // Archive must still list keep1 + keep2, NOT gone.
    let (ok, stdout, _) = run_tzip(
        tmp.path(),
        &["ls", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok);
    let out = String::from_utf8(stdout).unwrap();
    assert!(out.contains("keep1.txt"), "keep1 missing after delete: {}", out);
    assert!(out.contains("keep2.txt"), "keep2 missing after delete: {}", out);
    assert!(!out.contains("gone.txt"), "gone.txt should have been deleted: {}", out);

    // `tzip cat` on kept entries must return the original bytes
    // — the shifted `lfh_offset` in the rebuilt CDR has to
    // actually point at the correct LFH.
    let (ok, body, _) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", "keep1.txt"],
        &env_ref,
    );
    assert!(ok);
    assert_eq!(body, b"first\n", "keep1 body corrupted after delete");

    let (ok, body, _) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", "keep2.txt"],
        &env_ref,
    );
    assert!(ok);
    assert_eq!(body, b"last\n", "keep2 body corrupted after delete");
}

#[test]
fn s3_delete_plus_add_in_one_call() {
    // Combined delete + add: remove one entry, add another, same
    // tzip u invocation. Composed object should contain only the
    // kept entry and the new one.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("keep.txt"), b"keep me\n").unwrap();
    fs::write(tmp.path().join("gone.txt"), b"will be gone\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "keep.txt", "gone.txt", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    fs::write(tmp.path().join("fresh.txt"), b"brand new\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u",
            "--delete",
            "gone.txt",
            "s3://mybucket/out.zip",
            "fresh.txt",
        ],
        &env_ref,
    );
    assert!(ok, "delete+add s3 u failed: {}", stderr);

    let (ok, stdout, _) = run_tzip(
        tmp.path(),
        &["ls", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok);
    let out = String::from_utf8(stdout).unwrap();
    assert!(out.contains("keep.txt"), "keep missing: {}", out);
    assert!(out.contains("fresh.txt"), "fresh missing: {}", out);
    assert!(!out.contains("gone.txt"), "gone should be deleted: {}", out);

    let (ok, body, _) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", "fresh.txt"],
        &env_ref,
    );
    assert!(ok);
    assert_eq!(body, b"brand new\n");
}

#[test]
fn s3_delete_plus_add_can_reuse_name() {
    // Delete `x.txt` and add a new `x.txt` in the same call —
    // the collision check runs against KEPT names only, so this
    // is legal.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("x.txt"), b"old version\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "x.txt", "-m", "store", "-q"],
    );
    // Add a filler entry so the archive isn't empty after delete.
    fs::write(tmp.path().join("filler.txt"), b"filler\n").unwrap();
    run_tzip_create(tmp.path(), &["u", "out.zip", "filler.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    // Overwrite the local x.txt before the delete+add.
    fs::write(tmp.path().join("x.txt"), b"new version\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u",
            "--delete",
            "x.txt",
            "s3://mybucket/out.zip",
            "x.txt",
        ],
        &env_ref,
    );
    assert!(ok, "delete+rename-collision s3 u failed: {}", stderr);

    // The archive should now have the NEW x.txt bytes.
    let (ok, body, _) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", "x.txt"],
        &env_ref,
    );
    assert!(ok);
    assert_eq!(
        body, b"new version\n",
        "x.txt body should be the fresh one"
    );
}

#[test]
fn s3_delete_no_matches_is_nothing_to_do() {
    // `--delete nonexistent.txt` with no new entries should be a
    // no-op, not an error. The archive stays byte-identical.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"a\n").unwrap();
    run_tzip_create(tmp.path(), &["create", "out.zip", "a.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body.clone());
    let initial_etag = server.current_etag();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "--delete", "nothing-matches.txt", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok, "glob-with-no-matches should be a no-op: {}", stderr);
    assert!(
        stderr.contains("nothing to do"),
        "stderr should say nothing to do: {}",
        stderr
    );
    // Live object + ETag untouched — Complete never ran.
    assert_eq!(server.current_body(), initial_body);
    assert_eq!(server.current_etag(), initial_etag);
}

#[test]
fn s3_delete_rejects_deleting_every_entry() {
    // Safety rail: `--delete '*'` on an archive would leave zero
    // entries. We refuse up front rather than produce an
    // EOCD-only archive.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"a\n").unwrap();
    fs::write(tmp.path().join("b.txt"), b"b\n").unwrap();
    run_tzip_create(tmp.path(), &["create", "out.zip", "a.txt", "b.txt", "-q"]);
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "--delete", "*.txt", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(!ok, "deleting every entry must be refused");
    assert!(
        stderr.contains("every entry") || stderr.contains("aws s3 rm"),
        "stderr should surface the safety rail: {}",
        stderr
    );
}

#[test]
fn s3_delete_small_then_big_keep_range_uses_steal_pad() {
    // Case 3 of multipart_rebuild_with_deletes: a SMALL keep-range
    // precedes a BIG one, with a deleted entry in between. The
    // naive v1 would GET the whole big range client-side; this
    // test guards the steal-pad optimization that:
    //   (a) puts the small range into client_buffer
    //   (b) steals the first MIN_PART_SIZE - buffer.len() bytes
    //       from the big range to pad the buffer up to
    //       MIN_PART_SIZE
    //   (c) flushes the padded buffer as a non-last part
    //   (d) UploadPartCopy's the big range's remainder
    //       server-side (zero bytes cross the client for that
    //       remainder)
    //
    // Assertion: `upload-part-copy` appears in the stderr even
    // though a small keep-range preceded a big one — i.e., the
    // optimization fired and we didn't fall through to GET-
    // everything.
    let tmp = tempfile::tempdir().unwrap();

    // Archive layout: [small][deleted-mid][big][deleted-tail]
    //   * small     — 1 KiB, kept     → tiny first keep-range
    //   * deleted-mid — a few KiB, DELETED (separates the two kept ranges)
    //   * big       — 20×2 MiB = 40 MiB corpus, kept → big keep-range
    //   * deleted-tail — also deleted, so the big keep-range
    //     ends at cd_offset cleanly
    //
    // Why we need deleted-tail: without it, the big corpus
    // reaches cd_offset directly and the keep-range coalesces
    // with any suffix — doesn't affect the test, but keeps the
    // diagram symmetric.
    fs::write(tmp.path().join("small.txt"), vec![0x41u8; 1024]).unwrap();
    fs::write(tmp.path().join("deleted-mid.txt"), vec![0x42u8; 4096]).unwrap();
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    fs::write(tmp.path().join("deleted-tail.txt"), vec![0x43u8; 4096]).unwrap();
    // Build the archive in sequential steps so the archive entry
    // order is deterministic across OS walker-ordering differences.
    // A single `tzip create` with multiple roots fans out walker
    // work in parallel, which under CI CPU contention can land
    // entries in a different sequence on ubuntu vs macos (the
    // [small][deleted-mid][corpus][deleted-tail] layout this test
    // asserts depends on strict order).
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "small.txt", "-m", "store", "-q"],
    );
    run_tzip_create(
        tmp.path(),
        &["u", "out.zip", "deleted-mid.txt", "-m", "store", "-q"],
    );
    run_tzip_create(
        tmp.path(),
        &["u", "out.zip", "corpus", "-m", "store", "-q"],
    );
    run_tzip_create(
        tmp.path(),
        &["u", "out.zip", "deleted-tail.txt", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u",
            "--delete",
            "deleted-mid.txt",
            "--delete",
            "deleted-tail.txt",
            "s3://mybucket/out.zip",
        ],
        &env_ref,
    );
    assert!(
        ok,
        "small-then-big delete failed (expected steal-pad to succeed): {}",
        stderr
    );

    // The steal-pad marker in stderr proves the optimization
    // fired. Without the optimization we'd see only
    // "kept bytes" (Case 4 fallthrough).
    assert!(
        stderr.contains("steal-padded"),
        "stderr must surface the steal-pad case: {}",
        stderr
    );
    // And an UploadPartCopy still runs — on the big range's
    // REMAINDER after the steal.
    assert!(
        stderr.contains("upload-part-copy"),
        "steal-pad should preserve server-side copy for the remainder: {}",
        stderr
    );

    // Byte-level correctness: kept entries should round-trip.
    let (ok, body, _) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", "small.txt"],
        &env_ref,
    );
    assert!(ok);
    assert_eq!(body, vec![0x41u8; 1024], "small.txt body wrong after steal-pad");

    let (ok, body, _) = run_tzip(
        tmp.path(),
        &[
            "cat",
            "s3://mybucket/out.zip",
            "corpus/page_000.bin",
        ],
        &env_ref,
    );
    assert!(ok);
    // page_000.bin content in make_big_corpus: for i=0,
    // body[j] = (0.wrapping_mul(97) + j as u32) as u8 = j as u8.
    // First bytes: 0, 1, 2, 3, ...
    assert_eq!(body.len(), 2 * 1024 * 1024);
    assert_eq!(&body[..4], &[0u8, 1, 2, 3]);
}

#[test]
fn s3_delete_large_keep_range_uses_upload_part_copy() {
    // When the surviving bytes form a large contiguous range,
    // the delete path uses server-side `UploadPartCopy` for that
    // range (zero bytes cross the client) rather than GET-ing it
    // and uploading it back. Assert this by checking that the
    // mock didn't serve any Range GETs (get_count stays at the
    // initial-open baseline).
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    // Build the big archive first, then append `delete-me.txt`
    // via `tzip u` so it lands at the end of the body regardless
    // of how the OS orders walker output. ext4 / APFS don't agree
    // on getdents order, so a single `tzip create corpus
    // delete-me.txt` can place delete-me.txt in the middle on
    // Linux and produce two keep-ranges instead of one.
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    fs::write(tmp.path().join("delete-me.txt"), b"bye\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["u", "out.zip", "delete-me.txt", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let gets_before = server.get_count();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u",
            "--delete",
            "delete-me.txt",
            "s3://mybucket/out.zip",
        ],
        &env_ref,
    );
    assert!(ok, "big-archive delete failed: {}", stderr);
    assert!(
        stderr.contains("upload-part-copy"),
        "stderr should mention upload-part-copy for a large keep-range: {}",
        stderr
    );

    // The initial `tzip u` open of the archive still does a
    // Range GET for CDR scan. What we want to assert: that
    // additional Range GETs (for keep-range client-side fetch)
    // did NOT happen. A small bounded delta (CDR + EOCD scan)
    // is fine; a per-keep-range fetch would push this well
    // into the double digits.
    let gets_after = server.get_count();
    assert!(
        gets_after.saturating_sub(gets_before) <= 4,
        "large keep-range should use UploadPartCopy, not client-side GET \
         (got {} extra Range GETs)",
        gets_after - gets_before
    );
}

#[test]
fn s3_append_warns_about_orphan_when_abort_also_fails() {
    // Compound failure: `CompleteMultipartUpload` returns 412
    // (concurrent writer / stale If-Match), tzip tries to clean
    // up via `AbortMultipartUpload` — and that call ALSO fails
    // (e.g. transient S3 500, network cutout, IAM strip). The
    // resulting multipart upload is orphaned in S3 and billable
    // until an operator or lifecycle rule cleans it up.
    //
    // Before this change, abort_multipart_upload swallowed the
    // Result and tzip said nothing. After, both outcomes are
    // visible:
    //   * Abort OK → "no orphan left" (quietable)
    //   * Abort failed → WARNING with the UploadId + the exact
    //     `aws s3api abort-multipart-upload` command to run.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    // Arm BOTH failure hooks so the Complete fails and Abort
    // also fails.
    server.force_complete_412();
    server.force_abort_500();

    fs::write(tmp.path().join("new.txt"), b"orphan-test\n").unwrap();
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(!ok, "upload must fail on forced 412");
    // The orphan warning must be visible in stderr.
    assert!(
        stderr.contains("AbortMultipartUpload ALSO failed")
            || stderr.contains("orphan"),
        "stderr must warn about the orphaned upload: {}",
        stderr
    );
    assert!(
        stderr.contains("upload_id="),
        "stderr must surface the UploadId so operator can act on it: {}",
        stderr
    );
    assert!(
        stderr.contains("aws s3api abort-multipart-upload"),
        "stderr must give the aws CLI cleanup recipe: {}",
        stderr
    );

    // Mock-side: the forced-500 Abort left the MPU in place.
    assert!(
        server.upload_count() > 0,
        "forced-500 Abort should leave the MPU record in the mock (it's billable on real S3)"
    );
}

#[test]
fn s3_append_resume_picks_up_after_mid_upload_failure() {
    // Simulate the real-world failure mode `--resume-upload-id`
    // is designed for:
    //   1. Run `tzip u s3://... new.txt` — mock is armed to fail
    //      after the FIRST two parts land on the "server".
    //   2. Observe tzip exits non-zero, having created an MPU
    //      with 2 of N parts uploaded.
    //   3. Extract the UploadId from the mock (operator would
    //      pull it from tzip's error output per #119).
    //   4. Clear the fail-after hook.
    //   5. Re-run tzip with `--resume-upload-id <UPLOAD_ID>` —
    //      tzip queries ListParts, skips parts 1 and 2 (reuses
    //      the server-recorded ETags), uploads only the
    //      remaining parts, completes.
    //   6. Verify archive contents match what a one-shot run
    //      would have produced.
    let tmp = tempfile::tempdir().unwrap();
    // Corpus big enough to force several Phase-A UploadPartCopy
    // chunks + a Phase-B tail — needs cd_offset ≥ 5 MiB and
    // combined size > SINGLE_PUT_MAX_TOTAL (32 MiB).
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    // Arm the fail-after hook: let the first UploadPartCopy
    // land (part 1), then fail. We'll resume from part 2.
    //
    // Also arm `force_abort_500` so tzip's auto-abort on
    // upload failure ALSO fails — mirroring the real-world
    // scenario where the MPU is left orphaned on S3 (that's
    // the scenario --resume-upload-id was built for).
    server.fail_after_part_n(1);
    server.force_abort_500();

    // Compressible-ish new content so the resulting tail is
    // meaningful; `-m store` keeps it transparent.
    fs::write(tmp.path().join("new.txt"), b"resume-test payload\n").unwrap();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok1, _stdout1, stderr1) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt", "-m", "store"],
        &env_ref,
    );
    assert!(!ok1, "first run should fail after part N: {}", stderr1);
    // tzip's error output should surface a multipart upload id —
    // this is what an operator would copy into --resume-upload-id.
    let upload_id = extract_upload_id(&stderr1)
        .unwrap_or_else(|| panic!("no multipart upload id in stderr: {}", stderr1));

    // Mock-side: at least 1 part landed before the failure.
    assert!(
        server.upload_count() >= 1,
        "mock should have at least 1 MPU recorded after failure"
    );

    // Clear both failure hooks. Resume should now go through.
    server.fail_after_part_n(0);
    // force_abort_500 stays on — doesn't matter; resume path
    // won't call Abort on a successful run.

    let (ok2, _stdout2, stderr2) = run_tzip(
        tmp.path(),
        &[
            "u",
            "s3://mybucket/out.zip",
            "new.txt",
            "-m",
            "store",
            "--resume-upload-id",
            &upload_id,
        ],
        &env_ref,
    );
    assert!(ok2, "resume run should succeed: {}", stderr2);
    assert!(
        stderr2.contains("resuming multipart upload"),
        "stderr should surface the resume path: {}",
        stderr2
    );
    assert!(
        stderr2.contains("already uploaded (resume) — skipping"),
        "stderr should show parts being skipped: {}",
        stderr2
    );

    // Archive must now contain the new entry.
    let (ok, stdout, _) = run_tzip(
        tmp.path(),
        &["ls", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok);
    let out = String::from_utf8(stdout).unwrap();
    assert!(out.contains("new.txt"), "new.txt missing after resume: {}", out);

    // Byte-level: tzip cat on new.txt returns the resume-test payload.
    let (ok, body, _) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", "new.txt"],
        &env_ref,
    );
    assert!(ok);
    assert_eq!(body, b"resume-test payload\n");
}

/// Pull a multipart upload id out of tzip's stderr. Formats
/// tzip emits:
///
/// - `multipart upload mockupload-00000000 started`
/// - `aborting multipart upload (upload_id=mockupload-00000000)`
/// - `Caused by: ...uploadId=mockupload-00000000...` (in error chains)
///
/// The mock stamps ids like `mockupload-00000000`; we match that
/// shape and return the first one we see.
fn extract_upload_id(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        for token in line.split(|c: char| c.is_whitespace() || c == '=' || c == ')') {
            if token.starts_with("mockupload-") {
                return Some(
                    token
                        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                        .to_string(),
                );
            }
        }
    }
    None
}

#[test]
fn s3_append_verify_resume_catches_drifted_inputs() {
    // #123 end-to-end: --verify-resume MD5-checks each resumed
    // Phase-B tail part against the server-reported ETag so a
    // resume against CHANGED inputs fails loudly before Complete
    // instead of silently writing a corrupt composed object.
    //
    //   1. First `tzip u new.txt` lands all parts on the mock
    //      but Complete returns 412 and the auto-abort is armed
    //      to fail — orphans an MPU with the Phase-B tail present
    //      and its MD5(body) recorded as that part's ETag.
    //   2. Overwrite new.txt with DIFFERENT content.
    //   3. Resume with `--resume-upload-id --verify-resume` —
    //      tzip regenerates the tail locally, MD5-compares to
    //      the server ETag, mismatch, bails before Complete.
    //
    // A "positive-case control" (same payload → verify passes)
    // isn't included because rewriting a file bumps its mtime
    // and ZIP LFHs embed mtime — so even identical-bytes would
    // legitimately fail verify. End-to-end resume success is
    // covered by `s3_append_resume_picks_up_after_mid_upload_failure`.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_big_corpus(&corpus);
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    server.force_complete_412();
    server.force_abort_500();

    fs::write(tmp.path().join("new.txt"), b"verify-resume payload v1\n").unwrap();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok1, _stdout1, stderr1) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "new.txt", "-m", "store"],
        &env_ref,
    );
    assert!(!ok1, "first run must fail on forced Complete-412: {}", stderr1);
    let upload_id = extract_upload_id(&stderr1)
        .unwrap_or_else(|| panic!("no multipart upload id in stderr: {}", stderr1));
    assert!(
        server.upload_count() >= 1,
        "mock should have the orphaned MPU for us to resume against"
    );

    // Clear only the Complete failure; keep force_abort_500 set
    // so the failed-verify auto-abort leaves the orphan in place.
    server.clear_complete_failure();

    fs::write(
        tmp.path().join("new.txt"),
        b"verify-resume payload v2 CHANGED\n",
    )
    .unwrap();

    let (ok_bad, _stdout_bad, stderr_bad) = run_tzip(
        tmp.path(),
        &[
            "u",
            "s3://mybucket/out.zip",
            "new.txt",
            "-m",
            "store",
            "--resume-upload-id",
            &upload_id,
            "--verify-resume",
        ],
        &env_ref,
    );
    assert!(
        !ok_bad,
        "--verify-resume must reject a drifted-inputs resume: {}",
        stderr_bad
    );
    assert!(
        stderr_bad.contains("verify-resume"),
        "stderr should surface the verify-resume failure: {}",
        stderr_bad
    );
    assert!(
        stderr_bad.contains("MD5 mismatch"),
        "stderr should name MD5 mismatch as the reason: {}",
        stderr_bad
    );
}

// ── #201 remote-update manifest generation bumps ─────────────────────────

/// Delete-mode `tzip u s3://...` on an indexed archive rebuilds the
/// CDR layout and must bump the v2 manifest's generation. Append
/// mode intentionally leaves the parent manifest in place (same
/// rationale as the local-append path — rebuilding the manifest
/// mid-archive would shift CDR positions and invalidate any kept
/// `.tzip/names.v1` MPH). `--delete` triggers the CDR-rewriting
/// path, so the manifest refresh is safe there.
#[test]
fn s3_delete_bumps_manifest_generation_and_verifies() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    for i in 0..3 {
        fs::write(
            corpus.join(format!("e{}.json", i)),
            format!("{{\"n\":{}}}\n", i).as_bytes(),
        )
        .unwrap();
    }
    run_tzip_create(
        tmp.path(),
        &[
            "create", "out.zip", "corpus",
            "-m", "store",
            "--index-terms", "*.json",
            "-q",
        ],
    );

    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);

    // Pre: generation 0.
    let (ok, stdout, stderr) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", ".tzip/manifest.v2.json"],
        &env_ref,
    );
    assert!(ok, "pre-update cat failed: {stderr}");
    assert!(
        String::from_utf8_lossy(&stdout).contains("\"generation\": 0"),
        "expected generation 0 pre-update"
    );

    // Delete triggers the rebuild path on S3.
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u", "s3://mybucket/out.zip",
            "--delete", "corpus/e2.json",
            "--index-terms", "*.json",
        ],
        &env_ref,
    );
    assert!(ok, "s3 u --delete failed: {stderr}");

    // Post: generation = 1.
    let (ok, stdout, stderr) = run_tzip(
        tmp.path(),
        &["cat", "s3://mybucket/out.zip", ".tzip/manifest.v2.json"],
        &env_ref,
    );
    assert!(ok, "post-delete cat failed: {stderr}");
    let body = String::from_utf8_lossy(&stdout);
    assert!(
        body.contains("\"generation\": 1"),
        "expected generation 1 after s3 delete-mode rebuild; got {body}"
    );
}

// ── #183 follow-up: S3 update-mode content-addressed dedup ─────────────────

/// `tzip u s3://... --content-addressed`: a newly-appended file
/// whose body matches a kept entry (same compression method) shares
/// the existing LFH offset instead of adding another body copy.
/// After the update, `tzip find --duplicates` reports a cluster.
#[test]
fn s3_update_content_addressed_dedups_new_against_kept() {
    let tmp = tempfile::tempdir().unwrap();
    // Build a local corpus of two identical 256 KiB bodies + one
    // unique file. Create with --content-addressed so the stored
    // SHA-256 is in the TZIP_HASH extra for later dedup lookup.
    let body: Vec<u8> = (0..(256 * 1024u32))
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    fs::create_dir_all(tmp.path().join("corpus")).unwrap();
    fs::write(tmp.path().join("corpus/a.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/b.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/u.txt"), b"unique\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "store",
            "--content-addressed", "-q",
        ],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    assert!(
        initial_body.len() < 5 * 1024 * 1024,
        "fixture must be small so we hit the single-PUT path",
    );

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);

    // Append a third identical body via `tzip u` with -m store so
    // the (hash, method, encrypted) key matches the kept entries.
    fs::write(tmp.path().join("new.bin"), &body).unwrap();
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u", "s3://mybucket/out.zip", "new.bin",
            "-m", "store", "--content-addressed",
        ],
        &env_ref,
    );
    assert!(ok, "s3 u --content-addressed failed: {}", stderr);
    assert!(
        stderr.contains("content-addressed dedup saved"),
        "expected dedup-savings summary on stderr; got {}",
        stderr
    );

    // Pull the updated object down + inspect clusters locally.
    fs::write(
        tmp.path().join("fetched.zip"),
        server.current_body(),
    )
    .unwrap();
    let (ok, stdout, stderr) = run_tzip(
        tmp.path(),
        &["find", "--duplicates", "fetched.zip"],
        &env_ref,
    );
    assert!(ok, "find --duplicates failed: {}", stderr);
    let stdout = String::from_utf8_lossy(&stdout);
    assert!(
        stdout.contains("new.bin")
            && stdout.contains("corpus/a.bin")
            && stdout.contains("corpus/b.bin"),
        "all three identical entries should land in one cluster; got {stdout:?}",
    );
    assert!(
        stdout.contains("3 copies"),
        "expected `3 copies` in cluster line; got {stdout:?}",
    );
}

// ── #283: S3 in-place content-addressed rebuild ────────────────────────────

/// `tzip u s3://... --content-addressed` with no new entries and no
/// `--delete` collapses existing duplicate bodies server-side via the
/// hybrid `UploadPartCopy` + `UploadPart` machinery. The pre-hash
/// pass fills in SHA-256 for CDR entries built without
/// `--write-sha256`.
#[test]
fn s3_content_addressed_rebuild_collapses_existing_duplicates() {
    let tmp = tempfile::tempdir().unwrap();
    // Build a corpus with 3 copies of a 256 KiB body + 1 unique file.
    // Plain create (no --content-addressed, no --write-sha256) so the
    // pre-hash pass has to run.
    let body: Vec<u8> = (0..(256 * 1024u32))
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    fs::create_dir_all(tmp.path().join("corpus")).unwrap();
    fs::write(tmp.path().join("corpus/a.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/b.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/c.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/u.txt"), b"unique\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let initial_len = initial_body.len();

    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let initial_etag = server.current_etag();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "--content-addressed"],
        &env_ref,
    );
    assert!(ok, "s3 u --content-addressed failed: {stderr}");
    assert!(
        stderr.contains("hashing"),
        "expected pre-hash progress line, got: {stderr}"
    );
    assert!(
        stderr.contains("parallel readers"),
        "expected #287 parallel pre-hash phrasing, got: {stderr}"
    );
    assert!(
        stderr.contains("s3 dedup"),
        "expected s3 dedup summary, got: {stderr}"
    );
    assert_ne!(
        server.current_etag(),
        initial_etag,
        "ETag must advance after dedup rebuild",
    );

    // Composed object must be smaller — two 256 KiB bodies collapse.
    let new_len = server.current_body().len();
    let saved = initial_len.saturating_sub(new_len);
    assert!(
        saved > 400_000,
        "expected ~500 KiB savings; initial={initial_len} new={new_len} saved={saved}",
    );

    // All entries still extract to their original bytes via the
    // updated s3 object (ls + cat round-trip).
    let (ok, stdout, _) = run_tzip(
        tmp.path(),
        &["ls", "s3://mybucket/out.zip"],
        &env_ref,
    );
    assert!(ok);
    let listing = String::from_utf8_lossy(&stdout);
    for name in ["corpus/a.bin", "corpus/b.bin", "corpus/c.bin", "corpus/u.txt"] {
        assert!(
            listing.contains(name),
            "entry {name} missing after dedup: {listing}"
        );
    }
    for name in ["corpus/a.bin", "corpus/b.bin", "corpus/c.bin"] {
        let (ok, got, stderr) = run_tzip(
            tmp.path(),
            &["cat", "s3://mybucket/out.zip", name],
            &env_ref,
        );
        assert!(ok, "cat {name} failed: {stderr}");
        assert_eq!(got, body, "{name} body corrupted after dedup");
    }
}

/// `tzip u s3://... --content-addressed` on an object whose CDR
/// already carries `--write-sha256` extras skips the on-the-fly
/// pre-hash pass and still dedups correctly.
#[test]
fn s3_content_addressed_rebuild_uses_stored_sha256() {
    let tmp = tempfile::tempdir().unwrap();
    let body: Vec<u8> = (0..(256 * 1024u32))
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    fs::create_dir_all(tmp.path().join("corpus")).unwrap();
    fs::write(tmp.path().join("corpus/a.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/b.bin"), &body).unwrap();
    run_tzip_create(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "store",
            "--write-sha256", "-q",
        ],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "--content-addressed"],
        &env_ref,
    );
    assert!(ok, "s3 u --content-addressed failed: {stderr}");
    assert!(
        !stderr.contains("hashing"),
        "pre-hash pass should NOT run when CDR carries SHA-256: {stderr}"
    );
    assert!(
        stderr.contains("s3 dedup"),
        "expected s3 dedup summary, got: {stderr}"
    );

    // Both entries still extract.
    for name in ["corpus/a.bin", "corpus/b.bin"] {
        let (ok, got, stderr) = run_tzip(
            tmp.path(),
            &["cat", "s3://mybucket/out.zip", name],
            &env_ref,
        );
        assert!(ok, "cat {name} failed: {stderr}");
        assert_eq!(got, body, "{name} body corrupted after dedup");
    }
}

/// `tzip u s3://... --content-addressed` on an object with no
/// duplicates and no stale manifests is a no-op — we don't want to
/// burn egress + an MPU to byte-for-byte reupload the object.
#[test]
fn s3_content_addressed_rebuild_noop_when_no_duplicates() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("corpus")).unwrap();
    fs::write(tmp.path().join("corpus/a.txt"), b"alpha\n").unwrap();
    fs::write(tmp.path().join("corpus/b.txt"), b"beta\n").unwrap();
    fs::write(tmp.path().join("corpus/c.txt"), b"gamma\n").unwrap();
    // --content-addressed at create-time stamps SHA-256 without
    // leaving a manifest to re-stamp.
    run_tzip_create(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "store",
            "--content-addressed", "-q",
        ],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let initial_etag = server.current_etag();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "--content-addressed"],
        &env_ref,
    );
    assert!(ok, "s3 u no-op failed: {stderr}");
    assert!(
        stderr.contains("nothing to collapse"),
        "expected no-op summary, got: {stderr}"
    );
    // Object must be untouched — same ETag.
    assert_eq!(
        server.current_etag(),
        initial_etag,
        "no-op must not mutate the object",
    );
}

/// Regression test for the 2026-12-23 data-loss incident:
/// running `tzip u s3://... --content-addressed` on an archive
/// that was ALREADY deduped once must not mutate the object. The
/// first-pass dedup leaves the CDR non-monotonic in `lfh_offset`
/// (multiple entries point at one shared body); the keep-range
/// planner assumed monotonic ordering and produced underflowed
/// byte-range math that corrupted a real 9.78 GB archive down
/// to 1.15 GB. The fix: detect the non-monotonic shape up-front
/// and no-op with a clear message.
#[test]
fn s3_content_addressed_rebuild_idempotent_on_already_deduped_archive() {
    let tmp = tempfile::tempdir().unwrap();
    // Build a corpus with real duplicates so the first pass has
    // something to collapse.
    let body: Vec<u8> = (0..(256 * 1024u32))
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    fs::create_dir_all(tmp.path().join("corpus")).unwrap();
    fs::write(tmp.path().join("corpus/a.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/b.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/c.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/u.txt"), b"unique\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);

    // First pass: real dedup. Leaves the archive with a
    // non-monotonic CDR (duplicates share lfh_offset with their
    // first-occurrence winner).
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "--content-addressed"],
        &env_ref,
    );
    assert!(ok, "first pass failed: {stderr}");
    assert!(
        stderr.contains("s3 dedup"),
        "first pass should actually dedup: {stderr}"
    );
    let etag_after_first = server.current_etag();
    let size_after_first = server.current_body().len();

    // Second pass: must bail out early and leave the object alone.
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &["u", "s3://mybucket/out.zip", "--content-addressed"],
        &env_ref,
    );
    assert!(ok, "second pass must succeed as a no-op: {stderr}");
    assert!(
        stderr.contains("not strictly increasing")
            || stderr.contains("already"),
        "expected idempotent no-op message, got: {stderr}"
    );
    // Object must be bit-for-bit identical after the second pass.
    assert_eq!(
        server.current_etag(),
        etag_after_first,
        "second-pass dedup must not change the object's ETag"
    );
    assert_eq!(
        server.current_body().len(),
        size_after_first,
        "second-pass dedup must not change the object size \
         (size_after_first={size_after_first}, now={})",
        server.current_body().len(),
    );
}

/// `--dedup-dry-run` on the s3 path prints the plan with "would"
/// prefixes and leaves the object untouched.
#[test]
fn s3_content_addressed_dedup_dry_run_reports_without_mutating() {
    let tmp = tempfile::tempdir().unwrap();
    let body: Vec<u8> = (0..(256 * 1024u32))
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    fs::create_dir_all(tmp.path().join("corpus")).unwrap();
    fs::write(tmp.path().join("corpus/a.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/b.bin"), &body).unwrap();
    fs::write(tmp.path().join("corpus/u.txt"), b"unique\n").unwrap();
    run_tzip_create(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let initial_body = fs::read(tmp.path().join("out.zip")).unwrap();
    let server = serve_mock_s3_mpu("mybucket", "out.zip", initial_body);
    let initial_etag = server.current_etag();
    let initial_size = server.current_body().len();

    let env = env_s3(&server);
    let env_ref = env_s3_refs(&env);
    let (ok, _stdout, stderr) = run_tzip(
        tmp.path(),
        &[
            "u", "s3://mybucket/out.zip",
            "--content-addressed", "--dedup-dry-run",
        ],
        &env_ref,
    );
    assert!(ok, "dry-run failed: {stderr}");
    assert!(
        stderr.contains("would collapse"),
        "expected `would collapse` phrase in dry-run output: {stderr}"
    );
    assert!(
        stderr.contains("--dedup-dry-run"),
        "expected dry-run footer: {stderr}"
    );
    assert_eq!(
        server.current_etag(),
        initial_etag,
        "dry-run must not mutate the object ETag",
    );
    assert_eq!(
        server.current_body().len(),
        initial_size,
        "dry-run must not mutate the object size",
    );
}
