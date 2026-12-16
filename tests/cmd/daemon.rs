//! End-to-end `tzip daemon` lifecycle tests (#190 phase 1). Unix
//! only — `signal-hook` + PID file cleanup are the only interesting
//! platform-specific bits.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run_tzip(cwd: &Path, args: &[&str]) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("spawn tzip");
    assert!(
        out.status.success(),
        "tzip {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

/// Spawn `tzip daemon` in the background with the given config +
/// pid-file. Block briefly until the pid file shows up, then return
/// the Child + pid-file path for the test to drive.
fn spawn_daemon(config: &Path, pid_file: &Path) -> Child {
    let child = Command::new(tzip_bin())
        .args([
            "daemon",
            "--config",
            config.to_str().unwrap(),
            "--pid-file",
            pid_file.to_str().unwrap(),
        ])
        .stderr(Stdio::inherit())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn tzip daemon");

    // Poll for the pid file. 5 s is plenty — serve startup is a
    // single CDR parse plus a tiny_http bind.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if pid_file.exists() {
            return child;
        }
        thread::sleep(Duration::from_millis(50));
    }
    // Daemon didn't come up — kill + fail.
    let mut c = child;
    let _ = c.kill();
    let _ = c.wait();
    panic!(
        "tzip daemon did not create pid file {} within 5 s",
        pid_file.display()
    );
}

fn send_sigterm(pid: u32) {
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

#[test]
fn daemon_writes_pid_file_and_removes_it_on_sigterm() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"hello\n").unwrap();
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "a.txt", "-q"],
    );

    let config = tmp.path().join("config.json");
    fs::write(
        &config,
        format!(
            r#"{{"listen":"127.0.0.1:0","archives":[{{"path":"{}"}}],"protocols":["tzip-v1"]}}"#,
            tmp.path().join("out.zip").display()
        ),
    )
    .unwrap();

    let pid_file = tmp.path().join("tzipd.pid");
    let mut child = spawn_daemon(&config, &pid_file);

    // PID file content must match the child's process ID.
    let pid_text = fs::read_to_string(&pid_file).expect("read pid file");
    let pid_in_file: u32 = pid_text.trim().parse().expect("pid parses as u32");
    assert_eq!(pid_in_file, child.id(),
        "pid file content must match daemon pid; got {pid_in_file} vs {}", child.id());

    // SIGTERM and wait for exit; expect the pidfile to vanish.
    send_sigterm(child.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().unwrap() {
            Some(_status) => break,
            None => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("daemon did not exit on SIGTERM within 5 s");
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    assert!(
        !pid_file.exists(),
        "pid file should be removed on SIGTERM; still at {}",
        pid_file.display(),
    );
}

#[test]
fn daemon_refuses_to_start_with_stale_pid_file() {
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("tzipd.pid");
    // Plant a stale PID file as if a prior daemon crashed.
    fs::write(&pid_file, "99999\n").unwrap();

    fs::write(tmp.path().join("a.txt"), b"x").unwrap();
    run_tzip(tmp.path(), &["create", "out.zip", "a.txt", "-q"]);
    let config = tmp.path().join("config.json");
    fs::write(
        &config,
        format!(
            r#"{{"listen":"127.0.0.1:0","archives":[{{"path":"{}"}}],"protocols":["tzip-v1"]}}"#,
            tmp.path().join("out.zip").display()
        ),
    )
    .unwrap();

    let out = Command::new(tzip_bin())
        .args([
            "daemon",
            "--config",
            config.to_str().unwrap(),
            "--pid-file",
            pid_file.to_str().unwrap(),
        ])
        .output()
        .expect("spawn tzip daemon");
    assert!(
        !out.status.success(),
        "daemon must refuse to clobber an existing pid file"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to clobber") || stderr.contains("already"),
        "stderr should name the stale-pid conflict; got {stderr:?}"
    );
}

#[test]
fn daemon_rejects_config_with_no_archives() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config.json");
    fs::write(&config, r#"{"archives":[]}"#).unwrap();
    let out = Command::new(tzip_bin())
        .args(["daemon", "--config", config.to_str().unwrap()])
        .output()
        .expect("spawn tzip daemon");
    assert!(
        !out.status.success(),
        "daemon must bail on an empty archives list"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no `archives`") || stderr.contains("add at least one"),
        "stderr should name the missing-archives error; got {stderr:?}"
    );
}
