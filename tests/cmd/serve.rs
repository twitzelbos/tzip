//! End-to-end `tzip serve` tests: spawn the server on a free port,
//! talk to it with plain HTTP (ureq) and with tzip's own `http://`
//! reader, and check the Range / conditional-request contract the
//! reader depends on.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn tzip(cwd: &Path, args: &[&str]) -> std::process::Output {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("spawn tzip");
    assert!(
        out.status.success(),
        "tzip {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Deterministic, poorly-compressible-but-not-random body so deflate
/// produces multi-block output and Range offsets are meaningful.
fn big_body() -> Vec<u8> {
    (0..300_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

fn make_corpus(root: &Path) {
    fs::create_dir_all(root.join("corpus/sub")).unwrap();
    fs::write(root.join("corpus/a.txt"), b"hello a\n").unwrap();
    fs::write(root.join("corpus/big.bin"), big_body()).unwrap();
    fs::write(root.join("corpus/sub/with space.txt"), b"spaced\n").unwrap();
}

struct Server {
    child: Child,
    /// e.g. `http://127.0.0.1:41234/out.zip`
    url: String,
}

impl Server {
    /// Spawn with the given extra args. `--serve-protocol` is NOT
    /// injected: tests must pass whichever protocols they want to
    /// exercise. Use [`start_tzip_v1`] for the common #159 shape.
    fn start(archive: &Path, extra: &[&str]) -> Server {
        let mut child = Command::new(tzip_bin())
            .arg("serve")
            .arg(archive)
            .args(extra)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tzip serve");
        // Read only the startup line, then drop our end of the pipe:
        // the server must survive later log writes to a closed stderr
        // (the wrong-password case below logs one).
        let mut line = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line
            .split_whitespace()
            .find(|w| w.starts_with("http://"))
            .unwrap_or_else(|| panic!("no URL in startup line: {line:?}"))
            .to_string();
        Server { child, url }
    }

    fn root(&self) -> &str {
        let after_scheme = &self.url["http://".len()..];
        let slash = after_scheme.find('/').unwrap();
        &self.url[..("http://".len() + slash)]
    }

    /// Convenience: spawn with `--serve-protocol tzip-v1` plus any
    /// extra args. Mirrors the pre-#160 default behaviour so #159's
    /// existing tests stay one line.
    fn start_tzip_v1(archive: &Path, extra: &[&str]) -> Server {
        let mut args: Vec<&str> = vec!["--serve-protocol", "tzip-v1"];
        args.extend_from_slice(extra);
        Self::start(archive, &args)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().build()
}

/// Status + selected headers + body, treating 4xx/5xx as data.
fn fetch(req: ureq::Request) -> (u16, ureq::Response) {
    match req.call() {
        Ok(r) => (r.status(), r),
        Err(ureq::Error::Status(code, r)) => (code, r),
        Err(e) => panic!("transport error: {e}"),
    }
}

fn body(resp: ureq::Response) -> Vec<u8> {
    let mut v = Vec::new();
    resp.into_reader().read_to_end(&mut v).unwrap();
    v
}

#[test]
fn serve_archive_is_readable_by_tzip_http_reader() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let srv = Server::start_tzip_v1(&tmp.path().join("out.zip"), &[]);

    let ls = tzip(tmp.path(), &["ls", &srv.url]);
    let ls = String::from_utf8_lossy(&ls.stdout);
    assert!(ls.contains("corpus/big.bin"), "ls output: {ls}");

    let cat = tzip(tmp.path(), &["cat", &srv.url, "corpus/big.bin"]);
    assert_eq!(cat.stdout, big_body());

    let out = tmp.path().join("x");
    tzip(tmp.path(), &["x", &srv.url, "--to", out.to_str().unwrap(), "-q"]);
    assert_eq!(fs::read(out.join("corpus/sub/with space.txt")).unwrap(), b"spaced\n");
}

#[test]
fn serve_raw_archive_head_range_and_conditionals() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let raw = fs::read(tmp.path().join("out.zip")).unwrap();
    let srv = Server::start_tzip_v1(&tmp.path().join("out.zip"), &[]);
    let a = agent();

    // HEAD: exact length (no chunking), Range support, strong ETag.
    let (code, head) = fetch(a.head(&srv.url));
    assert_eq!(code, 200);
    assert_eq!(head.header("Content-Length"), Some(raw.len().to_string().as_str()));
    assert_eq!(head.header("Accept-Ranges"), Some("bytes"));
    let etag = head.header("ETag").unwrap().to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "etag {etag}");

    // `/` is the same archive (for prefix-stripping proxies).
    let (code, _) = fetch(a.head(&format!("{}/", srv.root())));
    assert_eq!(code, 200);

    // Range GET pinned with If-Match — exactly what HttpSource sends.
    let (code, r) = fetch(a.get(&srv.url).set("Range", "bytes=10-29").set("If-Match", &etag));
    assert_eq!(code, 206);
    assert_eq!(
        r.header("Content-Range").map(str::to_string),
        Some(format!("bytes 10-29/{}", raw.len()))
    );
    assert_eq!(body(r), &raw[10..30]);

    // Suffix range = the EOCD tail.
    let (code, r) = fetch(a.get(&srv.url).set("Range", "bytes=-22"));
    assert_eq!(code, 206);
    assert_eq!(body(r), &raw[raw.len() - 22..]);

    // Conditionals.
    let (code, _) = fetch(a.get(&srv.url).set("If-Match", "\"stale\""));
    assert_eq!(code, 412);
    let (code, _) = fetch(a.get(&srv.url).set("If-None-Match", &etag));
    assert_eq!(code, 304);
    let (code, r) = fetch(a.get(&srv.url).set("Range", "bytes=0-3").set("If-Range", "\"stale\""));
    assert_eq!(code, 200, "If-Range mismatch must serve the full body");
    assert_eq!(body(r).len(), raw.len());

    let (code, r) = fetch(a.get(&srv.url).set("Range", &format!("bytes={}-", raw.len())));
    assert_eq!(code, 416);
    assert_eq!(
        r.header("Content-Range").map(str::to_string),
        Some(format!("bytes */{}", raw.len()))
    );

    // Read-only.
    let (code, r) = fetch(a.request("PUT", &srv.url));
    assert_eq!(code, 405);
    assert_eq!(r.header("Allow"), Some("GET, HEAD"));
}

#[test]
fn serve_entries_full_and_ranged() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    // One deflated archive (decoder path) and one stored (pread path).
    tzip(tmp.path(), &["create", "def.zip", "corpus", "-q"]);
    tzip(tmp.path(), &["create", "sto.zip", "corpus", "-q", "-m", "store"]);
    let big = big_body();

    for name in ["def.zip", "sto.zip"] {
        let srv = Server::start_tzip_v1(&tmp.path().join(name), &[]);
        let a = agent();
        let entry = format!("{}/corpus/big.bin", srv.url);

        let (code, head) = fetch(a.head(&entry));
        assert_eq!(code, 200, "{name}");
        assert_eq!(head.header("Content-Length"), Some(big.len().to_string().as_str()));

        let (code, r) = fetch(a.get(&entry));
        assert_eq!(code, 200, "{name}");
        assert_eq!(body(r), big, "{name}: full body");

        // Ranges at the start, deep in the middle (crosses deflate
        // blocks), and the suffix.
        for (range, lo, hi) in [
            ("bytes=0-99", 0usize, 100usize),
            ("bytes=150000-150099", 150_000, 150_100),
            ("bytes=-17", big.len() - 17, big.len()),
        ] {
            let (code, r) = fetch(a.get(&entry).set("Range", range));
            assert_eq!(code, 206, "{name} {range}");
            assert_eq!(body(r), &big[lo..hi], "{name} {range}");
        }

        // Percent-encoded entry name, and the bare `/<entry>` form
        // a prefix-stripping proxy produces.
        let (code, r) = fetch(a.get(&format!("{}/corpus/sub/with%20space.txt", srv.url)));
        assert_eq!(code, 200);
        assert_eq!(body(r), b"spaced\n");
        let (code, r) = fetch(a.get(&format!("{}/corpus/a.txt", srv.root())));
        assert_eq!(code, 200);
        assert_eq!(body(r), b"hello a\n");

        let (code, _) = fetch(a.get(&format!("{}/corpus/missing.txt", srv.url)));
        assert_eq!(code, 404);
    }
}

