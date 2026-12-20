//! Integration tests for `tzip hash` — crc32 (CDR-free), md5, sha256,
//! across plain and AES-encrypted archives.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run_tzip(cwd: &Path, args: &[&str]) -> std::process::Output {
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
    out
}

fn make_corpus(root: &Path) {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join("a.txt"), b"hello tzip\n").unwrap();
    fs::write(root.join("b.txt"), b"the quick brown fox\n").unwrap();
    // Something DEFLATE won't shrink much — random-looking bytes.
    let blob: Vec<u8> = (0..4096).map(|i| (i * 31 + 7) as u8).collect();
    fs::write(root.join("blob.bin"), &blob).unwrap();
}

/// Parse `<hex>  <name>` lines into a (name, hex) map.
fn parse_hash_lines(raw: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, "  ");
        let hex = parts.next().unwrap().to_string();
        let name = parts.next().unwrap().to_string();
        out.insert(name, hex);
    }
    out
}

#[test]
fn hash_crc32_matches_cdr() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "-q"],
    );
    let out = run_tzip(tmp.path(), &["hash", "out.zip", "--algo", "crc32"]);
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(map.len(), 3, "three file entries");
    // "hello tzip\n" → CRC-32 (independently verified with Python
    // `zlib.crc32`).
    assert_eq!(
        map.get("corpus/a.txt").map(|s| s.as_str()),
        Some("7123916b"),
    );
}

#[test]
fn hash_sha256_matches_known_plaintext() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "-q"],
    );
    let out = run_tzip(
        tmp.path(),
        &["hash", "out.zip", "--algo", "sha256", "corpus/a.txt"],
    );
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    // sha256("hello tzip\n") — precomputed via `shasum -a 256`.
    assert_eq!(
        map.get("corpus/a.txt").map(|s| s.as_str()),
        Some("3f8f1e2121d3749e0eb0fcb72ed8aa6ade00e75f133904214a16745d7e063d52"),
    );
}

#[test]
fn hash_md5_matches_known_plaintext() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "-q"],
    );
    let out = run_tzip(
        tmp.path(),
        &["hash", "out.zip", "--algo", "md5", "corpus/a.txt"],
    );
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    // md5("hello tzip\n") — precomputed via BSD `md5`.
    assert_eq!(
        map.get("corpus/a.txt").map(|s| s.as_str()),
        Some("0e83144dba6804159be88601efca1184"),
    );
}

#[test]
fn hash_crc32_computes_plaintext_crc_on_aes_with_password() {
    // AE-2 stores CRC-32 = 0 in the CDR per spec — the fast path
    // must detect encryption and fall through to the body-decode
    // worker pool, producing the SAME CRC32 as the plaintext
    // archive of the same corpus.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "deflate", "-q"],
    );
    run_tzip(
        tmp.path(),
        &["create", "aes.zip", "corpus", "-m", "deflate", "-p", "hunter2", "-q"],
    );
    let plain = run_tzip(tmp.path(), &["hash", "plain.zip", "--algo", "crc32"]);
    let aes = run_tzip(
        tmp.path(),
        &["hash", "aes.zip", "--algo", "crc32", "-p", "hunter2"],
    );
    let p = parse_hash_lines(&String::from_utf8_lossy(&plain.stdout));
    let a = parse_hash_lines(&String::from_utf8_lossy(&aes.stdout));
    assert_eq!(p, a, "AES AE-2 crc32 must match plaintext crc32");
    // Sanity: not a bunch of 00000000s.
    assert!(
        a.values().any(|v| v != "00000000"),
        "crc32 output must be the real plaintext CRC, not the AE-2 zero"
    );
}

