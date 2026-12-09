//! End-to-end tests for `tzip create --facet` + `tzip aggregate`.
//! The facet payload is a plain `.tzip/facets.v1/<leaf>` STORE entry,
//! so the aggregate path reads it directly without any decompression.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run(cwd: &Path, args: &[&str]) -> std::process::Output {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip");
    assert!(
        out.status.success(),
        "tzip {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

fn make_json_corpus(root: &Path, n: usize) {
    fs::create_dir_all(root.join("logs")).unwrap();
    for i in 0..n {
        // Cycle through 4 status codes + 7 users for a non-trivial
        // distribution.
        let status = match i % 4 {
            0 => 200,
            1 => 404,
            2 => 500,
            _ => 503,
        };
        let user = i % 7;
        let body = format!(
            "{{\"ts\":\"2026-11-24\",\"status_code\":{},\"user\":\"u{}\"}}\n",
            status, user
        );
        fs::write(root.join(format!("logs/log_{:04}.json", i)), body).unwrap();
    }
}

#[test]
fn facet_entry_written_and_listed() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(tmp.path(), 20);
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "logs",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "-q",
        ],
    );
    let listing = run(tmp.path(), &["ls", "out.zip"]);
    let text = String::from_utf8_lossy(&listing.stdout);
    assert!(text.contains(".tzip/facets.v1/status_code"));

    let fields = run(tmp.path(), &["aggregate", "--fields", "out.zip"]);
    let names = String::from_utf8_lossy(&fields.stdout);
    assert!(names.lines().any(|l| l == "status_code"));
}

#[test]
fn aggregate_count_by_field() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(tmp.path(), 100);
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "logs",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "--facet",
            ".user",
            "-q",
        ],
    );
    let agg = run(tmp.path(), &["aggregate", "--by", "status_code", "out.zip"]);
    let text = String::from_utf8_lossy(&agg.stdout);
    // Each of the 4 statuses gets 25 entries (100 % 4 == 0).
    for status in ["200", "404", "500", "503"] {
        assert!(
            text.contains(&format!("          25  {}", status)),
            "missing {}: {}",
            status,
            text
        );
    }
}

#[test]
fn aggregate_top_n_limits_output() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(tmp.path(), 70);
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "logs",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".user",
            "-q",
        ],
    );
    let agg = run(tmp.path(), &["aggregate", "--by", "user", "--top", "3", "out.zip"]);
    let text = String::from_utf8_lossy(&agg.stdout);
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .collect();
    assert_eq!(lines.len(), 3, "expected 3 lines, got: {}", text);
}

#[test]
fn aggregate_json_format() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(tmp.path(), 20);
    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "logs",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "-q",
        ],
    );
    let agg = run(tmp.path(), &["aggregate", "--by", "status_code", "--json", "out.zip"]);
    let text = String::from_utf8_lossy(&agg.stdout);
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        assert!(l.starts_with('{') && l.ends_with('}'), "bad JSON line: {}", l);
        assert!(l.contains("\"value\":"));
        assert!(l.contains("\"count\":"));
    }
}

#[test]
fn aggregate_without_facet_errors_clearly() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(tmp.path(), 10);
    run(tmp.path(), &["create", "out.zip", "logs", "-m", "deflate", "-q"]);
    let bogus = Command::new(tzip_bin())
        .current_dir(tmp.path())
        .args(&["aggregate", "--by", "status_code", "out.zip"])
        .output()
        .unwrap();
    assert!(!bogus.status.success(), "aggregate on an un-faceted archive must fail cleanly");
    let err = String::from_utf8_lossy(&bogus.stderr);
    assert!(err.contains("no facet"), "unhelpful error: {}", err);
}

#[test]
fn facet_handles_missing_field_bucket() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("logs")).unwrap();
    // Some entries have status_code, some don't.
    fs::write(
        tmp.path().join("logs/a.json"),
        br#"{"status_code":200}"#,
    )
    .unwrap();
    fs::write(
        tmp.path().join("logs/b.json"),
        br#"{"status_code":500}"#,
    )
    .unwrap();
    fs::write(
        tmp.path().join("logs/c.json"),
        br#"{"other":"x"}"#,
    )
    .unwrap();

    run(
        tmp.path(),
        &[
            "create",
            "out.zip",
            "logs",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "-q",
        ],
    );
    let agg = run(tmp.path(), &["aggregate", "--by", "status_code", "out.zip"]);
    let text = String::from_utf8_lossy(&agg.stdout);
    assert!(text.contains("__missing__"), "no __missing__ bucket: {}", text);
}

