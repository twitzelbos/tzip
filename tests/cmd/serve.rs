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

// ── S3-subset multipart upload tests (#160 Phase 2) ──────────────────────

/// Pull a `<Tag>text</Tag>` out of an S3 XML response body. A
/// deliberately minimal parser — enough to grab the one field
/// each test cares about.
fn xml_value(body: &str, tag: &str) -> String {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = body.find(&open).expect("open tag") + open.len();
    let end = body[start..].find(&close).expect("close tag") + start;
    body[start..end].to_string()
}

fn create_mpu(server_url: &str, archive_basename: &str) -> String {
    let url = format!(
        "{}/{}?uploads",
        server_url.trim_end_matches('/'),
        archive_basename,
    );
    let resp = agent()
        .post(&url)
        .send_bytes(&[])
        .expect("CreateMultipartUpload must succeed");
    assert_eq!(resp.status(), 200);
    let body = {
        let mut v = String::new();
        resp.into_reader().read_to_string(&mut v).unwrap();
        v
    };
    xml_value(&body, "UploadId")
}

#[test]
fn serve_s3_subset_mpu_create_upload_list_complete() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let base = format!("{}/out.zip", srv.root());

    let upload_id = create_mpu(srv.root(), "out.zip");
    assert!(!upload_id.is_empty());

    // ListParts on an empty upload returns zero <Part> entries.
    let list_url = format!("{}?uploadId={}", base, upload_id);
    let resp = agent().get(&list_url).call().expect("ListParts");
    assert_eq!(resp.status(), 200);
    let listed = {
        let mut v = String::new();
        resp.into_reader().read_to_string(&mut v).unwrap();
        v
    };
    assert!(
        !listed.contains("<Part>"),
        "fresh upload must have no parts, got: {listed}"
    );

    // Build a replacement archive we'll upload in two parts.
    let new_bytes = make_replacement_archive(tmp.path(), "mpu.txt", b"from-mpu\n");
    assert!(new_bytes.len() > 10, "test archive too small to split");
    let split = new_bytes.len() / 2;
    let (p1, p2) = new_bytes.split_at(split);

    // UploadPart 1.
    let p1_url = format!("{}?partNumber=1&uploadId={}", base, upload_id);
    let r1 = agent()
        .put(&p1_url)
        .send_bytes(p1)
        .expect("UploadPart 1 must succeed");
    assert_eq!(r1.status(), 200);
    let etag1 = r1.header("etag").unwrap().to_string();

    // UploadPart 2.
    let p2_url = format!("{}?partNumber=2&uploadId={}", base, upload_id);
    let r2 = agent()
        .put(&p2_url)
        .send_bytes(p2)
        .expect("UploadPart 2 must succeed");
    assert_eq!(r2.status(), 200);
    let etag2 = r2.header("etag").unwrap().to_string();

    // ListParts now returns both.
    let resp = agent().get(&list_url).call().expect("ListParts");
    let listed = {
        let mut v = String::new();
        resp.into_reader().read_to_string(&mut v).unwrap();
        v
    };
    assert!(listed.contains("<PartNumber>1</PartNumber>"), "list body: {listed}");
    assert!(listed.contains("<PartNumber>2</PartNumber>"), "list body: {listed}");

    // Complete in order. Body uses the quoted ETag form S3 expects.
    let complete_body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <CompleteMultipartUpload>\
         <Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part>\
         <Part><PartNumber>2</PartNumber><ETag>{}</ETag></Part>\
         </CompleteMultipartUpload>",
        etag1, etag2,
    );
    let complete_url = format!("{}?uploadId={}", base, upload_id);
    let resp = agent()
        .post(&complete_url)
        .set("Content-Type", "application/xml")
        .send_bytes(complete_body.as_bytes())
        .expect("CompleteMultipartUpload must succeed");
    assert_eq!(resp.status(), 200);

    // Archive on disk must now equal our composed bytes.
    let after = fs::read(&archive).unwrap();
    assert_eq!(after, new_bytes, "archive must equal concatenated parts");
}

#[test]
fn serve_s3_subset_mpu_abort_removes_upload() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let base = format!("{}/out.zip", srv.root());

    let upload_id = create_mpu(srv.root(), "out.zip");
    let orig = fs::read(&archive).unwrap();

    // Upload one part.
    let p1_url = format!("{}?partNumber=1&uploadId={}", base, upload_id);
    let _ = agent()
        .put(&p1_url)
        .send_bytes(b"ignored\n")
        .expect("UploadPart");

    // Abort returns 204.
    let abort_url = format!("{}?uploadId={}", base, upload_id);
    let resp = agent()
        .delete(&abort_url)
        .call()
        .expect("AbortMultipartUpload");
    assert_eq!(resp.status(), 204);

    // ListParts on a now-aborted upload is a 404.
    let list_url = abort_url.clone();
    let err = agent()
        .get(&list_url)
        .call()
        .expect_err("ListParts on aborted upload must 404");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 404),
        other => panic!("unexpected error: {other}"),
    }

    // Archive untouched.
    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig, "Abort must not touch the archive");
}

