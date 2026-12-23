//! #252 `tzip u --rewrap` body-preserving v1 → v2 PQC migration.
//!
//! Exercises the full CLI path: synthesise a legacy v1-format archive
//! via the `#[doc(hidden)]` `build_wrapped_entry_v1_for_test` helper
//! (writers in production always emit v2), run `tzip u --rewrap
//! --identity --recipient`, then check the output:
//!
//! - every entry's wrap extra is v2 (has fingerprints)
//! - `tzip cat --identity` round-trips to the original body
//! - mismatched identity errors loudly
//! - already-v2 input exits 2 with a specific message
//! - .tzip/sig.v1 signature sentinel gets dropped
//! - s3://... + --rewrap is refused up front

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use tzip::pqc::read_hybrid_pub_file;
use tzip::zipreader::Archive;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run(cwd: &Path, args: &[&str]) -> (bool, i32, String, String) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn tzip");
    (
        out.status.success(),
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn must_succeed(cwd: &Path, args: &[&str], ctx: &str) -> String {
    let (ok, _code, stdout, stderr) = run(cwd, args);
    assert!(
        ok,
        "{ctx} failed\n  args: {args:?}\n  stdout: {stdout}\n  stderr: {stderr}"
    );
    stdout
}

fn keygen_hybrid(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let pub_p = dir.join(format!("{name}.pub"));
    let priv_p = dir.join(format!("{name}.key"));
    must_succeed(
        dir,
        &[
            "keygen",
            "--pq-hybrid",
            "-q",
            pub_p.to_str().unwrap(),
            priv_p.to_str().unwrap(),
        ],
        "keygen",
    );
    (pub_p, priv_p)
}

/// Synthesise a v1-format archive with N entries wrapped for a single
/// recipient. Writers always emit v2 in production, so this test helper
/// drives `build_wrapped_entry_v1_for_test` + `ZipWriter` directly.
fn write_v1_archive(archive: &Path, recipient_pub: &Path, entries: &[(&str, &[u8])]) {
    use std::fs::File;
    use tzip::pqc::build_wrapped_entry_v1_for_test;
    use tzip::zipwriter::{EncodedEntry, ZipWriter};

    let pk = read_hybrid_pub_file(recipient_pub).expect("load recipient pub");
    let f = File::create(archive).expect("create archive file");
    let mut zw = ZipWriter::new(f);
    for (idx, (name, body)) in entries.iter().enumerate() {
        let crc = crc32fast::hash(body);
        let (ciphertext, v1_extra) = build_wrapped_entry_v1_for_test(
            std::slice::from_ref(&pk),
            0,
            crc,
            body.len() as u64,
            body,
        )
        .expect("build v1 wrap");
        zw.write_entry(EncodedEntry {
            index: idx as u64,
            name: (*name).to_string(),
            body: ciphertext,
            uncompressed_size: body.len() as u64,
            crc32: crc,
            method_on_wire: 65532,
            inner_method: 0,
            encrypted: true,
            gp_bit1: false,
            version_needed: 20,
            mtime: (0, 0),
            external_attr: 0,
            md5_digest: None,
            sha256_digest: None,
            index_terms: None,
            facet_body: None,
            pdf_pages: None,
            pq_wrap: Some(v1_extra),
        })
        .expect("write v1 entry");
    }
    zw.finish().expect("finish");
}

fn wrap_version(archive: &Path, name: &str) -> u8 {
    let arch = Archive::open(archive).expect("open");
    for e in arch.iter_entries() {
        if e.name == name {
            let blob = e.pq_wrap.as_ref().expect("pq_wrap present");
            return blob[0];
        }
    }
    panic!("entry {} missing", name);
}

#[test]
fn rewrap_v1_archive_round_trip_decodes_under_new_recipients() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let (bob_pub, bob_priv) = keygen_hybrid(dir, "bob");
    let (_carol_pub, _carol_priv) = keygen_hybrid(dir, "carol");

    let arch = dir.join("legacy.zip");
    let body_a = b"body of alpha\n";
    let body_b = b"body of beta - a bit longer so we see\n";
    write_v1_archive(&arch, &alice_pub, &[("alpha.txt", body_a), ("beta.txt", body_b)]);
    assert_eq!(wrap_version(&arch, "alpha.txt"), 1);

    // Rewrap: alice decapsulates v1, archive comes out wrapped for
    // {alice, bob}.
    must_succeed(
        dir,
        &[
            "u",
            arch.to_str().unwrap(),
            "--rewrap",
            "--identity", alice_priv.to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
            "--recipient", bob_pub.to_str().unwrap(),
            "-q",
        ],
        "tzip u --rewrap",
    );

    // Both entries are now v2.
    assert_eq!(wrap_version(&arch, "alpha.txt"), 2);
    assert_eq!(wrap_version(&arch, "beta.txt"), 2);

    // Bob (new recipient) can decrypt — proves body ciphertext +
    // CEK survived the rewrap.
    for (name, expected) in [("alpha.txt", &body_a[..]), ("beta.txt", &body_b[..])] {
        let stdout = must_succeed(
            dir,
            &[
                "cat",
                arch.to_str().unwrap(),
                name,
                "--identity",
                bob_priv.to_str().unwrap(),
            ],
            "tzip cat --identity bob",
        );
        assert_eq!(stdout.as_bytes(), expected, "cat body mismatch for {name}");
    }
}