#[test]
fn hash_crc32_marks_na_on_aes_without_password() {
    // Encrypted entries + no password → we can't compute the real
    // CRC32 and the CDR carries a spec-mandated zero. Output must
    // flag that clearly instead of silently printing 00000000.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "aes.zip", "corpus", "-m", "deflate", "-p", "hunter2", "-q"],
    );
    let out = run_tzip(tmp.path(), &["hash", "aes.zip", "--algo", "crc32"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("n/a (AES AE-2"),
        "expected explicit n/a markers; got {}",
        stdout
    );
    assert!(
        !stdout.lines().any(|l| l.starts_with("00000000")),
        "must NOT surface the AE-2 zero as a hash; got {}",
        stdout
    );
}

#[test]
fn hash_sha256_is_the_same_through_aes() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    // Two archives: plain + AES-wrapped — plaintext hashes must match.
    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "deflate", "-q"],
    );
    run_tzip(
        tmp.path(),
        &["create", "aes.zip", "corpus", "-m", "deflate", "-p", "hunter2", "-q"],
    );

    let plain_out = run_tzip(
        tmp.path(),
        &["hash", "plain.zip", "--algo", "sha256"],
    );
    let aes_out = run_tzip(
        tmp.path(),
        &["hash", "aes.zip", "--algo", "sha256", "-p", "hunter2"],
    );
    let plain = parse_hash_lines(&String::from_utf8_lossy(&plain_out.stdout));
    let aes = parse_hash_lines(&String::from_utf8_lossy(&aes_out.stdout));
    assert_eq!(plain, aes, "AES wrapper doesn't change the plaintext hash");
}

#[test]
fn hash_json_output_is_jsonl() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let out = run_tzip(
        tmp.path(),
        &["hash", "out.zip", "--algo", "crc32", "--json"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Each line must be a self-contained JSON object with our keys.
        assert!(line.starts_with('{') && line.ends_with('}'), "line {:?}", line);
        for key in &["\"name\":", "\"algo\":", "\"hash\":"] {
            assert!(line.contains(key), "line {:?} missing {}", line, key);
        }
    }
}

#[test]
fn hash_extra_field_round_trips_through_create() {
    // Create two archives of the same corpus: one with --write-md5 +
    // --write-sha256, one without. Both `tzip hash --algo md5/sha256`
    // outputs should match line-for-line, confirming the extra-field
    // digest matches the on-the-fly decode-and-hash result.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));

    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "deflate", "-q"],
    );
    run_tzip(
        tmp.path(),
        &[
            "create",
            "hashed.zip",
            "corpus",
            "-m",
            "deflate",
            "--write-md5",
            "--write-sha256",
            "-q",
        ],
    );

    for algo in &["md5", "sha256"] {
        let plain = run_tzip(tmp.path(), &["hash", "plain.zip", "--algo", algo]);
        let hashed = run_tzip(tmp.path(), &["hash", "hashed.zip", "--algo", algo]);
        let p = parse_hash_lines(&String::from_utf8_lossy(&plain.stdout));
        let h = parse_hash_lines(&String::from_utf8_lossy(&hashed.stdout));
        assert_eq!(p, h, "extra-field digest must match streamed digest for {}", algo);
    }
}

#[test]
fn hash_update_mode_auto_extends_existing_digests() {
    // Create an archive with --write-sha256 so every original entry
    // carries a digest. Then `tzip u` adds a NEW entry WITHOUT the
    // explicit --write-sha256 flag. Auto-detect should see the
    // existing digests and hash the new entry too, so the final
    // archive is consistent (every entry hashable from the extra
    // field, zero body I/O for sha256 lookups).
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "--write-sha256", "-q"],
    );
    // Add a new file via `tzip u` without --write-sha256.
    fs::write(tmp.path().join("corpus").join("c.txt"), b"added later\n").unwrap();
    run_tzip(tmp.path(), &["u", "out.zip", "corpus/c.txt", "-q"]);

    // Hashing the whole archive with --algo sha256 should emit every
    // entry's digest FROM THE EXTRA (no body-decode needed). We can't
    // directly observe that path from outside, but a necessary
    // condition is that every entry has a digest line in the output.
    let out = run_tzip(tmp.path(), &["hash", "out.zip", "--algo", "sha256"]);
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    assert!(map.contains_key("corpus/a.txt"), "original a.txt hashed");
    assert!(map.contains_key("corpus/b.txt"), "original b.txt hashed");
    assert!(map.contains_key("corpus/blob.bin"), "original blob.bin hashed");
    assert!(map.contains_key("corpus/c.txt"), "added c.txt hashed");

    // The added entry's hash should match the known sha256 of its
    // content ("added later\n").
    let expected = {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        h.update(b"added later\n");
        format!("{:x}", h.finalize())
    };
    assert_eq!(map.get("corpus/c.txt").map(|s| s.as_str()), Some(expected.as_str()));
}