#[test]
fn serve_s3_subset_mpu_upload_part_copy() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let orig = fs::read(&archive).unwrap();

    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let base = format!("{}/out.zip", srv.root());

    let upload_id = create_mpu(srv.root(), "out.zip");

    // UploadPartCopy of the WHOLE current archive as part 1 →
    // after Complete, archive bytes must equal themselves.
    let end = (orig.len() - 1) as u64;
    let copy_url = format!("{}?partNumber=1&uploadId={}", base, upload_id);
    let resp = agent()
        .put(&copy_url)
        .set("x-amz-copy-source", "bucket/out.zip")
        .set("x-amz-copy-source-range", &format!("bytes=0-{}", end))
        .send_bytes(&[])
        .expect("UploadPartCopy must succeed");
    assert_eq!(resp.status(), 200);
    let body = {
        let mut v = String::new();
        resp.into_reader().read_to_string(&mut v).unwrap();
        v
    };
    let etag = xml_value(&body, "ETag");

    let complete_body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <CompleteMultipartUpload>\
         <Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part>\
         </CompleteMultipartUpload>",
        etag,
    );
    let complete_url = format!("{}?uploadId={}", base, upload_id);
    let resp = agent()
        .post(&complete_url)
        .send_bytes(complete_body.as_bytes())
        .expect("CompleteMultipartUpload must succeed");
    assert_eq!(resp.status(), 200);

    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig, "copy-whole-then-complete must be a no-op");
}

#[test]
fn serve_s3_subset_mpu_complete_rejects_bad_etag() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let orig = fs::read(&archive).unwrap();

    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let base = format!("{}/out.zip", srv.root());

    let upload_id = create_mpu(srv.root(), "out.zip");
    let new_bytes = make_replacement_archive(tmp.path(), "x.txt", b"x\n");
    let p1_url = format!("{}?partNumber=1&uploadId={}", base, upload_id);
    let _ = agent()
        .put(&p1_url)
        .send_bytes(&new_bytes)
        .expect("UploadPart");

    // Claim a wrong ETag in Complete → 400, archive untouched.
    let complete_body = r#"<?xml version="1.0" encoding="UTF-8"?>
<CompleteMultipartUpload>
<Part><PartNumber>1</PartNumber><ETag>"deadbeef"</ETag></Part>
</CompleteMultipartUpload>"#;
    let complete_url = format!("{}?uploadId={}", base, upload_id);
    let err = agent()
        .post(&complete_url)
        .send_bytes(complete_body.as_bytes())
        .expect_err("wrong ETag must fail");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 400),
        other => panic!("unexpected error: {other}"),
    }

    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig, "bad-ETag Complete must not swap");
}

#[test]
fn serve_s3_subset_mpu_complete_rejects_non_zip_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let orig = fs::read(&archive).unwrap();

    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let base = format!("{}/out.zip", srv.root());

    let upload_id = create_mpu(srv.root(), "out.zip");
    let p1_url = format!("{}?partNumber=1&uploadId={}", base, upload_id);
    let r1 = agent()
        .put(&p1_url)
        .send_bytes(b"this is not a ZIP archive at all")
        .expect("UploadPart");
    let etag1 = r1.header("etag").unwrap().to_string();

    let complete_body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <CompleteMultipartUpload>\
         <Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part>\
         </CompleteMultipartUpload>",
        etag1,
    );
    let complete_url = format!("{}?uploadId={}", base, upload_id);
    let err = agent()
        .post(&complete_url)
        .send_bytes(complete_body.as_bytes())
        .expect_err("non-ZIP composed body must fail Complete");
    match err {
        ureq::Error::Status(code, _) => {
            assert!(code == 400 || code == 500, "got unexpected {code}");
        }
        other => panic!("unexpected error: {other}"),
    }

    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig, "non-ZIP Complete must not swap");
}

#[test]
fn serve_s3_subset_mpu_disabled_without_protocol() {
    // Without --serve-protocol s3-subset, POST ?uploads is not
    // routed to the MPU handler — the server returns the usual
    // 405 from its read-side dispatcher.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start_tzip_v1(&archive, &[]);
    let url = format!("{}/out.zip?uploads", srv.root());
    let err = agent()
        .post(&url)
        .send_bytes(&[])
        .expect_err("MPU verbs disabled without s3-subset");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 405),
        other => panic!("unexpected error: {other}"),
    }
}

// ── `tzip u http://…` client-side path (#160 Phase 3) ────────────────────

/// `tzip u http://host:port/out.zip corpus/` against a live
/// `tzip serve --serve-protocol s3-subset` must mutate the live
/// server archive atomically.
#[test]
fn update_http_adds_new_entry_via_tzip_serve() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let orig_bytes = fs::read(&archive).unwrap();

    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);

    // Stage a NEW file to append.
    let new_root = tmp.path().join("new_input");
    fs::create_dir_all(&new_root).unwrap();
    fs::write(new_root.join("appended.txt"), b"added over http\n").unwrap();

    // `tzip u http://.../out.zip new_input/` — exercises the
    // `update_http::run_update_http_serve` dispatch in main.rs.
    let url = format!("{}/out.zip", srv.root());
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "new_input", "-q"])
        .output()
        .expect("spawn tzip u");
    assert!(
        out.status.success(),
        "tzip u failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Server archive must have grown and contain the new entry.
    let after_bytes = fs::read(&archive).unwrap();
    assert_ne!(after_bytes, orig_bytes, "archive bytes must change");

    // Read the new entry back via tzip cat over HTTP.
    let cat = tzip(
        tmp.path(),
        &["cat", &url, "new_input/appended.txt"],
    );
    assert_eq!(cat.stdout, b"added over http\n");

    // Original corpus entries still readable.
    let cat = tzip(tmp.path(), &["cat", &url, "corpus/a.txt"]);
    assert_eq!(cat.stdout, b"hello a\n");
}

