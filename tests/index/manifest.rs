//! `.tzip/manifest.v1` round-trip: `tzip create` emits a manifest
//! that enumerates every index sentinel the archive carries;
//! `Archive::manifest()` parses it back.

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
        "tzip {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn make_json_corpus(root: &Path) {
    fs::create_dir_all(root).unwrap();
    for i in 0..6 {
        let status = [200, 404, 500, 200, 500, 200][i];
        let user = ["alice", "bob", "carol"][i % 3];
        let content = format!(
            "{{\"id\":{i},\"status_code\":{status},\"user\":\"{user}\",\"msg\":\"ok operation happened\"}}\n"
        );
        fs::write(root.join(format!("e{:03}.json", i)), content).unwrap();
    }
}

#[test]
fn create_emits_manifest_listing_every_index_component() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_json_corpus(&corpus);

    run_tzip(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "deflate",
            "--index-names",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "--facet",
            ".user",
            "--write-columnar",
            "-q",
        ],
    );

    // Read manifest through the public `Archive` API.
    let arch_path = tmp.path().join("out.zip");
    let mut arch = tzip::zipreader::Archive::open(&arch_path).expect("open archive");
    let manifest = arch.manifest().expect("manifest should be present");
    assert_eq!(manifest.schema(), tzip::manifest::SCHEMA_VERSION);
    assert!(manifest.has_names(), "names index should be listed");
    assert!(manifest.has_terms(), "terms index should be listed");
    assert!(
        manifest.has_columnar(),
        "columnar sidecar should be listed"
    );
    let facet_fields: std::collections::BTreeSet<&str> = manifest.facet_fields().collect();
    assert!(
        facet_fields.contains("status_code"),
        "status_code facet missing: {:?}",
        facet_fields
    );
    assert!(
        facet_fields.contains("user"),
        "user facet missing: {:?}",
        facet_fields
    );
}

#[test]
fn plain_archive_has_no_manifest() {
    // No --index-* flags → archive carries no sentinels → no
    // manifest. `.manifest()` returns None cleanly.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(corpus.join("a.txt"), b"hello\n").unwrap();

    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "-q"],
    );

    let arch_path = tmp.path().join("out.zip");
    let mut arch = tzip::zipreader::Archive::open(&arch_path).expect("open archive");
    assert!(
        arch.manifest().is_none(),
        "plain archive must not emit a manifest",
    );
}

#[test]
fn manifest_decodes_by_tzip_cat() {
    // The manifest is just another ZIP entry — users can `tzip
    // cat` it and get the text form we committed to in
    // src/index/manifest.rs's doc comment. Guards against silent
    // format drift.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_json_corpus(&corpus);
    run_tzip(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "-q",
        ],
    );
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["cat", "out.zip", ".tzip/manifest.v1"])
        .output()
        .expect("run tzip cat");
    assert!(out.status.success(), "cat manifest failed");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("schema = 1"), "schema line missing: {text}");
    assert!(text.contains("terms = 1"), "terms line missing: {text}");
    assert!(
        text.contains("facets.status_code = 1"),
        "facet line missing: {text}"
    );
    // Columnar / names were NOT requested, so those lines
    // should not appear.
    assert!(
        !text.contains("columnar ="),
        "columnar unexpectedly present: {text}"
    );
    assert!(
        !text.contains("names ="),
        "names unexpectedly present: {text}"
    );
}

// ── #188 v2 manifest + `tzip verify` ──────────────────────────────────────

fn tzip_raw(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip")
}

