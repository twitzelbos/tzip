//! WebDAV LOCK / UNLOCK — Phase 5c of #160.
//!
//! Standalone test binary so tests/cmd/serve.rs stays under the
//! deslop 2000-line cap.

use std::fs;
use std::io::{BufRead, BufReader};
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
    assert!(out.status.success(), "tzip {:?} failed", args);
    out
}

fn make_corpus(root: &Path) {
    fs::create_dir_all(root.join("corpus")).unwrap();
    fs::write(root.join("corpus/a.txt"), b"hello a\n").unwrap();
}

struct Server {
    child: Child,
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
        let mut line = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line
            .split_whitespace()
            .find(|w| w.starts_with("http://"))
            .expect("startup URL in stderr")
            .to_string();
        Server { child, url }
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

const LOCKINFO: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>mailto:test@tzip</D:href></D:owner>
</D:lockinfo>"#;

/// LOCK /<archive>/<entry> returns 200 + `Lock-Token` header +
/// a `<lockdiscovery>` XML body carrying the opaquelocktoken.
#[test]
fn serve_webdav_lock_grants_exclusive_lock() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/corpus/a.txt", srv.url);

    let resp = agent()
        .request("LOCK", &url)
        .set("Content-Type", "application/xml")
        .send_bytes(LOCKINFO.as_bytes())
        .expect("LOCK");
    assert_eq!(resp.status(), 200);
    let token_hdr = resp.header("Lock-Token").unwrap_or_default().to_string();
    assert!(
        token_hdr.contains("opaquelocktoken:"),
        "Lock-Token must carry opaquelocktoken: {token_hdr}"
    );
    let mut body = String::new();
    resp.into_reader().read_to_string(&mut body).unwrap();
    assert!(body.contains("<D:activelock>"), "body must have activelock: {body}");
    assert!(body.contains("<D:owner>"), "body must echo owner: {body}");
}

/// After LOCK, a bare PUT (no `If` header) is 423 Locked.
#[test]
fn serve_webdav_put_without_token_on_locked_entry_is_423() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/corpus/a.txt", srv.url);

    let _ = agent()
        .request("LOCK", &url)
        .send_bytes(LOCKINFO.as_bytes())
        .unwrap();

    let err = agent()
        .put(&url)
        .send_bytes(b"should be blocked\n")
        .expect_err("PUT without token must 423");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 423),
        other => panic!("unexpected error: {other}"),
    }
}

/// With the matching lock token in the `If` header, PUT succeeds.
#[test]
fn serve_webdav_put_with_matching_token_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/corpus/a.txt", srv.url);

    let lock_resp = agent()
        .request("LOCK", &url)
        .send_bytes(LOCKINFO.as_bytes())
        .unwrap();
    let token_hdr = lock_resp.header("Lock-Token").unwrap().to_string();

    let r = agent()
        .put(&url)
        .set("If", &format!("({})", token_hdr))
        .send_bytes(b"allowed by token\n")
        .expect("PUT with matching token");
    assert_eq!(r.status(), 201);
}

/// UNLOCK with the matching token returns 204 and subsequent PUT
/// (no If header) succeeds.
#[test]
fn serve_webdav_unlock_releases_lock() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(
        &archive,
        &["--serve-protocol", "webdav-v1", "--serve-protocol", "tzip-v1"],
    );
    let url = format!("{}/corpus/a.txt", srv.url);

    let lock_resp = agent()
        .request("LOCK", &url)
        .send_bytes(LOCKINFO.as_bytes())
        .unwrap();
    let token_hdr = lock_resp.header("Lock-Token").unwrap().to_string();

    let unlock_resp = agent()
        .request("UNLOCK", &url)
        .set("Lock-Token", &token_hdr)
        .call()
        .unwrap();
    assert_eq!(unlock_resp.status(), 204);

    let r = agent()
        .put(&url)
        .send_bytes(b"no token needed after unlock\n")
        .expect("PUT after UNLOCK");
    assert_eq!(r.status(), 201);
}

/// A second LOCK on the already-locked resource is 423.
#[test]
fn serve_webdav_double_lock_is_423() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(&archive, &["--serve-protocol", "webdav-v1"]);
    let url = format!("{}/corpus/a.txt", srv.url);

    let _ = agent().request("LOCK", &url).send_bytes(LOCKINFO.as_bytes()).unwrap();
    let err = agent()
        .request("LOCK", &url)
        .send_bytes(LOCKINFO.as_bytes())
        .expect_err("second LOCK must 423");
    match err {
        ureq::Error::Status(code, _) => assert_eq!(code, 423),
        other => panic!("unexpected error: {other}"),
    }
}

/// OPTIONS advertises `DAV: 1, 2` and lists LOCK/UNLOCK in Allow.
#[test]
fn serve_webdav_options_advertises_dav_2() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");
    let srv = Server::start(&archive, &["--serve-protocol", "webdav-v1"]);

    let resp = agent().request("OPTIONS", &srv.url).call().unwrap();
    let dav = resp.header("DAV").unwrap_or_default();
    assert!(dav.contains('2'), "DAV header must include '2': {dav:?}");
    let allow = resp.header("Allow").unwrap_or_default();
    assert!(allow.contains("LOCK"), "Allow must list LOCK: {allow:?}");
    assert!(allow.contains("UNLOCK"), "Allow must list UNLOCK: {allow:?}");
}