#[test]
fn serve_encrypted_entries_need_password() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "aes.zip", "corpus", "-q", "-p", "hunter2"]);
    let archive = tmp.path().join("aes.zip");
    let a = agent();

    {
        let srv = Server::start_tzip_v1(&archive, &[]);
        let (code, _) = fetch(a.get(&format!("{}/corpus/a.txt", srv.url)));
        assert_eq!(code, 403);
        // The raw archive is still served (encrypted bytes) — a
        // client with the password decrypts it itself.
        let cat = tzip(tmp.path(), &["cat", &srv.url, "corpus/a.txt", "-p", "hunter2"]);
        assert_eq!(cat.stdout, b"hello a\n");
    }
    {
        let srv = Server::start_tzip_v1(&archive, &["-p", "hunter2"]);
        let (code, r) = fetch(a.get(&format!("{}/corpus/big.bin", srv.url)).set("Range", "bytes=5-9"));
        assert_eq!(code, 206);
        assert_eq!(body(r), &big_body()[5..10]);
    }
    {
        let srv = Server::start_tzip_v1(&archive, &["-p", "wrong"]);
        let (code, _) = fetch(a.get(&format!("{}/corpus/a.txt", srv.url)));
        assert_eq!(code, 500, "wrong password must fail before any body is sent");
    }
}