/// `tzip create` emits a `.tzip/manifest.v2.json` sentinel alongside
/// v1; its contents parse as JSON and list every non-manifest
/// sentinel with real offsets.
#[test]
fn create_emits_v2_manifest_with_per_segment_records() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_json_corpus(&corpus);
    run_tzip(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "-q",
        ],
    );

    // v2 sentinel exists.
    let listing = tzip_raw(tmp.path(), &["ls", "out.zip"]);
    assert!(listing.status.success());
    let names = String::from_utf8_lossy(&listing.stdout);
    assert!(
        names.contains(".tzip/manifest.v2.json"),
        "v2 manifest sentinel missing: {names}"
    );

    // Payload is valid JSON with the expected shape.
    let cat = tzip_raw(tmp.path(), &["cat", "out.zip", ".tzip/manifest.v2.json"]);
    assert!(cat.status.success());
    let text = String::from_utf8_lossy(&cat.stdout);
    let v: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("v2 manifest not valid JSON: {e}\n{text}"));
    assert_eq!(v["schema"].as_u64(), Some(2));
    assert_eq!(v["generation"].as_u64(), Some(0));
    let segments = v["segments"].as_array().expect("segments is an array");
    // Should include terms.v1 + facets.v1/status_code (no columnar, no names).
    let names: Vec<&str> = segments
        .iter()
        .map(|s| s["name"].as_str().unwrap_or(""))
        .collect();
    assert!(names.iter().any(|n| *n == ".tzip/terms.v1"),
        "terms segment missing from v2: {names:?}");
    assert!(
        names.iter().any(|n| *n == ".tzip/facets.v1/status_code"),
        "facet segment missing from v2: {names:?}"
    );
    for seg in segments {
        // Every segment must carry a non-zero LFH offset (it comes
        // after the user-data entries) and sensible sizes.
        let off = seg["lfh_offset"].as_u64().expect("lfh_offset int");
        assert!(off > 0, "segment {} has zero lfh_offset", seg["name"]);
        assert!(seg["comp_size"].as_u64().is_some());
        assert!(seg["uncomp_size"].as_u64().is_some());
    }
}

/// `tzip verify` on a freshly-created archive reports OK and exits 0.
#[test]
fn verify_ok_on_fresh_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_json_corpus(&corpus);
    run_tzip(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "-q",
        ],
    );
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    assert!(
        out.status.success(),
        "fresh archive should verify OK: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("OK"), "expected OK line: {stdout}");
}

/// `tzip verify` on an archive without a v2 manifest (none of the
/// indexing flags were passed) is a no-op that exits 0 with a
/// short notice. v2 is advisory — archives that predate it or
/// don't opt into any indexing must still verify.
#[test]
fn verify_noop_on_archive_without_v2_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_json_corpus(&corpus);
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "-q"],
    );
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("nothing to check"),
        "expected no-v2 nothing-to-check notice: {stdout}"
    );
}

/// Tamper the v2 manifest in-place so one claimed `lfh_offset`
/// no longer matches the archive's CDR, then `tzip verify` must
/// detect the drift and exit 1. Exercises the MOVED-sentinel path
/// end-to-end.
///
/// We edit the manifest's body bytes directly inside the archive
/// file: the v2 sentinel is stored uncompressed + unencrypted, so a
/// same-length byte substitution preserves the archive's CDR
/// offsets. Using `tzip u` instead would let tzip rebuild the
/// archive and rewrite the sentinel to match, defeating the test.
#[test]
fn verify_detects_tampered_manifest_offset() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_json_corpus(&corpus);
    run_tzip(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "corpus",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "-q",
        ],
    );

    // Pull the current manifest payload to learn one real lfh_offset.
    let cat = tzip_raw(tmp.path(), &["cat", "out.zip", ".tzip/manifest.v2.json"]);
    let body = String::from_utf8_lossy(&cat.stdout);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let real_off = v["segments"][0]["lfh_offset"].as_u64().unwrap();
    let real_needle = format!("\"lfh_offset\": {}", real_off);
    // Build a same-length replacement. Any number of the same width
    // that's unlikely to match the archive's real layout works.
    let fake_off = real_off.wrapping_add(10u64.pow(real_off.to_string().len() as u32 - 1));
    let fake_str = format!("{:0>width$}", fake_off, width = real_off.to_string().len());
    let fake_needle = format!("\"lfh_offset\": {}", fake_str);
    assert_eq!(real_needle.len(), fake_needle.len());

    let archive_path = tmp.path().join("out.zip");
    let mut archive_bytes = fs::read(&archive_path).unwrap();
    let idx = archive_bytes
        .windows(real_needle.len())
        .position(|w| w == real_needle.as_bytes())
        .expect("real lfh_offset substring not found in archive bytes");
    archive_bytes[idx..idx + fake_needle.len()]
        .copy_from_slice(fake_needle.as_bytes());
    fs::write(&archive_path, &archive_bytes).unwrap();

    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    assert!(
        !out.status.success(),
        "tampered manifest must verify as non-OK: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("MOVED"),
        "expected MOVED finding in output: {stdout}"
    );
}