#[test]
fn rewrap_already_v2_archive_exits_2() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let payload = dir.join("payload.txt");
    fs::write(&payload, b"already v2\n").unwrap();
    let arch = dir.join("v2.zip");
    // tzip create always emits v2 wraps.
    must_succeed(
        dir,
        &[
            "create",
            arch.to_str().unwrap(),
            "payload.txt",
            "--recipient", alice_pub.to_str().unwrap(),
            "-q",
        ],
        "tzip create --recipient (v2)",
    );
    assert_eq!(wrap_version(&arch, "payload.txt"), 2);

    // Rewrap should refuse with exit code 2 (nothing to do).
    let (ok, code, _stdout, stderr) = run(
        dir,
        &[
            "u",
            arch.to_str().unwrap(),
            "--rewrap",
            "--identity", alice_priv.to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
        ],
    );
    assert!(!ok, "expected non-zero exit, got ok");
    assert_eq!(code, 2, "expected REWRAP_NO_V1_EXIT=2, got {code}; stderr: {stderr}");
    assert!(
        stderr.contains("no v1-format PQC entries"),
        "expected 'no v1-format PQC entries' message, got: {stderr}"
    );
}

#[test]
fn rewrap_with_wrong_identity_fails_loudly() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, _alice_priv) = keygen_hybrid(dir, "alice");
    let (_mallory_pub, mallory_priv) = keygen_hybrid(dir, "mallory");

    let arch = dir.join("wrap-under-alice.zip");
    write_v1_archive(&arch, &alice_pub, &[("x.txt", b"x\n")]);

    // Mallory's identity can't decapsulate alice's wrap.
    let (ok, _code, _stdout, stderr) = run(
        dir,
        &[
            "u",
            arch.to_str().unwrap(),
            "--rewrap",
            "--identity", mallory_priv.to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
        ],
    );
    assert!(!ok, "expected failure with wrong identity");
    assert!(
        stderr.contains("could unwrap the CEK") || stderr.contains("rewrap"),
        "expected unwrap failure message, got: {stderr}"
    );
}

#[test]
fn rewrap_rejects_s3_url_without_network() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");

    // The dispatcher should bail before any S3 call.
    let (ok, _code, _stdout, stderr) = run(
        dir,
        &[
            "u",
            "s3://bucket/nope.zip",
            "--rewrap",
            "--identity", alice_priv.to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
        ],
    );
    assert!(!ok, "expected failure on s3:// URL");
    assert!(
        stderr.contains("not yet supported on remote") || stderr.contains("#254"),
        "expected remote-unsupported message, got: {stderr}"
    );
}

#[test]
fn rewrap_drops_signature_sentinel_and_warns() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let (bob_pub, _bob_priv) = keygen_hybrid(dir, "bob");

    let arch = dir.join("legacy-signed.zip");
    write_v1_archive(&arch, &alice_pub, &[("doc.txt", b"doc body\n")]);

    // Inject a fake .tzip/sig.v1 sentinel into the archive so the
    // rewrap warning path fires. Writing via the same ZipWriter
    // route the production signer uses would require a signing key
    // and a root-hash compute — overkill for a sentinel-presence
    // check. Instead, re-pack with `tzip sign` (adds a real
    // signature sentinel) — simpler to drive from the CLI.
    //
    // Actually tzip sign operates on archives; let's just add a
    // junk .tzip/sig.v1 entry using ZipWriter directly.
    append_junk_sig_sentinel(&arch);
    let before: Vec<String> = Archive::open(&arch)
        .unwrap()
        .iter_entries()
        .map(|e| e.name.clone())
        .collect();
    assert!(
        before.iter().any(|n| n == ".tzip/sig.v1"),
        "test setup: expected .tzip/sig.v1 in archive, got {:?}",
        before
    );

    let (ok, _code, _stdout, stderr) = run(
        dir,
        &[
            "u",
            arch.to_str().unwrap(),
            "--rewrap",
            "--identity", alice_priv.to_str().unwrap(),
            "--recipient", bob_pub.to_str().unwrap(),
        ],
    );
    assert!(ok, "rewrap should succeed, stderr: {stderr}");
    assert!(
        stderr.contains("signature") && stderr.to_lowercase().contains("invalidate"),
        "expected signature-invalidated warning, got: {stderr}"
    );
    let after: Vec<String> = Archive::open(&arch)
        .unwrap()
        .iter_entries()
        .map(|e| e.name.clone())
        .collect();
    assert!(
        !after.iter().any(|n| n == ".tzip/sig.v1"),
        ".tzip/sig.v1 should be gone after rewrap, got {:?}",
        after
    );
}