#[test]
fn update_http_rejected_without_s3_subset() {
    // tzip-v1 is read-only; `tzip u http://.../out.zip` must fail
    // because the server refuses PUT.
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let orig = fs::read(&archive).unwrap();

    let srv = Server::start_tzip_v1(&archive, &[]);

    let new_root = tmp.path().join("new_input");
    fs::create_dir_all(&new_root).unwrap();
    fs::write(new_root.join("nope.txt"), b"x\n").unwrap();

    let url = format!("{}/out.zip", srv.root());
    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "new_input", "-q"])
        .output()
        .expect("spawn tzip u");
    assert!(
        !out.status.success(),
        "tzip u must fail when server is RO"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("405") || stderr.contains("Method Not Allowed"),
        "error should mention 405; got: {stderr}"
    );

    // Archive on disk untouched.
    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig);
}

/// 6 MiB corpus, so `cd_offset >= MIN_PART_SIZE` and the MPU
/// dispatcher takes the canonical `multipart_append` path with
/// server-side `UploadPartCopy` for the kept prefix — the actual
/// "don't round-trip the archive" payoff of Phase 3b.
#[test]
fn update_http_uses_mpu_upload_part_copy_for_large_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    // Stored (method=store) so cd_offset tracks file size without
    // compression surprises; 6 MiB puts us well above the 5 MiB
    // MIN_PART_SIZE floor.
    let big = vec![0xAAu8; 6 * 1024 * 1024];
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    fs::write(corpus.join("big.bin"), &big).unwrap();
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q", "-m", "store"]);
    let archive = tmp.path().join("out.zip");
    let orig = fs::read(&archive).unwrap();
    assert!(
        orig.len() >= 6 * 1024 * 1024,
        "archive must be big enough to force the UploadPartCopy branch; got {} bytes",
        orig.len()
    );

    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let url = format!("{}/out.zip", srv.root());

    // Append a small new entry.
    let new_root = tmp.path().join("new_input");
    fs::create_dir_all(&new_root).unwrap();
    fs::write(new_root.join("tail.txt"), b"appended via MPU\n").unwrap();

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "new_input", "-q"])
        .output()
        .expect("spawn tzip u");
    assert!(
        out.status.success(),
        "tzip u (MPU path) failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Server archive must have grown and still contain the
    // original 6 MiB entry byte-for-byte (that's the whole point
    // of UploadPartCopy — kept bytes never leave the server).
    let after = fs::read(&archive).unwrap();
    assert!(
        after.len() > orig.len(),
        "archive must have grown: before {}, after {}",
        orig.len(),
        after.len()
    );

    let cat_big = tzip(tmp.path(), &["cat", &url, "corpus/big.bin"]);
    assert_eq!(
        cat_big.stdout, big,
        "kept entry must survive UploadPartCopy byte-for-byte"
    );
    let cat_tail = tzip(tmp.path(), &["cat", &url, "new_input/tail.txt"]);
    assert_eq!(cat_tail.stdout, b"appended via MPU\n");
}

// ── tzip-mpu-v1: tzip-native entry verbs (#160 Phase 4a) ─────────────────

#[test]
fn serve_tzip_mpu_v1_add_entry_via_post() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "tzip-v1", "--serve-protocol", "tzip-mpu-v1"],
    );

    // Snapshot the old ETag so we can verify it changes.
    let (_, head) = fetch(agent().head(&srv.url));
    let old_etag = head.header("ETag").unwrap().to_string();

    let post_url = format!("{}/out.zip/_entries/new/added.txt", srv.root());
    let resp = agent()
        .post(&post_url)
        .send_bytes(b"freshly added via tzip-mpu-v1\n")
        .expect("POST _entries must succeed");
    assert_eq!(resp.status(), 200);
    let new_etag = resp.header("etag").unwrap().to_string();
    assert_ne!(new_etag, old_etag);

    // Read the new entry back via the tzip-v1 entry endpoint.
    let get_url = format!("{}/out.zip/new/added.txt", srv.root());
    let (code, r) = fetch(agent().get(&get_url));
    assert_eq!(code, 200);
    assert_eq!(body(r), b"freshly added via tzip-mpu-v1\n");
}

#[test]
fn serve_tzip_mpu_v1_delete_entry_via_delete() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "tzip-v1", "--serve-protocol", "tzip-mpu-v1"],
    );

    let del_url = format!("{}/out.zip/_entries/corpus/a.txt", srv.root());
    let resp = agent().delete(&del_url).call().expect("DELETE must succeed");
    assert_eq!(resp.status(), 200);

    // The entry must now 404 via the tzip-v1 read endpoint.
    let get_url = format!("{}/out.zip/corpus/a.txt", srv.root());
    let (code, _) = fetch(agent().get(&get_url));
    assert_eq!(code, 404);

    // Other entries remain.
    let (code, r) = fetch(agent().get(&format!("{}/out.zip/corpus/big.bin", srv.root())));
    assert_eq!(code, 200);
    assert_eq!(body(r), big_body());
}

