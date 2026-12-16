//! `tzip daemon` — minimum-viable phase 1 of #190 (`tzipd`).
//!
//! Wraps `tzip serve` with:
//!
//! 1. A JSON config file (default `~/.config/tzipd/config.json`)
//!    that declares which archive to serve, what to listen on, and
//!    which wire protocols to enable. Keeps operators from passing
//!    a dozen flags on the systemd ExecStart line.
//! 2. A PID file so the host init system (`systemd --user`, a
//!    Synology container healthcheck, a `pkill $(cat pidfile)`
//!    teardown) can locate + reap the running daemon. The PID file
//!    is removed on clean exit via RAII.
//!
//! What's intentionally OUT of this first PR:
//!
//! - **Multi-archive routing**. The config schema already carries
//!   `[[archive]]` as an array, but only the first entry is served
//!   today. Routing a shared port across N archives is a focused
//!   follow-up (needs `tzip serve` to grow a URL-prefix-dispatcher
//!   first, which touches enough of serve/mod.rs to deserve its own
//!   PR).
//! - **Watch-folder ingestion**. The `tzip ingest` subcommand
//!   already exists (#184); invoking it from the daemon on inbox
//!   dir events is phase 2.
//! - **`/healthz` endpoint**. Belongs inside `tzip serve` rather
//!   than the daemon wrapper. Separate PR.
//! - **SPK packaging** + **systemd unit** shipping. Operators can
//!   write their own for now; a reference unit will ship with the
//!   packaging PR.
//! - **Graceful SIGTERM**. Today the daemon exits on SIGTERM with
//!   whatever default tiny_http gives us. For a phase-1 scaffolding
//!   this is acceptable; a proper unblock+drain belongs with the
//!   health-endpoint PR.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

use crate::cli::DaemonArgs;
use crate::serve::{ServeOptions, ServeProtocol};

/// JSON config file schema. `serde(deny_unknown_fields)` so a typo
/// in a future-version config aimed at an older daemon errors loud
/// instead of silently ignoring the directive.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DaemonConfig {
    /// Listen address (host:port). `port = 0` picks a free port.
    #[serde(default = "default_listen")]
    listen: String,
    /// Archives to serve. Phase 1 serves only the first entry; see
    /// module docs for the follow-up on multi-archive routing.
    #[serde(default)]
    archives: Vec<DaemonArchive>,
    /// Wire protocols to enable. Defaults match
    /// `tzip serve --serve-protocol tzip-v1 --serve-protocol s3-subset`.
    #[serde(default = "default_protocols")]
    protocols: Vec<String>,
    /// Worker thread count. Falls through to `tzip serve`'s default
    /// (`8`) when omitted.
    #[serde(default = "default_threads")]
    threads: usize,
    /// Force every protocol into read-only mode.
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DaemonArchive {
    path: PathBuf,
    /// Password for AES-encrypted entries. Keep this file 0600 if
    /// you put one here.
    #[serde(default)]
    password: Option<String>,
}

fn default_listen() -> String {
    "127.0.0.1:0".to_string()
}
fn default_protocols() -> Vec<String> {
    vec!["tzip-v1".to_string(), "s3-subset".to_string()]
}
fn default_threads() -> usize {
    8
}

/// Entry point.
pub fn run(args: DaemonArgs) -> Result<()> {
    let config_path = match &args.config {
        Some(p) => p.clone(),
        None => default_config_path()?,
    };
    let cfg = load_config(&config_path)?;
    if cfg.archives.is_empty() {
        bail!(
            "tzipd config {} has no `archives` entries — add at least one \
             `{{\"path\": \"/path/to/archive.zip\"}}`",
            config_path.display(),
        );
    }
    // Phase 1: serve only the first archive. A warning surfaces the
    // scope limit so operators stop assuming the full list is live.
    if cfg.archives.len() > 1 && !args.quiet {
        eprintln!(
            "tzipd: {} archives declared but phase-1 serves only the first \
             ({}); multi-archive routing is a follow-up to #190",
            cfg.archives.len(),
            cfg.archives[0].path.display(),
        );
    }
    let first = &cfg.archives[0];

    let protocols: Result<Vec<ServeProtocol>> = cfg
        .protocols
        .iter()
        .map(|n| ServeProtocol::parse(n))
        .collect();
    let protocols = protocols?;
    if protocols.is_empty() {
        bail!(
            "tzipd config {} enables no `protocols` — add at least one of \
             \"tzip-v1\", \"s3-subset\", \"tzip-mpu-v1\", \"webdav-v1\"",
            config_path.display(),
        );
    }

    // PID file: write, hold a RAII guard so it gets cleaned up on
    // normal exit. A crash (`kill -9`, SIGSEGV) leaves a stale PID;
    // the next `tzip daemon` start refuses to overwrite it, which
    // gives the operator a chance to notice before double-starting.
    let _pid_guard = match &args.pid_file {
        Some(p) => Some(PidFile::create(p)?),
        None => None,
    };

    // SIGTERM / SIGINT: tiny_http's `recv()` blocks forever, so a
    // Rust `Drop` on PidFile never runs on signal-driven shutdown.
    // Install a sidekick thread that sigwaits, removes the PID
    // file explicitly, then calls `exit(0)` so the host init
    // system gets a clean exit code.
    if let Some(path) = args.pid_file.clone() {
        use signal_hook::{consts::{SIGINT, SIGTERM}, iterator::Signals};
        let mut sigs = Signals::new([SIGINT, SIGTERM])
            .context("install SIGINT/SIGTERM handler")?;
        std::thread::spawn(move || {
            if let Some(sig) = sigs.forever().next() {
                eprintln!("tzipd: signal {} — shutting down", sig);
                let _ = std::fs::remove_file(&path);
                std::process::exit(0);
            }
        });
    }

    if !args.quiet {
        eprintln!(
            "tzipd: config {}, archive {}, listen {}, protocols [{}]",
            config_path.display(),
            first.path.display(),
            cfg.listen,
            cfg.protocols.join(", "),
        );
    }

    let serve_opts = ServeOptions {
        archive: first.path.clone(),
        listen: cfg.listen.clone(),
        password: first.password.clone(),
        threads: cfg.threads.max(1),
        quiet: args.quiet,
        verbose: args.verbose,
        serve_protocols: protocols,
        read_only: cfg.read_only,
    };
    crate::serve::run(serve_opts)
}