fn append_junk_sig_sentinel(archive: &Path) {
    // Re-open, rewrite with the extra entry. Simpler than appending
    // via LFH/CDR math.
    use std::fs::File;
    use tzip::zipwriter::{EncodedEntry, ZipWriter};

    #[allow(clippy::type_complexity)] // Test-local tuple: (name, body, maybe wrap, dos-mtime).
    let existing: Vec<(String, Vec<u8>, Option<Vec<u8>>, u16)> = {
        let mut arch = Archive::open(archive).unwrap();
        let count = arch.len();
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let _ = arch.lfh_total_size_of(i);
            let re = arch.iter_entries().nth(i).unwrap().clone();
            let body_off = re.lfh_offset + re.lfh_total_size as u64;
            let mut f = File::open(archive).unwrap();
            use std::io::{Read, Seek, SeekFrom};
            f.seek(SeekFrom::Start(body_off)).unwrap();
            let mut body = vec![0u8; re.comp_size as usize];
            f.read_exact(&mut body).unwrap();
            out.push((re.name.clone(), body, re.pq_wrap.clone(), re.inner_method));
        }
        out
    };

    let f = File::create(archive).unwrap();
    let mut zw = ZipWriter::new(f);
    for (i, (name, body, pq_wrap, inner)) in existing.into_iter().enumerate() {
        let crc = crc32fast::hash(&body);
        zw.write_entry(EncodedEntry {
            index: i as u64,
            name,
            uncompressed_size: body.len() as u64,
            body,
            crc32: crc,
            method_on_wire: if pq_wrap.is_some() { 65532 } else { 0 },
            inner_method: inner,
            encrypted: pq_wrap.is_some(),
            gp_bit1: false,
            version_needed: 20,
            mtime: (0, 0),
            external_attr: 0,
            md5_digest: None,
            sha256_digest: None,
            index_terms: None,
            facet_body: None,
            pdf_pages: None,
            pq_wrap,
        })
        .unwrap();
    }
    // Add a placeholder sig sentinel with junk body.
    let junk = b"junk sig payload\n".to_vec();
    zw.write_entry(EncodedEntry {
        index: 9999,
        name: ".tzip/sig.v1".to_string(),
        uncompressed_size: junk.len() as u64,
        crc32: crc32fast::hash(&junk),
        body: junk,
        method_on_wire: 0,
        inner_method: 0,
        encrypted: false,
        gp_bit1: false,
        version_needed: 20,
        mtime: (0, 0),
        external_attr: 0,
        md5_digest: None,
        sha256_digest: None,
        index_terms: None,
        facet_body: None,
        pdf_pages: None,
        pq_wrap: None,
    })
    .unwrap();
    zw.finish().unwrap();
}

// ── #254: HTTP(S) rewrap via download → local rewrap → PUT ─────────────────

