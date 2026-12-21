//! End-to-end `tzip ls / cat / x` over HTTP, served from a local
//! `tiny_http` fixture. Verifies the archive bytes seen through the
//! network match those produced by the local reader for the same
//! archive.
//!
//! Tests are gated on reading Range requests correctly; the fixture
//! implements bytes=start-end and returns 206 + Content-Range on hit,
//! 416 on invalid range, 200 + full body on no Range.

use std::fs;
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;

fn tzip_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tzip"))
}

fn run_tzip(cwd: &Path, args: &[&str]) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run tzip");
    assert!(
        out.status.success(),
        "tzip failed: args={:?} stderr={}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn tzip_run(cwd: &Path, args: &[&str]) -> (bool, Vec<u8>, String) {
    let out = Command::new(tzip_bin())
        .current_dir(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run tzip");
    (
        out.status.success(),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Guard that keeps a tiny_http server running on a dedicated thread until
/// dropped.
struct ServerGuard {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
    /// Count of Range GETs served (ignores HEAD). Lets the
    /// adaptive-prefetch test observe that sequential access
    /// collapses into fewer large GETs instead of O(bytes /
    /// floor) small ones.
    range_gets: Arc<std::sync::atomic::AtomicUsize>,
    /// #189-4.3: total bytes returned in Range GET bodies. Lets
    /// the bounded-prefetch test assert that a `tzip cat` of a
    /// 1 KiB entry transfers close to 1 KiB, not the 256 KiB
    /// prefetch floor.
    range_bytes: Arc<std::sync::atomic::AtomicU64>,
}

impl ServerGuard {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
    #[allow(dead_code)]
    fn range_get_count(&self) -> usize {
        self.range_gets
            .load(std::sync::atomic::Ordering::SeqCst)
    }
    #[allow(dead_code)]
    fn range_bytes_count(&self) -> u64 {
        self.range_bytes
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // tiny_http recv_timeout (set by the server loop) means the thread
        // will see the stop flag within ~200 ms.
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Spin up a tiny_http server that serves `file_path` with full Range
/// support. The server binds to 127.0.0.1 on an ephemeral port.
fn serve_file(file_path: PathBuf, support_ranges: bool) -> ServerGuard {
    // Hand the already-bound listener straight to tiny_http so the
    // port never gets released between bind and rebind — the old
    // drop-and-rebind dance was a TOCTOU race that occasionally lost
    // the port to a concurrent test on Linux CI (EADDRINUSE).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let addr = listener.local_addr().expect("local_addr");

    let bytes = fs::read(&file_path).expect("read fixture file");
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let range_gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let range_gets2 = Arc::clone(&range_gets);
    let range_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let range_bytes2 = Arc::clone(&range_bytes);

    let join = thread::spawn(move || {
        let server = tiny_http::Server::from_listener(listener, None)
            .expect("tiny_http from_listener");
        loop {
            if stop2.load(Ordering::SeqCst) {
                break;
            }
            let req = match server.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            let has_range = req
                .headers()
                .iter()
                .any(|h| h.field.as_str().as_str().eq_ignore_ascii_case("range"));
            // Observe range-get bytes for the bounded-prefetch test.
            // Parse the Range header to know how many bytes we WOULD
            // serve back on a 206.
            let range_hdr = req
                .headers()
                .iter()
                .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("range"))
                .map(|h| h.value.as_str().to_string());
            if has_range {
                range_gets2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(r) = range_hdr {
                    if let Some(n) = range_served_bytes(&r, bytes.len() as u64) {
                        range_bytes2.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
            serve_one(req, &bytes, support_ranges);
        }
    });

    ServerGuard {
        addr,
        stop,
        join: Some(join),
        range_gets,
        range_bytes,
    }
}

/// Parse `bytes=start-end` or `bytes=-N` (suffix) and return the
/// inclusive byte count the server would serve back on a 206.
/// `None` on malformed ranges.
fn range_served_bytes(raw: &str, total: u64) -> Option<u64> {
    let rest = raw.strip_prefix("bytes=")?;
    if let Some(n_str) = rest.strip_prefix('-') {
        let n: u64 = n_str.parse().ok()?;
        if total == 0 {
            return None;
        }
        return Some(n.min(total));
    }
    let (s, e) = rest.split_once('-')?;
    let start: u64 = s.parse().ok()?;
    let end: u64 = if e.is_empty() {
        total.saturating_sub(1)
    } else {
        e.parse().ok()?
    };
    if start >= total || end >= total || start > end {
        return None;
    }
    Some(end - start + 1)
}

fn serve_one(req: tiny_http::Request, body: &[u8], support_ranges: bool) {
    use tiny_http::{Response, StatusCode};

    let is_head = matches!(req.method(), tiny_http::Method::Head);

    // Extract Range header if present.
    let range_hdr = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("range"))
        .map(|h| h.value.as_str().to_string());

    if is_head {
        let mut resp = Response::empty(StatusCode(200))
            .with_header(header("Content-Length", &body.len().to_string()));
        if support_ranges {
            resp = resp.with_header(header("Accept-Ranges", "bytes"));
        }
        let _ = req.respond(resp);
        return;
    }

    if !support_ranges {
        // Ignore Range entirely, send the whole body. This exercises the
        // "server doesn't support Range" error path in HttpSource.
        let resp = Response::from_data(body.to_vec())
            .with_status_code(200)
            .with_header(header("Content-Length", &body.len().to_string()));
        let _ = req.respond(resp);
        return;
    }

    if let Some(r) = range_hdr {
        if let Some((start, end)) = parse_bytes_range(&r, body.len() as u64) {
            let slice = &body[start as usize..=end as usize];
            let resp = Response::from_data(slice.to_vec())
                .with_status_code(206)
                .with_header(header("Content-Length", &slice.len().to_string()))
                .with_header(header(
                    "Content-Range",
                    &format!("bytes {}-{}/{}", start, end, body.len()),
                ))
                .with_header(header("Accept-Ranges", "bytes"));
            let _ = req.respond(resp);
            return;
        } else {
            let resp = Response::empty(StatusCode(416));
            let _ = req.respond(resp);
            return;
        }
    }

    // No Range header → full body.
    let resp = Response::from_data(body.to_vec())
        .with_status_code(200)
        .with_header(header("Content-Length", &body.len().to_string()))
        .with_header(header("Accept-Ranges", "bytes"));
    let _ = req.respond(resp);
}

fn header(name: &str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn parse_bytes_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    // "bytes=start-end" or suffix "bytes=-N" (last N bytes); tzip's
    // #206 open uses the suffix form, S3-mirroring.
    let rest = raw.strip_prefix("bytes=")?;
    if let Some(n_str) = rest.strip_prefix('-') {
        let n: u64 = n_str.parse().ok()?;
        if total == 0 {
            return None;
        }
        let want = n.min(total);
        let start = total - want;
        let end = total - 1;
        return Some((start, end));
    }
    let (s, e) = rest.split_once('-')?;
    let start: u64 = s.parse().ok()?;
    let end: u64 = if e.is_empty() {
        total.saturating_sub(1)
    } else {
        e.parse().ok()?
    };
    if start >= total || end >= total || start > end {
        return None;
    }
    Some((start, end))
}

// ── tests ──────────────────────────────────────────────────────────────────

fn make_corpus(root: &Path) {
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("a.txt"), b"hello a\n").unwrap();
    fs::write(root.join("b.txt"), b"hello b, slightly longer\n").unwrap();
    // Bigger file to exercise multi-chunk Read calls on the HTTP source.
    let big: Vec<u8> = (0..50_000u32)
        .map(|i| (i.wrapping_mul(31).wrapping_add(7)) as u8)
        .collect();
    fs::write(root.join("blob.bin"), &big).unwrap();
    fs::write(root.join("nested/c.txt"), b"nested\n").unwrap();
}

#[test]
fn http_ls_matches_local_ls() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    make_corpus(&src);
    run_tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);

    let archive = tmp.path().join("out.zip");
    let (_ok, local_stdout, _) = tzip_run(tmp.path(), &["ls", archive.to_str().unwrap()]);
    let server = serve_file(archive.clone(), true);
    let url = server.url("/out.zip");
    let (ok, http_stdout, stderr) = tzip_run(tmp.path(), &["ls", &url]);
    assert!(ok, "http ls failed: {}", stderr);
    assert_eq!(http_stdout, local_stdout, "http ls differs from local ls");
}

#[test]
fn http_cat_deflate_matches_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    make_corpus(&src);
    run_tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);

    let server = serve_file(tmp.path().join("out.zip"), true);
    let url = server.url("/out.zip");
    let (ok, stdout, stderr) = tzip_run(tmp.path(), &["cat", &url, "corpus/blob.bin"]);
    assert!(ok, "http cat failed: {}", stderr);
    let want = fs::read(src.join("blob.bin")).unwrap();
    assert_eq!(stdout, want, "http cat body differs from source");
}

#[test]
fn http_cat_aes_with_password() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    make_corpus(&src);
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-p", "hunter2", "-q"],
    );

    let server = serve_file(tmp.path().join("out.zip"), true);
    let url = server.url("/out.zip");
    let (ok, stdout, stderr) = tzip_run(
        tmp.path(),
        &["cat", &url, "corpus/a.txt", "-p", "hunter2"],
    );
    assert!(ok, "http cat AES failed: {}", stderr);
    assert_eq!(&stdout, b"hello a\n");
}