#[test]
fn serve_tzip_mpu_v1_add_honors_if_none_match_star() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "tzip-mpu-v1"],
    );

    // `corpus/a.txt` already exists. If-None-Match: * must 412.
    let post_url = format!("{}/out.zip/_entries/corpus/a.txt", srv.root());
    let err = agent()
        .post(&post_url)
        .set("If-None-Match", "*")
        .send_bytes(b"should not land\n")
        .expect_err("If-None-Match: * on existing entry must 412");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 412),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn serve_tzip_mpu_v1_add_honors_if_match() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let orig = fs::read(&archive).unwrap();

    let srv = Server::start(&archive, &["--serve-protocol", "tzip-mpu-v1"]);

    let post_url = format!("{}/out.zip/_entries/stale/add.txt", srv.root());
    let err = agent()
        .post(&post_url)
        .set("If-Match", "\"stale-etag\"")
        .send_bytes(b"wrong etag\n")
        .expect_err("If-Match mismatch must 412");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 412),
        other => panic!("unexpected error: {other}"),
    }

    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig, "412 must not touch the archive");
}

#[test]
fn serve_tzip_mpu_v1_delete_rejects_unknown_name() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let orig = fs::read(&archive).unwrap();

    let srv = Server::start(&archive, &["--serve-protocol", "tzip-mpu-v1"]);

    let del_url = format!("{}/out.zip/_entries/does/not/exist.txt", srv.root());
    let err = agent()
        .delete(&del_url)
        .call()
        .expect_err("DELETE of unknown entry must 404");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 404),
        other => panic!("unexpected error: {other}"),
    }

    let after = fs::read(&archive).unwrap();
    assert_eq!(after, orig, "404 must not touch the archive");
}

#[test]
fn serve_tzip_mpu_v1_rejects_empty_segments() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(&archive, &["--serve-protocol", "tzip-mpu-v1"]);

    // Double slash = empty path segment. Rejected by
    // `is_safe_entry_name`, which also catches `..` segments that
    // got past a client's URL normaliser. ureq passes `//` through
    // verbatim; `..` it eagerly collapses, so we can't easily test
    // the `..` branch end-to-end from a well-behaved HTTP client.
    let post_url = format!("{}/out.zip/_entries/a//b.txt", srv.root());
    let err = agent()
        .post(&post_url)
        .send_bytes(b"nope\n")
        .expect_err("empty segment must 400");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 400),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn serve_tzip_mpu_v1_disabled_without_protocol() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start_tzip_v1(&archive, &[]);

    // POST to _entries without tzip-mpu-v1 enabled must 405.
    let post_url = format!("{}/out.zip/_entries/x.txt", srv.root());
    let err = agent()
        .post(&post_url)
        .send_bytes(b"nope\n")
        .expect_err("POST without tzip-mpu-v1 must fail");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 405),
        other => panic!("unexpected error: {other}"),
    }
}

/// `tzip u http://.../out.zip single-file.txt` against a server
/// that advertises tzip-mpu-v1 picks the one-POST fast path —
/// not an MPU dance. Exercises the client-side protocol
/// detection + single-file-add heuristic in
/// `update/http.rs::run_update_http_serve`.
#[test]
fn update_http_single_file_add_prefers_tzip_mpu_v1() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    // Start the server with both s3-subset AND tzip-mpu-v1 so
    // the dispatcher can prove it prefers the tzip-mpu-v1 path.
    let srv = Server::start(
        &archive,
        &[
            "--serve-protocol", "tzip-v1",
            "--serve-protocol", "s3-subset",
            "--serve-protocol", "tzip-mpu-v1",
        ],
    );
    let url = format!("{}/out.zip", srv.root());

    // Single file at the top level — `tzip u URL file` hits
    // `single_file_add`, which returns Some(...) because
    // opts.paths is one file (not a dir) with no deletes.
    let the_file = tmp.path().join("one_shot.txt");
    fs::write(&the_file, b"single-file tzip-mpu-v1\n").unwrap();

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "one_shot.txt", "-q"])
        .output()
        .expect("spawn tzip u");
    assert!(
        out.status.success(),
        "tzip u (tzip-mpu-v1 POST) failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Read it back — new entry is addressable via tzip-v1
    // /<archive>/<entry>.
    let cat = tzip(tmp.path(), &["cat", &url, "one_shot.txt"]);
    assert_eq!(cat.stdout, b"single-file tzip-mpu-v1\n");

    // Original corpus still readable (not accidentally wiped).
    let cat = tzip(tmp.path(), &["cat", &url, "corpus/a.txt"]);
    assert_eq!(cat.stdout, b"hello a\n");
}