/// Minimal inline wrapper around a spawned `tzip serve --serve-protocol
/// s3-subset` so the rewrap-over-HTTP test doesn't need to depend on
/// the big serve-tests helper. SIGKILL-on-drop keeps things tidy.
struct ServeHandle {
    child: Child,
    root: String,
}
impl ServeHandle {
    fn start(archive: &Path) -> Self {
        let mut child = Command::new(tzip_bin())
            .arg("serve")
            .arg(archive)
            .args(["--serve-protocol", "s3-subset"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tzip serve");
        use std::io::{BufRead, BufReader};
        let mut line = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let full = line
            .split_whitespace()
            .find(|w| w.starts_with("http://"))
            .unwrap_or_else(|| panic!("no URL in startup line: {line:?}"))
            .to_string();
        // Strip `/<archive>` suffix so callers can append their own.
        let after_scheme = &full["http://".len()..];
        let slash = after_scheme.find('/').unwrap();
        let root = full[..("http://".len() + slash)].to_string();
        ServeHandle { child, root }
    }
}
impl Drop for ServeHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `tzip u http://.../out.zip --rewrap` flow: build a v1 archive,
/// serve it via `tzip serve --serve-protocol s3-subset`, run the
/// rewrap against the URL, confirm the server's archive bytes
/// changed, and `tzip cat --identity bob` the new recipient against
/// the LIVE URL to prove the rewrap committed server-side.
#[test]
fn rewrap_http_url_end_to_end_via_tzip_serve() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");
    let (bob_pub, bob_priv) = keygen_hybrid(dir, "bob");

    let arch = dir.join("legacy.zip");
    let body = b"body of alpha over http\n";
    write_v1_archive(&arch, &alice_pub, &[("alpha.txt", body)]);
    assert_eq!(wrap_version(&arch, "alpha.txt"), 1);
    let orig_bytes = fs::read(&arch).unwrap();

    // Boot the server + run rewrap against the URL.
    let srv = ServeHandle::start(&arch);
    let url = format!("{}/legacy.zip", srv.root);
    must_succeed(
        dir,
        &[
            "u", &url,
            "--rewrap",
            "--identity", alice_priv.to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
            "--recipient", bob_pub.to_str().unwrap(),
            "-q",
        ],
        "tzip u --rewrap http://...",
    );

    // Server-side archive must have changed on disk (PUT landed).
    let after_bytes = fs::read(&arch).unwrap();
    assert_ne!(after_bytes, orig_bytes, "server archive must change");
    assert_eq!(wrap_version(&arch, "alpha.txt"), 2);

    // The NEW recipient (bob) can decrypt via `tzip cat` over HTTP
    // \u2014 proves the rewrap landed server-side with the right recipient
    // set, not just locally.
    let stdout = must_succeed(
        dir,
        &[
            "cat", &url, "alpha.txt",
            "--identity", bob_priv.to_str().unwrap(),
        ],
        "tzip cat --identity bob over http",
    );
    assert_eq!(stdout.as_bytes(), &body[..]);
}

/// Running `tzip u --rewrap` against an archive with zero v1 wraps
/// must NOT PUT to the server \u2014 the server's bytes stay byte-identical
/// and the exit code is #252's `REWRAP_NO_V1_EXIT` (2).
#[test]
fn rewrap_http_no_v1_entries_exits_2_without_put() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");

    // Fresh archive via `tzip create` \u2014 all entries are v2.
    let payload = dir.join("payload.txt");
    fs::write(&payload, b"already v2\n").unwrap();
    let arch = dir.join("v2.zip");
    must_succeed(
        dir,
        &[
            "create", arch.to_str().unwrap(),
            payload.file_name().unwrap().to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
            "-q",
        ],
        "tzip create v2 archive",
    );
    let orig_bytes = fs::read(&arch).unwrap();

    let srv = ServeHandle::start(&arch);
    let url = format!("{}/v2.zip", srv.root);

    let (ok, code, _stdout, stderr) = run(
        dir,
        &[
            "u", &url,
            "--rewrap",
            "--identity", alice_priv.to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
            "-q",
        ],
    );
    // #252 exit code: success = 0, nothing-to-rewrap = 2, hard fail = 1.
    assert!(!ok, "nothing-to-rewrap should not exit 0");
    assert_eq!(code, 2, "expected REWRAP_NO_V1_EXIT (2); got {code}, stderr={stderr}");

    // Server bytes untouched \u2014 no PUT happened.
    assert_eq!(fs::read(&arch).unwrap(), orig_bytes);
}

/// `tzip u s3://... --rewrap` still bails loudly \u2014 #254 S3 half
/// isn't shipped in this PR. Explicit regression check so a future
/// rewrap-over-s3 change updates this test alongside the dispatcher.
#[test]
fn rewrap_s3_url_still_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (alice_pub, alice_priv) = keygen_hybrid(dir, "alice");

    let (ok, _code, _stdout, stderr) = run(
        dir,
        &[
            "u", "s3://bucket/x.zip",
            "--rewrap",
            "--identity", alice_priv.to_str().unwrap(),
            "--recipient", alice_pub.to_str().unwrap(),
        ],
    );
    assert!(!ok);
    assert!(
        stderr.contains("s3://") && stderr.contains("#254"),
        "expected s3 rejection naming #254; got: {stderr}"
    );
}
