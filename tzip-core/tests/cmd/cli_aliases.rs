//! #268: smoke test for the `tzip sql` / `tzip retrieve` / `tzip
//! search` subcommand aliases added as non-breaking hedges on the
//! `query` (SQL) vs `ask` (RAG retrieval) naming decision.
//!
//! Uses `--help` so the test doesn't need duckdb (for `query`) or
//! the `rag` feature (for `ask`) on the path. Just asserts clap
//! routes the alias to the right primary command's usage line.

use std::path::PathBuf;
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn help_lands_on(alias: &str, expected_primary: &str) {
    let out = Command::new(tzip_bin())
        .args([alias, "--help"])
        .output()
        .expect("spawn tzip");
    assert!(
        out.status.success(),
        "tzip {alias} --help exited non-zero: stderr={}",
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let needle = format!("Usage: tzip {}", expected_primary);
    assert!(
        stdout.contains(&needle),
        "tzip {alias} --help should route to `{expected_primary}`; \
         got stdout:\n{stdout}"
    );
}

/// `tzip sql` dispatches to the `query` subcommand. Non-breaking
/// alias flagged in #268 \u2014 lets operators type the more precise
/// name without renaming `query` itself.
#[test]
fn tzip_sql_aliases_query() {
    help_lands_on("sql", "query");
}

/// `tzip retrieve` dispatches to the `ask` subcommand (RAG hybrid
/// retrieval). Non-breaking; reserves the direction if we later
/// take `ask` for an answer-synthesis subcommand. `rag` feature
/// only \u2014 the command is itself cfg-gated.
#[cfg(feature = "rag")]
#[test]
fn tzip_retrieve_aliases_ask() {
    help_lands_on("retrieve", "ask");
}

/// `tzip search` \u2014 second alias for `ask` (same motivation). Lets
/// users pick whichever name matches their mental model.
#[cfg(feature = "rag")]
#[test]
fn tzip_search_aliases_ask() {
    help_lands_on("search", "ask");
}