#[test]
fn http_extract_whole_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    make_corpus(&src);
    run_tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);

    let server = serve_file(tmp.path().join("out.zip"), true);
    let url = server.url("/out.zip");
    let extract_root = tmp.path().join("extracted");
    fs::create_dir(&extract_root).unwrap();

    run_tzip(
        tmp.path(),
        &["x", &url, "--to", extract_root.to_str().unwrap()],
    );

    for name in ["a.txt", "b.txt", "blob.bin", "nested/c.txt"] {
        let got = fs::read(extract_root.join("corpus").join(name))
            .unwrap_or_else(|e| panic!("missing {name} after HTTP extract: {e}"));
        let want = fs::read(src.join(name)).unwrap();
        assert_eq!(got, want, "content mismatch for {name}");
    }
}

#[test]
fn http_rejects_server_without_range_support() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    make_corpus(&src);
    run_tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);

    // Server that always returns 200 with the full body (no Range support).
    let server = serve_file(tmp.path().join("out.zip"), false);
    let url = server.url("/out.zip");
    let (ok, _stdout, stderr) = tzip_run(tmp.path(), &["ls", &url]);
    assert!(!ok, "expected failure on Range-less server");
    assert!(
        stderr.to_lowercase().contains("range"),
        "expected a Range-support error, got: {stderr}"
    );
}

