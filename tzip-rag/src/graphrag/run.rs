//! Subprocess invocation of upstream `graphrag index`.
//!
//! Key properties:
//!
//! * **Live stderr**: GraphRAG is chatty (indexing minutes to hours
//!   depending on corpus size and model). We stream stderr line-by-
//!   line into our own stderr with a `tzip graphrag:` prefix so
//!   operators get continuous visibility without one indistinguishable
//!   wall of text.
//! * **No API key on argv or on disk**: we set the env var the
//!   generated `settings.yaml` references (defaults to
//!   `GRAPHRAG_API_KEY`), propagated from the operator's own process
//!   env. The YAML uses `api_key: ${VAR_NAME}` substitution — upstream
//!   expands at load time.
//! * **No timeout**: indexing time is unbounded by design. Operators
//!   add their own wall-clock limits.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

/// Resolve a `graphrag` binary name/path to an absolute path. On
/// success returns the resolved path; on failure returns a clear
/// error suggesting `pip install graphrag`.
pub fn resolve_graphrag_bin(bin: &str) -> Result<PathBuf> {
    // If the operator passed an explicit path (contains '/' or exists
    // directly), accept it as-is modulo existence check.
    let direct = Path::new(bin);
    if direct.is_absolute() || bin.contains(std::path::MAIN_SEPARATOR) {
        if direct.exists() {
            return Ok(direct.to_path_buf());
        }
        bail!(
            "graphrag binary {bin} not found. \
             Either fix the path, or `pip install graphrag` and drop --graphrag-bin."
        );
    }

    // PATH resolution.
    let path_env =
        std::env::var_os("PATH").ok_or_else(|| anyhow!("PATH env var is unset"))?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Ok(candidate);
        }
        // Windows-style — probably never in play on our targets, but
        // cheap to try.
        let with_ext = dir.join(format!("{bin}.exe"));
        if with_ext.is_file() {
            return Ok(with_ext);
        }
    }

    bail!(
        "graphrag binary `{bin}` not found on PATH. \
         Install with `pip install graphrag` (requires Python >=3.11,<3.14)."
    )
}

/// Invokes `<bin> index --root <staging>`. Streams stderr live with
/// our prefix. Returns `Ok(())` on exit code 0; `Err` with the exit
/// code and a captured tail of stderr otherwise.
pub fn run_index(staging: &Path, bin: &str, _api_key_env: &str) -> Result<()> {
    run_index_with_args(staging, bin, &[])
}

/// Same as `run_index` but accepts extra argv entries to append after
/// `--root <staging>`. Useful for tests that want to pass a flag the
/// stub binary recognises.
pub fn run_index_with_args(staging: &Path, bin: &str, extra: &[String]) -> Result<()> {
    let abs_bin = resolve_graphrag_bin(bin)?;

    let mut cmd = Command::new(&abs_bin);
    cmd.arg("index")
        .arg("--root")
        .arg(staging)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for e in extra {
        cmd.arg(e);
    }

    // We DO NOT clear env — operator's API key env var (default
    // GRAPHRAG_API_KEY) must reach the subprocess for ${VAR}
    // substitution in settings.yaml to resolve. The subprocess will
    // inherit it from us by default.

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn {}", abs_bin.display()))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // Tail buffer for diagnostics on non-zero exit.
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::with_capacity(64)));

    // One thread per stream — we DON'T buffer the whole run in
    // memory; each line is handed through immediately. Tail holds
    // the last 50 lines for the error path.
    let stderr_tail = Arc::clone(&tail);
    let stderr_h = stderr.map(|s| {
        thread::spawn(move || {
            let reader = BufReader::new(s);
            for line in reader.lines().map_while(|r| r.ok()) {
                eprintln!("tzip graphrag: {line}");
                let mut t = stderr_tail.lock().unwrap();
                if t.len() >= 50 {
                    t.pop_front();
                }
                t.push_back(line);
            }
        })
    });

    // stdout — graphrag writes less here but we mirror it to our
    // stdout so operators see progress tables etc.
    let stdout_h = stdout.map(|s| {
        thread::spawn(move || {
            let reader = BufReader::new(s);
            for line in reader.lines().map_while(|r| r.ok()) {
                println!("{line}");
            }
        })
    });

    let status = child
        .wait()
        .context("wait on graphrag subprocess")?;

    // Join the pipe-draining threads before interpreting status so
    // their final lines land in the tail before we read it.
    if let Some(h) = stdout_h {
        let _ = h.join();
    }
    if let Some(h) = stderr_h {
        let _ = h.join();
    }

    if !status.success() {
        let tail_lines = {
            let t = tail.lock().unwrap();
            t.iter().cloned().collect::<Vec<_>>()
        };
        let joined = tail_lines.join("\n  ");
        let code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
        bail!(
            "graphrag index exited with status {code}; last stderr lines:\n  {joined}\n\
             Pass --keep-staging to inspect intermediate outputs under the staging dir."
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_missing_bin_errors_with_pip_hint() {
        let err = resolve_graphrag_bin("definitely-not-a-real-binary-at-all").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("not found on PATH"), "got: {msg}");
        assert!(msg.contains("pip install graphrag"), "got: {msg}");
    }

    #[test]
    fn resolve_absolute_missing_path_errors() {
        let err = resolve_graphrag_bin("/does/not/exist/graphrag").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("not found"), "got: {msg}");
    }

    #[cfg(unix)]
    #[test]
    fn run_index_streams_and_returns_ok_on_success() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        // Minimal stub: creates output/documents.parquet-marker, exits 0
        let stub = tmp.path().join("stub.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\n\
             echo \"stub: $@\" >&2\n\
             mkdir -p \"$3/output\"\n\
             touch \"$3/output/documents.parquet\"\n\
             exit 0\n",
        )
        .unwrap();
        let mut perm = std::fs::metadata(&stub).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&stub, perm).unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        run_index(&staging, stub.to_str().unwrap(), "KEY").unwrap();
        assert!(staging.join("output/documents.parquet").exists());
    }

    #[cfg(unix)]
    #[test]
    fn run_index_surfaces_nonzero_exit_with_tail() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let stub = tmp.path().join("fail.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\n\
             echo \"err line 1\" >&2\n\
             echo \"err line 2\" >&2\n\
             exit 7\n",
        )
        .unwrap();
        let mut perm = std::fs::metadata(&stub).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&stub, perm).unwrap();

        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let err = run_index(&staging, stub.to_str().unwrap(), "KEY").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("status 7"), "got: {msg}");
        assert!(msg.contains("err line 1"), "got: {msg}");
        assert!(msg.contains("err line 2"), "got: {msg}");
    }
}