/// `tzip u URL staging-dir` where the staging dir has one file
/// at a nested path (mirrors the shape mount commits take) also
/// picks the tzip-mpu-v1 POST path. Entry name = the file's path
/// relative to the staging dir root, preserving `/`.
#[test]
fn update_http_single_file_in_staging_dir_prefers_tzip_mpu_v1() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &[
            "--serve-protocol", "tzip-v1",
            "--serve-protocol", "s3-subset",
            "--serve-protocol", "tzip-mpu-v1",
        ],
    );
    let url = format!("{}/out.zip", srv.root());

    // Staging dir with exactly one file at a nested path — mirrors
    // what mount's commit_internal hands run_update_http_serve.
    let staging = tmp.path().join("staging");
    fs::create_dir_all(staging.join("deep")).unwrap();
    fs::write(staging.join("deep/edited.txt"), b"nested commit\n").unwrap();

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "staging", "-q"])
        .output()
        .expect("spawn tzip u");
    assert!(
        out.status.success(),
        "tzip u (staging dir -> tzip-mpu-v1 POST) failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Entry must land at the relative path under staging —
    // "deep/edited.txt", NOT "staging/deep/edited.txt".
    let cat = tzip(tmp.path(), &["cat", &url, "deep/edited.txt"]);
    assert_eq!(cat.stdout, b"nested commit\n");

    // Original corpus still readable.
    let cat = tzip(tmp.path(), &["cat", &url, "corpus/a.txt"]);
    assert_eq!(cat.stdout, b"hello a\n");
}

/// When the server DOESN'T advertise tzip-mpu-v1, a single-file
/// add still works — it falls through to s3-subset MPU.
#[test]
fn update_http_single_file_add_falls_back_without_tzip_mpu_v1() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    // s3-subset only — no tzip-mpu-v1 advertised.
    let srv = Server::start(&archive, &["--serve-protocol", "s3-subset"]);
    let url = format!("{}/out.zip", srv.root());

    let the_file = tmp.path().join("one_shot.txt");
    fs::write(&the_file, b"fallback to s3-subset\n").unwrap();

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "one_shot.txt", "-q"])
        .output()
        .expect("spawn tzip u");
    assert!(
        out.status.success(),
        "tzip u (fallback) failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let ls = tzip(tmp.path(), &["ls", &url]);
    let ls = String::from_utf8_lossy(&ls.stdout);
    assert!(
        ls.contains("one_shot.txt"),
        "fallback must still add the entry; ls: {ls}"
    );
}

// ── WebDAV v1 adapter (#160 phase 5a) ────────────────────────────────────

/// `OPTIONS` on a webdav-v1-enabled server must advertise
/// `DAV: 1` and the WebDAV methods clients probe for. This is
/// what Finder / davfs2 / Cyberduck look at first.
#[test]
fn serve_webdav_options_advertises_dav_1() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );

    let resp = agent()
        .request("OPTIONS", &srv.url)
        .call()
        .expect("OPTIONS must succeed");
    assert_eq!(resp.status(), 200);
    let dav = resp.header("DAV").unwrap_or_default();
    assert!(dav.contains('1'), "DAV header must contain '1', got {dav:?}");
    let allow = resp.header("Allow").unwrap_or_default();
    assert!(allow.contains("PROPFIND"), "Allow must list PROPFIND, got {allow:?}");
}

/// A root `PROPFIND` with Depth: 1 returns a Multi-Status (207)
/// body containing the archive root as a collection + its
/// immediate children. We check for a known top-level dir and
/// a top-level file from the test corpus.
#[test]
fn serve_webdav_propfind_root_lists_immediate_children() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );

    let resp = agent()
        .request("PROPFIND", &srv.url)
        .set("Depth", "1")
        .call()
        .expect("PROPFIND must succeed");
    assert_eq!(resp.status(), 207);
    let ct = resp.header("content-type").unwrap_or_default();
    assert!(ct.contains("xml"), "content-type must be xml, got {ct:?}");
    let body = body(resp);
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("<D:multistatus"), "body: {body}");
    // Root collection and the `corpus` child dir both appear.
    assert!(body.contains("<D:collection/>"), "no collection marker: {body}");
    assert!(body.contains("corpus"), "no corpus child: {body}");
}

/// PROPFIND into a subdirectory lists files contained there.
#[test]
fn serve_webdav_propfind_subdir_lists_entries() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );

    let url = format!("{}/corpus/", srv.url);
    let resp = agent()
        .request("PROPFIND", &url)
        .set("Depth", "1")
        .call()
        .expect("PROPFIND /corpus/ must succeed");
    assert_eq!(resp.status(), 207);
    let body = body(resp);
    let body = String::from_utf8_lossy(&body);
    // `a.txt` and `big.bin` are at corpus root; `sub` is a subdir.
    assert!(body.contains("a.txt"), "corpus/a.txt missing: {body}");
    assert!(body.contains("big.bin"), "corpus/big.bin missing: {body}");
}

/// Depth: 0 lists only the target, no children.
#[test]
fn serve_webdav_propfind_depth_0_target_only() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let resp = agent()
        .request("PROPFIND", &srv.url)
        .set("Depth", "0")
        .call()
        .expect("PROPFIND Depth: 0 must succeed");
    assert_eq!(resp.status(), 207);
    let body = body(resp);
    let body = String::from_utf8_lossy(&body);
    // Depth 0 means the target only — must NOT list children.
    assert!(!body.contains("a.txt"), "Depth 0 must not list children: {body}");
    assert!(!body.contains("corpus/"), "Depth 0 must not list children: {body}");
}