/// Variant of `serve_file` that returns 503 (with `Retry-After: 1`)
/// for the first N Range GETs it sees, then serves the file
/// normally. Used to exercise the retry policy in `sources::retry`.
fn serve_file_flaky(
    file_path: PathBuf,
    fail_first_n: usize,
) -> ServerGuard {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
    let addr = listener.local_addr().expect("local_addr");
    let bytes = fs::read(&file_path).expect("read fixture file");
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let range_gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let range_gets2 = Arc::clone(&range_gets);
    let failed_so_far = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let failed_so_far2 = Arc::clone(&failed_so_far);

    let join = thread::spawn(move || {
        let server = tiny_http::Server::from_listener(listener, None)
            .expect("tiny_http from_listener");
        loop {
            if stop2.load(Ordering::SeqCst) {
                break;
            }
            let req = match server.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            let has_range = req
                .headers()
                .iter()
                .any(|h| h.field.as_str().as_str().eq_ignore_ascii_case("range"));
            if !has_range {
                // Length-probe HEAD / full-GET passes through.
                serve_one(req, &bytes, true);
                continue;
            }
            range_gets2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let n = failed_so_far2.load(Ordering::SeqCst);
            if n < fail_first_n {
                failed_so_far2.fetch_add(1, Ordering::SeqCst);
                // Return 503 with Retry-After so the retry policy
                // uses a bounded wait (not its exponential default).
                let resp = tiny_http::Response::empty(tiny_http::StatusCode(503))
                    .with_header(header("Retry-After", "1"));
                let _ = req.respond(resp);
            } else {
                serve_one(req, &bytes, true);
            }
        }
    });

    ServerGuard {
        addr,
        stop,
        join: Some(join),
        range_gets,
        range_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    }
}

#[test]
fn http_retry_recovers_from_transient_503() {
    // Server returns 503 (+ Retry-After: 1) for the first Range
    // GET, then serves normally. With the default policy
    // (max_attempts=3, base_ms=200, max_ms=10_000) tzip should
    // sleep ≤ 1 s and succeed on the second attempt.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_corpus(&corpus);
    run_tzip(tmp.path(), &["create", "out.zip", "corpus"]);

    let server = serve_file_flaky(tmp.path().join("out.zip"), 1);
    let url = server.url("/out.zip");

    let (ok, stdout, stderr) = tzip_run(tmp.path(), &["ls", &url]);
    assert!(
        ok,
        "tzip ls must succeed after one transient 503 (got stderr: {})",
        stderr
    );
    assert!(
        !stdout.is_empty(),
        "tzip ls stdout empty — retry didn't recover"
    );
    // At minimum: the initial 503 + at least one successful follow-up.
    let gets = server.range_get_count();
    assert!(
        gets >= 2,
        "expected ≥ 2 Range GETs (1 503 + 1 success); got {}",
        gets
    );
}