fn load_config(path: &Path) -> Result<DaemonConfig> {
    let bytes = fs::read(path)
        .with_context(|| format!("read tzipd config {}", path.display()))?;
    let cfg: DaemonConfig = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse tzipd config {}", path.display()))?;
    Ok(cfg)
}

fn default_config_path() -> Result<PathBuf> {
    // Honor $XDG_CONFIG_HOME, fall back to $HOME/.config.
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("tzipd").join("config.json"));
        }
    }
    let home = std::env::var("HOME")
        .map_err(|_| anyhow!("$HOME is not set — pass --config explicitly"))?;
    Ok(PathBuf::from(home).join(".config").join("tzipd").join("config.json"))
}

/// Write a PID file on construction; remove it on Drop. Refuses to
/// clobber an existing PID file (`O_CREAT | O_EXCL` semantics).
struct PidFile {
    path: PathBuf,
}

impl PidFile {
    fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("create parent dir for PID file {}", path.display())
                })?;
            }
        }
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        let mut f = opts.open(path).with_context(|| {
            format!(
                "create PID file {} (refusing to clobber existing) \
                 — another tzipd may be running; verify with `cat {}` \
                 and remove the file if the prior process is gone",
                path.display(),
                path.display(),
            )
        })?;
        use std::io::Write as _;
        writeln!(f, "{}", std::process::id())
            .with_context(|| format!("write PID to {}", path.display()))?;
        Ok(Self { path: path.to_path_buf() })
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
    }

    #[test]
    fn parse_minimal_config() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.json");
        write(&p, r#"{"archives":[{"path":"/tmp/x.zip"}]}"#);
        let cfg = load_config(&p).unwrap();
        assert_eq!(cfg.archives.len(), 1);
        assert_eq!(cfg.archives[0].path, PathBuf::from("/tmp/x.zip"));
        assert_eq!(cfg.listen, "127.0.0.1:0");
        assert_eq!(cfg.protocols, vec!["tzip-v1", "s3-subset"]);
        assert!(!cfg.read_only);
    }

    #[test]
    fn parse_rejects_unknown_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("c.json");
        write(&p, r#"{"archives":[{"path":"/tmp/x.zip"}],"bogus":42}"#);
        let err = load_config(&p).unwrap_err();
        let msg = format!("{:#}", err);
        assert!(
            msg.contains("unknown field") || msg.contains("bogus"),
            "expected unknown-field complaint; got {msg}",
        );
    }

    #[test]
    fn pid_file_refuses_to_clobber() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("tzipd.pid");
        let _first = PidFile::create(&p).unwrap();
        let second = PidFile::create(&p);
        assert!(second.is_err(), "second PID file create must fail");
    }

    #[test]
    fn pid_file_removed_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("tzipd.pid");
        {
            let _guard = PidFile::create(&p).unwrap();
            assert!(p.exists());
        }
        assert!(!p.exists(), "PID file should be removed on Drop");
    }

    #[test]
    fn default_path_honors_xdg_config_home() {
        let tmp = tempfile::tempdir().unwrap();
        // Scope the env mutation; other tests may read HOME/XDG at
        // runtime, so avoid cross-contamination by restoring after.
        let prior_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        // SAFETY: tests here run serially via nextest-style guards if
        // enabled; the default `cargo test` threads mutate process env
        // non-deterministically. Accept the risk for this one-line
        // assertion; the env var is restored before return.
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", tmp.path());
        }
        let p = default_config_path().unwrap();
        assert_eq!(p, tmp.path().join("tzipd").join("config.json"));
        unsafe {
            if let Some(prior) = prior_xdg {
                std::env::set_var("XDG_CONFIG_HOME", prior);
            } else {
                std::env::remove_var("XDG_CONFIG_HOME");
            }
        }
    }
}