/// Depth: infinity is deliberately rejected — walking an entire
/// archive via PROPFIND would be a DoS vector on big archives.
#[test]
fn serve_webdav_propfind_depth_infinity_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let err = agent()
        .request("PROPFIND", &srv.url)
        .set("Depth", "infinity")
        .call()
        .expect_err("Depth: infinity must 403");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 403),
        other => panic!("unexpected error: {other}"),
    }
}

/// With webdav-v1 (and NOT tzip-v1) enabled, GET of an entry
/// path must still work — WebDAV clients fetch bodies via GET.
#[test]
fn serve_webdav_get_entry_body() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(&archive, &["--serve-protocol", "webdav-v1"]);

    let url = format!("{}/corpus/a.txt", srv.url);
    let (code, r) = fetch(agent().get(&url));
    assert_eq!(code, 200);
    assert_eq!(body(r), b"hello a\n");
}

/// Without webdav-v1 enabled, PROPFIND is rejected (falls through
/// to the read-side dispatcher's 405).
#[test]
fn serve_webdav_propfind_disabled_without_protocol() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start_tzip_v1(&archive, &[]);
    let err = agent()
        .request("PROPFIND", &srv.url)
        .call()
        .expect_err("PROPFIND without webdav-v1 must fail");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 405),
        other => panic!("unexpected error: {other}"),
    }
}

// ── WebDAV v1 writes (#160 phase 5b) ─────────────────────────────────────

/// PUT /<archive>/<entry> adds a new entry. WebDAV conventions:
/// 201 Created on success; subsequent GET returns the body.
#[test]
fn serve_webdav_put_adds_entry() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/new/via-dav.txt", srv.url);
    let resp = agent()
        .put(&url)
        .send_bytes(b"created via WebDAV\n")
        .expect("PUT must succeed");
    assert_eq!(resp.status(), 201);

    let (code, r) = fetch(agent().get(&url));
    assert_eq!(code, 200);
    assert_eq!(body(r), b"created via WebDAV\n");
}

/// DELETE /<archive>/<entry> removes an existing entry. Returns
/// 204 No Content; subsequent GET 404s.
#[test]
fn serve_webdav_delete_removes_entry() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/corpus/a.txt", srv.url);
    let resp = agent().delete(&url).call().expect("DELETE must succeed");
    assert_eq!(resp.status(), 204);

    let (code, _) = fetch(agent().get(&url));
    assert_eq!(code, 404);
}

/// MKCOL writes a persistent directory-marker entry — the dir
/// shows up in PROPFIND immediately, with no follow-up PUT
/// needed. New `ETag` is returned so clients can chain operations.
#[test]
fn serve_webdav_mkcol_creates_persistent_dir_marker() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/empty_dir/", srv.url);
    let resp = agent().request("MKCOL", &url).call().expect("MKCOL must succeed");
    assert_eq!(resp.status(), 201);
    assert!(resp.header("etag").is_some(), "MKCOL must return new ETag");

    // Without a follow-up PUT, PROPFIND at root must list the dir.
    let propfind = agent()
        .request("PROPFIND", &srv.url)
        .set("Depth", "1")
        .call()
        .unwrap();
    let xml = body(propfind);
    let xml = String::from_utf8_lossy(&xml);
    assert!(
        xml.contains("empty_dir"),
        "empty_dir must be in PROPFIND immediately: {xml}"
    );
    // And the ZIP CDR literally contains an `empty_dir/` entry —
    // confirms it's a real dir marker, not just path-inference.
    let ls = tzip(tmp.path(), &["ls", &srv.url]);
    let ls = String::from_utf8_lossy(&ls.stdout);
    assert!(
        ls.contains("empty_dir/"),
        "archive CDR must list empty_dir/: {ls}"
    );
}

/// MKCOL on an already-existing directory is a 405 per RFC 4918
/// §9.3 — "the collection already exists".
#[test]
fn serve_webdav_mkcol_rejects_existing_dir() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/once_dir/", srv.url);

    let r1 = agent().request("MKCOL", &url).call().expect("first MKCOL");
    assert_eq!(r1.status(), 201);

    let err = agent()
        .request("MKCOL", &url)
        .call()
        .expect_err("second MKCOL on same dir must 405");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 405),
        other => panic!("unexpected error: {other}"),
    }
}

/// Existing archive entries survive a MKCOL rewrite byte-for-byte
/// (via `carry_existing_entry`) — a kept text file reads back
/// identical.
#[test]
fn serve_webdav_mkcol_preserves_existing_entries() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );

    let before = tzip(tmp.path(), &["cat", &srv.url, "corpus/a.txt"]);
    assert_eq!(before.stdout, b"hello a\n");

    let mkcol_url = format!("{}/fresh/", srv.url);
    let _ = agent().request("MKCOL", &mkcol_url).call().unwrap();

    let after = tzip(tmp.path(), &["cat", &srv.url, "corpus/a.txt"]);
    assert_eq!(after.stdout, b"hello a\n", "corpus/a.txt must survive MKCOL");
}

/// OPTIONS on a writable WebDAV server advertises the write
/// verbs in `Allow`.
#[test]
fn serve_webdav_options_advertises_writes_when_enabled() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(&archive, &["--serve-protocol", "webdav-v1"]);
    let resp = agent().request("OPTIONS", &srv.url).call().unwrap();
    let allow = resp.header("Allow").unwrap_or_default();
    assert!(allow.contains("PUT"), "Allow must list PUT: {allow:?}");
    assert!(allow.contains("DELETE"), "Allow must list DELETE: {allow:?}");
    assert!(allow.contains("MKCOL"), "Allow must list MKCOL: {allow:?}");
}