#[test]
fn http_retry_gives_up_after_max_attempts() {
    // Server returns 503 to EVERY Range GET. With the default 3
    // attempts, tzip should fail — but gracefully, with an error
    // message that includes the status code rather than hanging.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    make_corpus(&corpus);
    run_tzip(tmp.path(), &["create", "out.zip", "corpus"]);

    // `usize::MAX` → keep failing forever.
    let server = serve_file_flaky(tmp.path().join("out.zip"), usize::MAX);
    let url = server.url("/out.zip");

    let (ok, _stdout, stderr) = tzip_run(tmp.path(), &["ls", &url]);
    assert!(!ok, "tzip ls should fail when server stays 503");
    assert!(
        stderr.contains("503") || stderr.to_lowercase().contains("range get"),
        "stderr should mention the status / failure mode: {}",
        stderr
    );
    // Must have made exactly `TZIP_RETRY_MAX` (default 3) attempts,
    // not hung forever.
    let gets = server.range_get_count();
    assert!(
        (2..=10).contains(&gets),
        "expected a bounded number of retries, not infinite; got {}",
        gets
    );
}

#[test]
fn http_rejected_for_create() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), b"a\n").unwrap();
    let (ok, _stdout, stderr) = tzip_run(
        tmp.path(),
        &["create", "http://example.invalid/out.zip", "a.txt"],
    );
    assert!(!ok, "create should refuse URL targets");
    assert!(
        stderr.to_lowercase().contains("remote")
            || stderr.to_lowercase().contains("not supported")
            || stderr.to_lowercase().contains("url"),
        "expected a clear remote-write error, got: {stderr}"
    );
}

#[test]
fn http_adaptive_prefetch_shrinks_range_gets_on_large_archive() {
    // The adaptive prefetch window doubles on sequential access
    // up to 16 MiB. A listing of a 400-entry archive forces a
    // CDR scan; that scan is strictly sequential, so the window
    // should ramp up and the number of Range GETs the server
    // sees should stay small — single-digit or low-double-digit
    // even though the archive is several MiB. Before this change
    // (fixed 1 MiB window) a larger archive would get one GET
    // per 1 MiB chunk regardless of access pattern.
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    // 400 entries with ~2.5 KB bodies each → archive ~1-2 MiB,
    // CDR alone spans several hundred KiB. Sequential read on
    // the tail triggers the adaptive ramp.
    for i in 0..400u32 {
        let body: Vec<u8> = (0..2500u32)
            .map(|j| (j.wrapping_mul(97).wrapping_add(i)) as u8)
            .collect();
        fs::write(corpus.join(format!("e{:04}.bin", i)), body).unwrap();
    }
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "-q"],
    );
    let server = serve_file(tmp.path().join("out.zip"), true);

    let url = server.url("/out.zip");
    let (ok, _stdout, stderr) = tzip_run(tmp.path(), &["ls", &url]);
    assert!(ok, "http ls failed: {stderr}");
    let gets = server.range_get_count();
    // Pre-change (fixed 1 MiB window) a ~2 MiB-tail archive ls
    // typically produced 3-4 GETs; post-change the adaptive
    // ramp makes it ~1-2. We assert the generous bound that
    // the invariant holds: Range GET count must be sub-linear
    // in archive size. For this fixture, < 10 is a wide safety
    // margin — the adaptive path produces ≤ 3 in practice.
    assert!(
        gets < 10,
        "http ls issued {gets} Range GETs against a ~2 MiB archive; \
         the adaptive prefetch window should collapse the CDR scan \
         into a handful of large GETs, not O(bytes)",
    );
}

// Keep tiny_http's Read import satisfied without warnings.
#[allow(dead_code)]
fn _touch() -> usize {
    let _: std::io::Empty = std::io::empty();
    let mut buf = [0u8; 1];
    std::io::empty().read(&mut buf).unwrap_or(0)
}

// ── #189-4.3 bounded-prefetch for `tzip cat` ──────────────────────────────

