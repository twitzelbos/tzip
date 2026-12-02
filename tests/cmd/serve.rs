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
    let srv = Server::start(&tmp.path().join("out.zip"), &[]);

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
    let srv = Server::start(&tmp.path().join("out.zip"), &[]);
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
        let srv = Server::start(&tmp.path().join(name), &[]);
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
        let srv = Server::start(&archive, &[]);
        let (code, _) = fetch(a.get(&format!("{}/corpus/a.txt", srv.url)));
        assert_eq!(code, 403);
        // The raw archive is still served (encrypted bytes) — a
        // client with the password decrypts it itself.
        let cat = tzip(tmp.path(), &["cat", &srv.url, "corpus/a.txt", "-p", "hunter2"]);
        assert_eq!(cat.stdout, b"hello a\n");
    }
    {
        let srv = Server::start(&archive, &["-p", "hunter2"]);
        let (code, r) = fetch(a.get(&format!("{}/corpus/big.bin", srv.url)).set("Range", "bytes=5-9"));
        assert_eq!(code, 206);
        assert_eq!(body(r), &big_body()[5..10]);
    }
    {
        let srv = Server::start(&archive, &["-p", "wrong"]);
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
    let srv = Server::start(&archive, &[]);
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
            .args(["serve", spec])
            .output()
            .unwrap();
        assert!(!out.status.success(), "serve {spec} should fail");
    }
}