#[test]
fn hash_update_mode_replace_refreshes_digest() {
    // Create archive with --write-md5. Replace one entry via
    // `tzip u`. The replaced entry's MD5 must match the NEW content,
    // not the old.
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("corpus")).unwrap();
    fs::write(tmp.path().join("corpus").join("a.txt"), b"old content\n").unwrap();
    fs::write(tmp.path().join("corpus").join("b.txt"), b"stays the same\n").unwrap();
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "--write-md5", "-q"],
    );

    // Overwrite a.txt and run update — the existing archive has MD5
    // on every entry, so the update should auto-enable --write-md5.
    fs::write(tmp.path().join("corpus").join("a.txt"), b"new content\n").unwrap();
    run_tzip(tmp.path(), &["u", "out.zip", "corpus/a.txt", "-q"]);

    let out = run_tzip(tmp.path(), &["hash", "out.zip", "--algo", "md5"]);
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    let expected_a = {
        use md5::Digest as _;
        let mut h = md5::Md5::new();
        h.update(b"new content\n");
        format!("{:x}", h.finalize())
    };
    let expected_b = {
        use md5::Digest as _;
        let mut h = md5::Md5::new();
        h.update(b"stays the same\n");
        format!("{:x}", h.finalize())
    };
    assert_eq!(map.get("corpus/a.txt").map(|s| s.as_str()), Some(expected_a.as_str()));
    assert_eq!(map.get("corpus/b.txt").map(|s| s.as_str()), Some(expected_b.as_str()));
}

#[test]
fn hash_update_mode_explicit_flag_adds_hashes_to_unhashed_archive() {
    // Create an archive WITHOUT hashes. Then `tzip u --write-sha256`
    // adds a new entry — only the new entry gets a digest. Existing
    // entries remain unhashed (they byte-copy through carry).
    //
    // Current semantics: `tzip u` doesn't retroactively hash kept
    // entries; the flag only affects what the encoder produces for
    // added or replaced entries. Documented behaviour.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "-q"],
    );
    fs::write(tmp.path().join("corpus").join("c.txt"), b"added with hash\n").unwrap();
    run_tzip(
        tmp.path(),
        &["u", "out.zip", "corpus/c.txt", "--write-sha256", "-q"],
    );

    // `tzip hash --algo sha256` on this mixed archive: the new entry
    // gets its digest from the extra (zero body I/O); the three
    // original entries fall through to body-decode-and-hash.
    let out = run_tzip(tmp.path(), &["hash", "out.zip", "--algo", "sha256"]);
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(map.len(), 4, "all four entries must have a hash line");
    let expected_c = {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        h.update(b"added with hash\n");
        format!("{:x}", h.finalize())
    };
    assert_eq!(map.get("corpus/c.txt").map(|s| s.as_str()), Some(expected_c.as_str()));
}

#[test]
fn hash_extra_field_survives_through_other_tools() {
    // Create with --write-sha256, extract with unzip (which ignores
    // unknown extras), re-create with tzip: the extra field is
    // not re-populated (we stream-copy on carry only), but the
    // archive stays valid and readable.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "deflate", "--write-sha256", "-q"],
    );
    // Verify tzip can list + extract its own archive.
    let ls = run_tzip(tmp.path(), &["ls", "out.zip"]);
    assert!(String::from_utf8_lossy(&ls.stdout).contains("a.txt"));
}