#[test]
fn serve_picks_up_replaced_archive_and_invalidates_etag() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start_tzip_v1(&archive, &[]);
    let a = agent();

    let (_, head) = fetch(a.head(&srv.url));
    let old_etag = head.header("ETag").unwrap().to_string();

    // Rebuild under a temp name and rename into place, the way an
    // atomic `tzip u` does.
    fs::write(tmp.path().join("corpus/a.txt"), b"replaced\n").unwrap();
    tzip(tmp.path(), &["create", "new.zip", "corpus", "-q"]);
    fs::rename(tmp.path().join("new.zip"), &archive).unwrap();

    let (_, head) = fetch(a.head(&srv.url));
    let new_etag = head.header("ETag").unwrap().to_string();
    assert_ne!(old_etag, new_etag);

    // A reader pinned to the old snapshot gets 412, not mixed bytes.
    let (code, _) = fetch(a.get(&srv.url).set("Range", "bytes=0-9").set("If-Match", &old_etag));
    assert_eq!(code, 412);

    // Entry lookups use the new central directory.
    let (code, r) = fetch(a.get(&format!("{}/corpus/a.txt", srv.url)));
    assert_eq!(code, 200);
    assert_eq!(body(r), b"replaced\n");
}

#[test]
fn serve_rejects_remote_and_missing_archives() {
    let tmp = tempfile::tempdir().unwrap();
    for spec in ["http://example.invalid/x.zip", "does-not-exist.zip"] {
        let out = Command::new(tzip_bin())
            .current_dir(tmp.path())
            .args(["serve", spec, "--serve-protocol", "tzip-v1"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "serve {spec} should fail");
    }
}

#[test]
fn serve_without_protocol_fails_at_startup() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["serve", "out.zip"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "serve without --serve-protocol must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--serve-protocol"),
        "error should name the missing flag, got: {stderr}"
    );
}

// ── S3-subset PutObject tests (#160 Phase 1) ─────────────────────────────

/// Build a trivially different replacement archive at `path`.
/// Returns the raw bytes.
fn make_replacement_archive(tmp: &Path, entry_name: &str, body: &[u8]) -> Vec<u8> {
    let src = tmp.join("src_for_put");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join(entry_name), body).unwrap();
    tzip(
        tmp,
        &["create", "put_replacement.zip", "src_for_put", "-q"],
    );
    let bytes = fs::read(tmp.join("put_replacement.zip")).unwrap();
    // Clean up intermediate so other steps don't trip over it.
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_file(tmp.join("put_replacement.zip"));
    bytes
}

#[test]
fn serve_s3_subset_put_replaces_archive_with_if_match() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let server = Server::start(&archive, &["--serve-protocol", "s3-subset"]);

    // Capture the current ETag.
    let (status, resp) =
        fetch(agent().head(&format!("{}/out.zip", server.root())));
    assert_eq!(status, 200);
    let etag = resp.header("etag").unwrap().to_string();

    // Build a replacement archive on disk.
    let new_bytes =
        make_replacement_archive(tmp.path(), "replaced.txt", b"PUT-replaced\n");

    // PUT it with If-Match: <etag>.
    let put_url = format!("{}/out.zip", server.root());
    let resp = agent()
        .put(&put_url)
        .set("If-Match", &etag)
        .send_bytes(&new_bytes)
        .expect("PUT should succeed");
    assert_eq!(resp.status(), 200);
    let new_etag = resp.header("etag").unwrap().to_string();
    assert_ne!(new_etag, etag, "ETag must change on replace");

    // GET the archive — must match the just-PUT bytes.
    let (status, resp) =
        fetch(agent().get(&format!("{}/out.zip", server.root())));
    assert_eq!(status, 200);
    let got = body(resp);
    assert_eq!(&got, &new_bytes, "GET after PUT must return PUT bytes");
}