/// Under --read-only, WebDAV OPTIONS omits the write verbs from
/// Allow and PUT returns 405.
#[test]
fn serve_webdav_read_only_rejects_writes() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--read-only"],
    );
    let resp = agent().request("OPTIONS", &srv.url).call().unwrap();
    let allow = resp.header("Allow").unwrap_or_default();
    assert!(
        !allow.contains("PUT"),
        "Allow must NOT list PUT under --read-only: {allow:?}"
    );

    let err = agent()
        .put(&format!("{}/nope.txt", srv.url))
        .send_bytes(b"x\n")
        .expect_err("PUT against --read-only must fail");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 405),
        other => panic!("unexpected error: {other}"),
    }
}

/// COPY / MOVE / LOCK / UNLOCK are 501 Not Implemented for v1.
#[test]
fn serve_webdav_rejects_copy_move_lock_as_501() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(&archive, &["--serve-protocol", "webdav-v1"]);
    for verb in ["COPY", "MOVE", "LOCK", "UNLOCK"] {
        let err = agent()
            .request(verb, &srv.url)
            .call()
            .expect_err(&format!("{verb} must 501"));
        match err {
            ureq::Error::Status(code, _) => assert_eq!(code, 501, "{verb}"),
            other => panic!("unexpected error on {verb}: {other}"),
        }
    }
}

// ── tzip-mpu-v1 resumable chunked upload (#160 phase 4b) ─────────────────

fn resumable_start(server_url: &str, archive_basename: &str) -> String {
    let url = format!(
        "{}/{}/_resumable",
        server_url.trim_end_matches('/'),
        archive_basename,
    );
    let resp = agent()
        .post(&url)
        .send_bytes(&[])
        .expect("resumable start must succeed");
    assert_eq!(resp.status(), 201);
    resp.header("X-Tzip-Session-Id").unwrap().to_string()
}

#[test]
fn serve_resumable_full_roundtrip_two_chunks() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "tzip-v1", "--serve-protocol", "tzip-mpu-v1"],
    );
    let session = resumable_start(srv.root(), "out.zip");

    // Upload a body in two chunks: "hello " + "resumable\n".
    let chunk1 = b"hello ";
    let chunk2 = b"resumable\n";

    let base = format!("{}/out.zip/_resumable/{}", srv.root(), session);

    let r1 = agent()
        .request("PATCH", &base)
        .set("Content-Range", "bytes 0-5/*")
        .send_bytes(chunk1)
        .expect("first PATCH");
    assert_eq!(r1.status(), 200);
    assert_eq!(r1.header("X-Tzip-Committed-Offset").unwrap(), "6");

    let r2 = agent()
        .request("PATCH", &base)
        .set("Content-Range", "bytes 6-15/*")
        .send_bytes(chunk2)
        .expect("second PATCH");
    assert_eq!(r2.status(), 200);
    assert_eq!(r2.header("X-Tzip-Committed-Offset").unwrap(), "16");

    // GET should report the same committed offset.
    let rget = agent().get(&base).call().expect("GET committed offset");
    assert_eq!(rget.header("X-Tzip-Committed-Offset").unwrap(), "16");

    // Complete.
    let complete_url = format!("{}/complete", base);
    let rc = agent()
        .post(&complete_url)
        .set("X-Tzip-Entry-Name", "resume/hello.txt")
        .send_bytes(&[])
        .expect("complete");
    assert_eq!(rc.status(), 200);
    assert!(rc.header("etag").is_some());

    // The new entry reads back via tzip-v1 /<entry>.
    let cat = tzip(tmp.path(), &["cat", &format!("{}/out.zip", srv.root()), "resume/hello.txt"]);
    assert_eq!(cat.stdout, b"hello resumable\n");
}

#[test]
fn serve_resumable_patch_rejects_wrong_offset() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(&archive, &["--serve-protocol", "tzip-mpu-v1"]);
    let session = resumable_start(srv.root(), "out.zip");
    let base = format!("{}/out.zip/_resumable/{}", srv.root(), session);

    // Try to PATCH starting at offset 10 when nothing committed.
    let err = agent()
        .request("PATCH", &base)
        .set("Content-Range", "bytes 10-19/*")
        .send_bytes(b"out-of-order")
        .expect_err("out-of-order PATCH must 409");
    match err {
        ureq::Error::Status(code, resp) => {
            assert_eq!(code, 409);
            // Server surfaces its actual committed offset so the
            // client knows where to resume.
            assert_eq!(resp.header("X-Tzip-Committed-Offset").unwrap(), "0");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn serve_resumable_abort_removes_session() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(&archive, &["--serve-protocol", "tzip-mpu-v1"]);
    let session = resumable_start(srv.root(), "out.zip");
    let base = format!("{}/out.zip/_resumable/{}", srv.root(), session);

    let resp = agent().delete(&base).call().expect("DELETE must succeed");
    assert_eq!(resp.status(), 204);

    // A subsequent GET must 404.
    let err = agent().get(&base).call().expect_err("GET after abort must 404");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 404),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn serve_resumable_rejected_without_tzip_mpu_v1() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start_tzip_v1(&archive, &[]);
    let url = format!("{}/out.zip/_resumable", srv.root());
    let err = agent()
        .post(&url)
        .send_bytes(&[])
        .expect_err("resumable without tzip-mpu-v1 must fail");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 405),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn serve_resumable_complete_rejects_missing_entry_name() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(&archive, &["--serve-protocol", "tzip-mpu-v1"]);
    let session = resumable_start(srv.root(), "out.zip");
    let base = format!("{}/out.zip/_resumable/{}", srv.root(), session);

    let _ = agent()
        .request("PATCH", &base)
        .set("Content-Range", "bytes 0-2/*")
        .send_bytes(b"abc")
        .expect("PATCH");

    let complete_url = format!("{}/complete", base);
    let err = agent()
        .post(&complete_url)
        .send_bytes(&[])
        .expect_err("complete without X-Tzip-Entry-Name must 400");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 400),
        other => panic!("unexpected error: {other}"),
    }
}