// ── #199 tzip u bumps the manifest generation ─────────────────────────────

fn read_v2_generation(cwd: &Path, archive: &str) -> u64 {
    let out = tzip_raw(cwd, &["cat", archive, ".tzip/manifest.v2.json"]);
    assert!(out.status.success(), "cat manifest failed: {}",
        String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("v2 payload not JSON: {e}"));
    v["generation"].as_u64().expect("generation is u64")
}

/// Append-mode `tzip u` deliberately does NOT refresh the v2
/// manifest (dropping it mid-archive would shift CDR positions
/// and break any kept `.tzip/names.v1` MPH that points into them —
/// see #201 rationale). The generation stays at the parent's; the
/// user gets a warning on stderr pointing at `--atomic`.
#[test]
fn tzip_u_append_preserves_parent_manifest_and_warns() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-terms", "*.json", "-q",
        ],
    );
    assert_eq!(read_v2_generation(tmp.path(), "out.zip"), 0);

    // Append a single new entry — pure-add, triggers append mode.
    fs::write(tmp.path().join("extra.json"), b"{\"id\":99}\n").unwrap();
    let out = tzip_raw(
        tmp.path(),
        &["u", "out.zip", "extra.json", "--index-terms", "*.json"],
    );
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("append mode does not refresh the v2 manifest"),
        "expected stale-manifest warning on stderr: {stderr}"
    );
    assert!(
        stderr.contains("--atomic"),
        "warning should point the operator at --atomic: {stderr}"
    );

    // Generation stays at 0 — the parent manifest was carried
    // through unchanged.
    assert_eq!(
        read_v2_generation(tmp.path(), "out.zip"),
        0,
        "append must not bump generation"
    );
}

/// Rebuild-mode `tzip u` (triggered by `--atomic`, `--sort`,
/// `--delete`, or a name-collision replace) also bumps the
/// generation.
#[test]
fn tzip_u_rebuild_bumps_manifest_generation() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-names", "-q",
        ],
    );
    assert_eq!(read_v2_generation(tmp.path(), "out.zip"), 0);

    // `--atomic` forces rebuild mode even on a pure-add workload.
    fs::write(tmp.path().join("new.json"), b"{\"n\":1}\n").unwrap();
    run_tzip(
        tmp.path(),
        &["u", "out.zip", "new.json", "--index-names", "--atomic", "-q"],
    );
    assert_eq!(
        read_v2_generation(tmp.path(), "out.zip"),
        1,
        "rebuild-mode `tzip u` did not bump generation"
    );
}

/// After a rebuild-mode `tzip u` the fresh manifest still verifies
/// — generation bumped, segment table reflects the new CDR layout.
/// Append mode leaves the manifest stale (`--atomic` forces
/// rebuild, see `verify_detects_stale_manifest_after_append`).
#[test]
fn verify_still_ok_after_rebuild_tzip_u() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-names", "-q",
        ],
    );
    fs::write(tmp.path().join("extra.json"), b"{\"n\":42}\n").unwrap();
    run_tzip(
        tmp.path(),
        &[
            "u", "out.zip", "extra.json",
            "--index-names", "--atomic", "-q",
        ],
    );
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    assert!(
        out.status.success(),
        "verify must stay OK after rebuild `tzip u --atomic`: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("generation 1"),
        "verify OK line should name the bumped generation: {stdout}"
    );
}

// ── #197 content-hash tamper detection ────────────────────────────────────