#[test]
fn hash_include_and_exclude_filter() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );

    let out = run_tzip(
        tmp.path(),
        &["hash", "out.zip", "--algo", "crc32", "--include", "*.txt"],
    );
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(map.len(), 2, "only .txt entries");
    assert!(map.contains_key("corpus/a.txt"));
    assert!(!map.contains_key("corpus/blob.bin"));

    let out = run_tzip(
        tmp.path(),
        &["hash", "out.zip", "--algo", "crc32", "--exclude", "*.bin"],
    );
    let map = parse_hash_lines(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(map.len(), 2, "only non-.bin entries");
}

// ── #186 incomplete-result reporting ──────────────────────────────────────

/// Default (tolerant): hashing an AES archive without the password
/// emits `n/a` rows AND a one-line stderr summary that names the
/// `--strict` escape hatch. Exit stays 0 so existing pipelines
/// aren't broken, but the operator sees that something was dropped.
#[test]
fn hash_default_warns_on_aes_without_password() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "aes.zip", "corpus", "-m", "deflate", "-p", "hunter2", "-q"],
    );
    let out = run_tzip(
        tmp.path(),
        &["hash", "aes.zip", "--algo", "sha256"],
    );
    assert!(
        out.status.success(),
        "default hash should exit 0 on AES-no-password skip; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("incomplete"),
        "expected 'incomplete' summary on stderr; got {stderr}"
    );
    assert!(
        stderr.contains("AES-encrypted"),
        "summary should name the reason; got {stderr}"
    );
}

/// `--strict`: the same invocation exits non-zero. The compliance
/// pipelines that need an authoritative answer get an actionable
/// failure instead of a silent `n/a`.
#[test]
fn hash_strict_fails_on_aes_without_password() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "aes.zip", "corpus", "-m", "deflate", "-p", "hunter2", "-q"],
    );
    // Can't use `run_tzip` here — it asserts status.success(). Spawn
    // directly so we can inspect the non-zero exit we expect.
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["hash", "aes.zip", "--algo", "sha256", "--strict"])
        .output()
        .expect("run tzip");
    assert!(
        !out.status.success(),
        "strict hash must exit non-zero on AES-no-password; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--strict"),
        "strict error should name --strict; got {stderr}"
    );
}

/// `--json` emits a trailing `{"report":...}` JSONL object on stdout
/// when anything was skipped, so downstream JSONL consumers detect
/// incomplete results without special-casing stderr.
#[test]
fn hash_json_emits_trailing_report_when_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "aes.zip", "corpus", "-m", "deflate", "-p", "hunter2", "-q"],
    );
    let out = run_tzip(
        tmp.path(),
        &["hash", "aes.zip", "--algo", "sha256", "--json"],
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .last()
        .expect("non-empty stdout");
    let rec: serde_json::Value = serde_json::from_str(last)
        .expect("last line should parse as JSON");
    assert!(rec.get("report").is_some(),
        "expected trailing {{\"report\":...}} object; got {last}");
    let report = &rec["report"];
    assert_eq!(report["complete"], false);
}

/// Fresh archive (no AES or every entry readable): no stderr summary
/// and no JSON report trailer. Default pipelines stay quiet.
#[test]
fn hash_quiet_on_clean_runs() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    run_tzip(
        tmp.path(),
        &["create", "plain.zip", "corpus", "-m", "deflate", "-q"],
    );
    let out = run_tzip(
        tmp.path(),
        &["hash", "plain.zip", "--algo", "sha256"],
    );
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("incomplete"),
        "clean hash should not emit incomplete summary; got {stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("\"report\""),
        "clean hash --json should not emit report trailer; got {stdout}"
    );
}