// ── #186 explicit incomplete-result reporting ─────────────────────────────

fn tzip_raw(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip")
}

/// Build two shards: one with the `status_code` facet, one without.
/// Returns (shard_with, shard_without) paths relative to `cwd`.
fn make_mixed_facet_shards(tmp: &Path) -> (String, String) {
    make_json_corpus(tmp, 20);
    // Shard A has the facet.
    run(
        tmp,
        &[
            "create",
            "with_facet.zip",
            "logs",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "-q",
        ],
    );
    // Shard B — different JSON corpus, no facet.
    fs::create_dir_all(tmp.join("logs2")).unwrap();
    fs::write(tmp.join("logs2/a.json"), b"{\"ts\":\"2026-11-25\"}\n").unwrap();
    run(
        tmp,
        &["create", "no_facet.zip", "logs2", "-m", "deflate", "-q"],
    );
    ("with_facet.zip".into(), "no_facet.zip".into())
}

/// Default (tolerant): aggregate runs to completion across the
/// mixed-shard set, prints the count table, but stderr carries
/// the one-line incomplete-result summary so the operator knows
/// something was dropped.
#[test]
fn aggregate_default_prints_incomplete_summary_to_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let (with, without) = make_mixed_facet_shards(tmp.path());

    let out = tzip_raw(
        tmp.path(),
        &["aggregate", "--by", "status_code", &with, &without],
    );
    assert!(out.status.success(), "default aggregate should exit 0, stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The counting table is still printed over the facet-carrying shard.
    assert!(stdout.contains("200"), "missing count table: {stdout}");
    // Stderr carries the incomplete summary.
    assert!(
        stderr.contains("incomplete"),
        "expected 'incomplete' summary on stderr; got: {stderr}"
    );
    assert!(
        stderr.contains(&without),
        "stderr should name the skipped shard: {stderr}"
    );
}

/// `--strict`: the same run exits non-zero and names the skipped
/// shard count. Default-tolerant pipelines are undisturbed; the
/// compliance / analytical pipelines that need an authoritative
/// answer get an actionable failure.
#[test]
fn aggregate_strict_fails_on_missing_facet_shard() {
    let tmp = tempfile::tempdir().unwrap();
    let (with, without) = make_mixed_facet_shards(tmp.path());

    let out = tzip_raw(
        tmp.path(),
        &[
            "aggregate",
            "--strict",
            "--by",
            "status_code",
            &with,
            &without,
        ],
    );
    assert!(
        !out.status.success(),
        "strict aggregate must exit non-zero on skipped shard"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--strict"),
        "strict error should name --strict mode: {stderr}"
    );
}

/// `--json` mode emits a trailing `{"report": …}` JSONL object on
/// stdout when shards were skipped, so downstream JSONL consumers
/// detect incomplete results without special-casing stderr.
#[test]
fn aggregate_json_emits_trailing_report_when_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let (with, without) = make_mixed_facet_shards(tmp.path());

    let out = tzip_raw(
        tmp.path(),
        &["aggregate", "--json", "--by", "status_code", &with, &without],
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .last()
        .unwrap_or_default();
    assert!(
        last.starts_with("{\"report\":"),
        "expected trailing report object on stdout, got last line: {last}"
    );
    assert!(
        last.contains("\"complete\":false"),
        "trailing report must mark the run incomplete: {last}"
    );
}

/// When every shard carries the facet, the run is complete and
/// NO incomplete-result summary is printed — belt-and-suspenders
/// that the new code path doesn't add noise to the happy path.
#[test]
fn aggregate_complete_run_prints_no_incomplete_summary() {
    let tmp = tempfile::tempdir().unwrap();
    make_json_corpus(tmp.path(), 20);
    run(
        tmp.path(),
        &[
            "create",
            "a.zip",
            "logs",
            "-m",
            "deflate",
            "--index-terms",
            "*.json",
            "--facet",
            ".status_code",
            "-q",
        ],
    );
    let out = tzip_raw(
        tmp.path(),
        &["aggregate", "--by", "status_code", "a.zip"],
    );
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("incomplete"),
        "complete run should not emit an incomplete summary: {stderr}"
    );
}