/// `tzip verify` on a freshly built archive reports each segment's
/// body SHA-256 as matching: no HASH_MISMATCH finding, exit 0.
#[test]
fn verify_hash_pass_ok_on_fresh_archive() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-terms", "*.json", "-q",
        ],
    );
    // Default verify runs the hash pass.
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    assert!(
        out.status.success(),
        "verify must stay OK with hash pass on fresh archive: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// In-place flip of a byte inside a sentinel body — same CDR layout,
/// same offsets, but the body no longer hashes to the manifest's
/// claim. Default `tzip verify` MUST detect this. `--fast` is
/// expected to pass (that's exactly what the flag opts out of).
#[test]
fn verify_detects_in_place_body_tamper_default_strict_fast_skips() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "store",
            "--index-terms", "*.json", "-q",
        ],
    );

    // Flip a byte inside the stored (uncompressed, unencrypted)
    // terms.v1 body. The TZTI magic is its first 4 bytes; flipping
    // a byte a few positions in lands in the MPH blob.
    let archive = tmp.path().join("out.zip");
    let mut bytes = fs::read(&archive).unwrap();
    let i = bytes
        .windows(4)
        .position(|w| w == b"TZTI")
        .expect("TZTI magic should exist in the archive");
    bytes[i + 5] ^= 0xff;
    fs::write(&archive, &bytes).unwrap();

    // Default: detects.
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    assert!(
        !out.status.success(),
        "default verify must fail on tampered body"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("HASH_MISMATCH"),
        "expected HASH_MISMATCH finding on tampered body: {stdout}"
    );

    // --fast: doesn't hash, so it passes.
    let out = tzip_raw(tmp.path(), &["verify", "--fast", "out.zip"]);
    assert!(
        out.status.success(),
        "--fast must skip the hash check and pass even on tampered body"
    );
}

/// Verify end-to-end: the v2 manifest actually carries a sha256 for
/// each emitted sentinel. Pre-#197 archives had empty hashes.
#[test]
fn v2_manifest_carries_body_sha256_for_each_segment() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-terms", "*.json", "--facet", ".status_code", "-q",
        ],
    );
    let out = tzip_raw(tmp.path(), &["cat", "out.zip", ".tzip/manifest.v2.json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for seg in v["segments"].as_array().unwrap() {
        let name = seg["name"].as_str().unwrap();
        let h = seg["body_sha256"].as_str().unwrap_or("");
        assert_eq!(
            h.len(),
            64,
            "segment {} must carry a 64-char hex sha256; got {:?}",
            name, h
        );
        assert!(
            h.chars().all(|c| c.is_ascii_hexdigit()),
            "segment {} sha256 must be lowercase hex: {h}",
            name
        );
    }
}

/// Append-mode `tzip u` leaves the manifest stale on purpose. We
/// document that by asserting `tzip verify` reports the EXTRA
/// finding for the new segment the append wrote.
#[test]
fn verify_detects_stale_manifest_after_append() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-terms", "*.json", "-q",
        ],
    );
    fs::write(tmp.path().join("extra.json"), b"{\"n\":42}\n").unwrap();
    run_tzip(
        tmp.path(),
        &["u", "out.zip", "extra.json", "--index-terms", "*.json", "-q"],
    );
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    assert!(
        !out.status.success(),
        "stale manifest after append must verify as non-OK"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("EXTRA"),
        "expected EXTRA finding for the new append segment: {stdout}"
    );
}

/// #198: when `tzip u` appends new user entries WITHOUT re-indexing
/// (no `--index-terms` on the update), the parent manifest's term
/// index covers the original entries but not the new ones. `tzip
/// verify` should report a STALE finding for the sidecar, exit 0,
/// and name how many entries aren't covered.
#[test]
fn verify_reports_stale_sidecar_after_append_without_reindex() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-terms", "*.json", "-q",
        ],
    );
    fs::write(tmp.path().join("extra.json"), b"{\"n\":42}\n").unwrap();
    // No --index-terms on the update: nothing new to extract or emit.
    run_tzip(tmp.path(), &["u", "out.zip", "extra.json", "-q"]);
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("STALE sentinel .tzip/terms.v1"),
        "expected STALE finding for parent terms sidecar: stdout={stdout}"
    );
    assert!(
        stdout.contains("not indexed"),
        "STALE line should name the uncovered entries: stdout={stdout}"
    );
    // STALE is informational: verify still exits 0 when it's the
    // only finding class.
    assert!(
        out.status.success(),
        "STALE alone must not fail verify: stdout={stdout} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `tzip create` doesn't emit a STALE finding — every sidecar
/// covers exactly the user entries present at create time.
#[test]
fn verify_reports_no_stale_findings_on_fresh_create() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &[
            "create", "out.zip", "corpus", "-m", "deflate",
            "--index-terms", "*.json", "-q",
        ],
    );
    let out = tzip_raw(tmp.path(), &["verify", "out.zip"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("STALE"),
        "fresh create should have no STALE findings: {stdout}"
    );
    assert!(out.status.success());
}
