//! `GET /healthz` end-to-end tests (#190 phase 2). Spawns the real
//! `tzip serve` binary, probes the endpoint via plain HTTP, and
//! verifies the JSON shape orchestrators depend on.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn tzip(cwd: &Path, args: &[&str]) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("spawn tzip");
    assert!(
        out.status.success(),
        "tzip {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn make_corpus(root: &Path) {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join("a.txt"), b"hello\n").unwrap();
    fs::write(root.join("b.txt"), b"world\n").unwrap();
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
            .unwrap_or_else(|| panic!("no URL in startup line: {line:?}"))
            .to_string();
        Server { child, url }
    }
    fn root(&self) -> String {
        let after_scheme = &self.url["http://".len()..];
        let slash = after_scheme.find('/').unwrap();
        self.url[..("http://".len() + slash)].to_string()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn get(url: &str) -> (u16, String, Vec<u8>) {
    let resp = ureq::get(url).call().unwrap();
    let status = resp.status();
    let ct = resp.header("content-type").unwrap_or_default().to_string();
    let mut body = Vec::new();
    resp.into_reader().read_to_end(&mut body).unwrap();
    (status, ct, body)
}

/// `/healthz` returns 200 + JSON with the stable shape dashboards
/// / probes rely on (status, archive, uptime_seconds, protocols,
/// read_only).
#[test]
fn healthz_returns_ok_json_on_fresh_archive() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let s = Server::start(
        &tmp.path().join("out.zip"),
        &["--serve-protocol", "tzip-v1"],
    );
    let (code, ct, body) = get(&format!("{}/healthz", s.root()));
    assert_eq!(code, 200);
    assert_eq!(ct, "application/json");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["status"], "ok");
    assert_eq!(v["archive"], "out.zip");
    assert_eq!(v["read_only"], false);
    assert!(v["uptime_seconds"].as_u64().is_some());
    assert_eq!(v["protocols"], serde_json::json!(["tzip-v1"]));
}

/// `--read-only` + multi-protocol propagates into the JSON so an
/// orchestrator can alert on "this NAS archive should always be RO".
#[test]
fn healthz_reflects_read_only_flag() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(&tmp.path().join("corpus"));
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let s = Server::start(
        &tmp.path().join("out.zip"),
        &[
            "--serve-protocol", "tzip-v1",
            "--serve-protocol", "s3-subset",
            "--read-only",
        ],
    );
    let (code, _ct, body) = get(&format!("{}/healthz", s.root()));
    assert_eq!(code, 200);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["read_only"], true);
    assert_eq!(v["protocols"], serde_json::json!(["tzip-v1", "s3-subset"]));
}