#[test]
fn serve_s3_subset_put_rejects_wrong_if_match() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let server = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let new_bytes =
        make_replacement_archive(tmp.path(), "replaced.txt", b"nope\n");
    let orig_bytes = fs::read(&archive).unwrap();

    let put_url = format!("{}/out.zip", server.root());
    let err = agent()
        .put(&put_url)
        .set("If-Match", "\"garbage-etag\"")
        .send_bytes(&new_bytes)
        .expect_err("412 If-Match mismatch must fail");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 412),
        other => panic!("unexpected error: {other}"),
    }

    let after_bytes = fs::read(&archive).unwrap();
    assert_eq!(
        after_bytes, orig_bytes,
        "412 If-Match rejection must not touch the archive"
    );
}

#[test]
fn serve_s3_subset_put_rejects_non_zip_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let server = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let orig_bytes = fs::read(&archive).unwrap();

    // Garbage body.
    let put_url = format!("{}/out.zip", server.root());
    let _ = agent()
        .put(&put_url)
        .send_bytes(b"this is not a ZIP archive at all");

    // Archive bytes untouched regardless of status code — the
    // validate step runs BEFORE the atomic rename.
    let after_bytes = fs::read(&archive).unwrap();
    assert_eq!(
        after_bytes, orig_bytes,
        "non-ZIP body must not replace the archive"
    );
}

#[test]
fn serve_s3_subset_put_rejected_when_read_only_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let server = Server::start(
        &archive,
        &["--serve-protocol", "s3-subset", "--read-only"],
    );
    let new_bytes = make_replacement_archive(tmp.path(), "r.txt", b"x\n");
    let orig_bytes = fs::read(&archive).unwrap();

    let put_url = format!("{}/out.zip", server.root());
    // `--read-only` makes the server fall through to the default
    // 405 for PUT.
    let err = agent().put(&put_url).send_bytes(&new_bytes).unwrap_err();
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 405),
        other => panic!("unexpected error: {other}"),
    }

    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig_bytes);
}

// ── Protocol-gating tests (reads AND writes) ────────────────────────────

#[test]
fn serve_s3_subset_only_has_no_entry_endpoint() {
    // s3-subset serves the archive as ONE S3 object. The tzip-v1
    // `/<archive>/<entry>` decompressed-entry URL must 404 when
    // only s3-subset is enabled — that endpoint belongs to tzip-v1.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let a = agent();

    // Raw archive bytes DO work (both protocols expose them).
    let (code, _) = fetch(a.head(&srv.url));
    assert_eq!(code, 200, "raw archive must still be readable");

    // Per-entry endpoint must NOT be exposed.
    let (code, _) = fetch(a.get(&format!("{}/corpus/a.txt", srv.url)));
    assert_eq!(code, 404, "tzip-v1 entry endpoint must 404 under s3-subset-only");
}

#[test]
fn serve_tzip_v1_rejects_put() {
    // tzip-v1 is read-only; PUT must 405 with an Allow header that
    // doesn't list PUT (since s3-subset isn't enabled here).
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start_tzip_v1(&archive, &[]);
    let new_bytes = make_replacement_archive(tmp.path(), "r.txt", b"x\n");

    let err = agent()
        .put(&srv.url)
        .send_bytes(&new_bytes)
        .expect_err("tzip-v1 is RO, PUT must fail");
    match err {
        ureq::Error::Status(code, resp) => {
            assert_eq!(code, 405);
            assert_eq!(resp.header("Allow"), Some("GET, HEAD"));
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn serve_both_protocols_serve_reads_and_writes() {
    // Stacking tzip-v1 + s3-subset exposes the entry endpoint
    // (tzip-v1) AND accepts PUT (s3-subset) against the same
    // archive.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &[
            "--serve-protocol",
            "tzip-v1",
            "--serve-protocol",
            "s3-subset",
        ],
    );
    let a = agent();

    // tzip-v1 entry endpoint works.
    let (code, r) = fetch(a.get(&format!("{}/corpus/a.txt", srv.url)));
    assert_eq!(code, 200);
    assert_eq!(body(r), b"hello a\n");

    // s3-subset PUT works.
    let (_, head) = fetch(a.head(&srv.url));
    let etag = head.header("ETag").unwrap().to_string();
    let new_bytes = make_replacement_archive(tmp.path(), "r.txt", b"stacked\n");
    let resp = agent()
        .put(&srv.url)
        .set("If-Match", &etag)
        .send_bytes(&new_bytes)
        .expect("stacked PUT must succeed");
    assert_eq!(resp.status(), 200);
}
