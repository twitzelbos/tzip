//! Client-side resumable chunked upload — follow-up to #171.
//!
//! Standalone test binary so the main `tests/cmd/serve.rs` stays
//! under the deslop `long-file` 2000-line cap.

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
    assert!(
        out.status.success(),
        "tzip {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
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

    fn root(&self) -> &str {
        let after = &self.url["http://".len()..];
        let slash = after.find('/').unwrap();
        &self.url[..("http://".len() + slash)]
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `TZIP_CLIENT_RESUMABLE_MIN_BYTES=1` forces the chunked-upload
/// path even on tiny files; the entry must still land end-to-end.
#[test]
fn update_http_single_file_uses_resumable_above_threshold() {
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

    let the_file = tmp.path().join("resume_me.txt");
    fs::write(&the_file, b"content pushed via resumable chunked upload\n").unwrap();

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "resume_me.txt", "-q"])
        .env("TZIP_CLIENT_RESUMABLE_MIN_BYTES", "1")
        .output()
        .expect("spawn tzip u");
    assert!(
        out.status.success(),
        "tzip u (resumable) failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let cat = tzip(tmp.path(), &["cat", &url, "resume_me.txt"]);
    assert_eq!(cat.stdout, b"content pushed via resumable chunked upload\n");

    let cat = tzip(tmp.path(), &["cat", &url, "corpus/a.txt"]);
    assert_eq!(cat.stdout, b"hello a\n");
}

/// Default threshold (16 MiB): a tiny file sticks with the
/// one-POST path. Regression guard for "don't invoke resumable
/// for every tiny upload."
#[test]
fn update_http_single_file_below_threshold_uses_post() {
    let tmp = tempfile::tempdir().unwrap();
    make_corpus(tmp.path());
    tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive = tmp.path().join("out.zip");

    let srv = Server::start(
        &archive,
        &["--serve-protocol", "tzip-v1", "--serve-protocol", "tzip-mpu-v1"],
    );
    let url = format!("{}/out.zip", srv.root());
    let the_file = tmp.path().join("tiny.txt");
    fs::write(&the_file, b"small\n").unwrap();

    let out = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(["u", &url, "tiny.txt", "-q"])
        .output()
        .expect("spawn tzip u");
    assert!(
        out.status.success(),
        "tzip u (post path) failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let cat = tzip(tmp.path(), &["cat", &url, "tiny.txt"]);
    assert_eq!(cat.stdout, b"small\n");
}