// ── Stale-session GC (follow-up to #171) ─────────────────────────────────

/// Server with `TZIP_SERVE_GC_MAX_AGE_SECS=0` reaps every existing
/// resumable session the next time a new one starts.
#[test]
fn serve_resumable_stale_sessions_reaped_on_next_start() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let mut child = Command::new(tzip_bin())
        .arg("serve")
        .arg(&archive)
        .args(["--serve-protocol", "tzip-mpu-v1"])
        .env("TZIP_SERVE_GC_MAX_AGE_SECS", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tzip serve");
    let mut line = String::new();
    BufReader::new(child.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let base_url = line
        .split_whitespace()
        .find(|w| w.starts_with("http://"))
        .unwrap()
        .to_string();
    let srv_root = {
        let after = &base_url["http://".len()..];
        let slash = after.find('/').unwrap();
        base_url[..("http://".len() + slash)].to_string()
    };

    let start_url = format!("{}/out.zip/_resumable", srv_root);
    let r1 = agent().post(&start_url).send_bytes(&[]).unwrap();
    let session_id = r1.header("X-Tzip-Session-Id").unwrap().to_string();
    let stage_dir = tmp.path().join(".tzip-serve-resumable").join(&session_id);
    assert!(stage_dir.exists(), "session staging dir should exist");

    // Start a second session. With GC_MAX_AGE_SECS=0 the first gets
    // reaped (it's >0 seconds old).
    let _ = agent().post(&start_url).send_bytes(&[]).unwrap();

    assert!(
        !stage_dir.exists(),
        "stale session staging dir must be reaped on next start"
    );

    // And the registry entry is gone.
    let err = agent()
        .get(&format!("{}/out.zip/_resumable/{}", srv_root, session_id))
        .call()
        .expect_err("GET on reaped session must 404");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 404),
        other => panic!("unexpected error: {other}"),
    }

    let _ = child.kill();
    let _ = child.wait();
}

/// Default 24h window — a fresh second session must NOT reap the
/// first. Regression guard for the "don't nuke live uploads" story.
#[test]
fn serve_resumable_live_sessions_not_reaped_under_default() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(&archive, &["--serve-protocol", "tzip-mpu-v1"]);
    let start_url = format!("{}/out.zip/_resumable", srv.root());
    let r1 = agent().post(&start_url).send_bytes(&[]).unwrap();
    let session_id = r1.header("X-Tzip-Session-Id").unwrap().to_string();

    let _ = agent().post(&start_url).send_bytes(&[]).unwrap();

    let r = agent()
        .get(&format!("{}/out.zip/_resumable/{}", srv.root(), session_id))
        .call()
        .expect("GET on fresh session must still succeed");
    assert_eq!(r.status(), 200);
}

/// Same GC story for s3-subset CreateMultipartUpload.
#[test]
fn serve_s3_subset_stale_uploads_reaped_on_next_create() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let mut child = Command::new(tzip_bin())
        .arg("serve")
        .arg(&archive)
        .args(["--serve-protocol", "s3-subset"])
        .env("TZIP_SERVE_GC_MAX_AGE_SECS", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tzip serve");
    let mut line = String::new();
    BufReader::new(child.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let base_url = line
        .split_whitespace()
        .find(|w| w.starts_with("http://"))
        .unwrap()
        .to_string();
    let srv_root = {
        let after = &base_url["http://".len()..];
        let slash = after.find('/').unwrap();
        base_url[..("http://".len() + slash)].to_string()
    };

    let create_url = format!("{}/out.zip?uploads", srv_root);
    let r1 = agent().post(&create_url).send_bytes(&[]).unwrap();
    let body1 = {
        let mut v = String::new();
        r1.into_reader().read_to_string(&mut v).unwrap();
        v
    };
    let upload_id = xml_value(&body1, "UploadId");
    let stage_dir = tmp.path().join(".tzip-serve-mpu").join(&upload_id);
    assert!(stage_dir.exists(), "mpu staging dir should exist");

    let _ = agent().post(&create_url).send_bytes(&[]).unwrap();

    assert!(
        !stage_dir.exists(),
        "stale s3-subset upload staging dir must be reaped"
    );

    let _ = child.kill();
    let _ = child.wait();
}