/// `tzip cat` of a small entry transfers close to that entry's
/// compressed size, not the 256 KiB prefetch floor. The
/// `stream_entry_source_to` path now calls
/// `source.hint_bounded_read(comp_size)` so remote sources cap
/// their adaptive window to the bounded read.
///
/// Pre-fix: a 1 KiB `-m store` entry pulled ~256 KiB (CDR scan
/// prefetch pollution + prefetch-floor body fetch).
/// Post-fix: the body fetch is capped at ~1 KiB; only the CDR-scan
/// portion still uses the adaptive window.
#[test]
fn http_cat_small_entry_does_not_inflate_to_prefetch_floor() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("corpus");
    fs::create_dir_all(&src).unwrap();
    // Layout: sandwich tiny.bin between two 8 MiB pad entries so
    // its body offset is around 8 MiB — cold vs both the initial
    // start-of-archive fetch (first ~256 KiB) AND the EOCD/CDR
    // tail fetch. That forces a separate body fetch, which is
    // exactly the path the bounded-read hint optimizes.
    let pad: Vec<u8> = (0..8 * 1024 * 1024).map(|i| (i % 256) as u8).collect();
    fs::write(src.join("000-pad-a.bin"), &pad).unwrap();
    let tiny: Vec<u8> = (0..900).map(|i| ((i * 7) % 256) as u8).collect();
    fs::write(src.join("001-tiny.bin"), &tiny).unwrap();
    fs::write(src.join("002-pad-b.bin"), &pad).unwrap();
    run_tzip(
        tmp.path(),
        &["create", "out.zip", "corpus", "-m", "store", "--sort", "-q"],
    );

    let server = serve_file(tmp.path().join("out.zip"), true);
    let url = server.url("/out.zip");
    let (ok, stdout, stderr) = tzip_run(tmp.path(), &["cat", &url, "corpus/001-tiny.bin"]);
    assert!(ok, "http cat failed: {stderr}");
    assert_eq!(stdout, tiny, "http cat body differs from source");

    // The body fetch must be bounded. The CDR-scan GETs still
    // use the adaptive window (we're not changing those), so we
    // assert the weaker bound that the total Range bytes served
    // stay well under the per-GET prefetch floor * body-fetch count.
    //
    // Pre-fix: the body fetch alone pulled the 256 KiB prefetch
    // floor since the archive is > 2 MiB. Total Range bytes
    // served ≈ 256 KiB (body fetch) + 256 KiB (CDR scan) ≈ 512 KiB.
    // Post-fix: body fetch is ≤ ~1 KiB; CDR scan still ≤ 256 KiB.
    // 150 KiB is a wide safety margin that only passes with the
    // bounded-read hint applied.
    let served = server.range_bytes_count();
    // Pre-fix measured on this fixture: ~327 KiB (EOCD tail
    // 262 KiB + LFH-prefetch 65 KiB, which happens to cover the
    // body). Post-fix: ~66 KiB (EOCD tail 65 KiB + capped LFH
    // 30 B + capped body 900 B). 100 KiB is a wide safety margin
    // that only passes with the bounded-read hint applied.
    assert!(
        served < 100 * 1024,
        "http cat of a 900-byte stored entry transferred {served} bytes; \
         the bounded-prefetch hint should keep the LFH probe + body fetch \
         close to their actual sizes, not inflate to the 256 KiB floor",
    );
}

// ── #206: suffix-range probe collapses sub-64 KiB opens ───────────────────

/// Pre-#206: `tzip ls` on a sub-64 KiB HTTP archive issued HEAD +
/// Range:0-0 + a tail GET = multiple round-trips. Post-fix: one
/// `Range: bytes=-65536` fetches the whole archive in a single GET
/// so `ls` completes with a single Range round-trip.
#[test]
fn http_ls_small_archive_uses_one_range_get() {
    let tmp = tempfile::tempdir().unwrap();
    let corpus = tmp.path().join("corpus");
    fs::create_dir_all(&corpus).unwrap();
    // Keep the archive tiny (≪ 64 KiB) so the single suffix fetch
    // definitely covers everything the lister needs.
    fs::write(corpus.join("a.txt"), b"alpha\n").unwrap();
    fs::write(corpus.join("b.txt"), b"beta\n").unwrap();
    fs::write(corpus.join("c.txt"), b"gamma\n").unwrap();
    run_tzip(tmp.path(), &["create", "out.zip", "corpus", "-q"]);
    let archive_size = fs::metadata(tmp.path().join("out.zip")).unwrap().len();
    assert!(
        archive_size < 64 * 1024,
        "fixture archive must fit under the suffix window; got {archive_size}",
    );

    let server = serve_file(tmp.path().join("out.zip"), true);
    let url = server.url("/out.zip");
    let (ok, stdout, stderr) = tzip_run(tmp.path(), &["ls", &url]);
    assert!(ok, "http ls failed: {stderr}");
    let stdout = String::from_utf8_lossy(&stdout);
    assert!(
        stdout.contains("corpus/a.txt"),
        "ls output should include corpus entries; got {stdout}"
    );

    let gets = server.range_get_count();
    assert_eq!(
        gets, 1,
        "expected exactly 1 Range GET for a sub-64 KiB archive after the \
         suffix-range probe landed; got {gets}",
    );
}
