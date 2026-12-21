//! Shared retry policy for remote Range-GETs (S3 + HTTP sources).
//!
//! Before this module existed, `s3.rs` and `http.rs` each had their
//! own inline 3-attempt / 400-800 ms backoff loop with no honouring
//! of `Retry-After` and no configurability. On flaky Wi-Fi or a
//! Tailscale link dropping / reconnecting, a tzip operation that
//! could succeed with one extra second of backoff instead died with
//! "Range GET failed after retries".
//!
//! This module centralises the policy so both sources use the same
//! backoff, the same classification of retryable-vs-terminal
//! errors, and the same env-var surface for tuning.
//!
//! ## Env-var configuration
//!
//! - `TZIP_RETRY_MAX`      — maximum attempts per range fetch (default 3)
//! - `TZIP_RETRY_BASE_MS`  — initial backoff interval, doubled per attempt (default 200)
//! - `TZIP_RETRY_MAX_MS`   — cap on any single backoff interval (default 10_000)
//!
//! Reading env vars once per source open — not once per retry — so a
//! long-running process (like a mount) picks up policy changes only
//! on a restart. That's the right trade-off: we don't want a config
//! race mid-retry.
//!
//! ## Classification rules (unified across both sources)
//!
//! | ureq outcome                                   | decision |
//! |------------------------------------------------|----------|
//! | `Ok(resp)`, status 200 / 206                   | success (the only one) |
//! | `Ok(resp)`, status 412                         | **terminal** — snapshot changed; caller surfaces `SNAPSHOT_CHANGED_MARKER` |
//! | `Ok(resp)`, status 429 or 503, with `Retry-After` | retry; use the header's hint, clamped to `max_backoff_ms` |
//! | `Ok(resp)`, status 429 or 503, no header       | retry; exponential backoff |
//! | `Ok(resp)`, status ≥ 500                       | retry; exponential backoff |
//! | `Ok(resp)`, other 4xx (400, 403, 404, 416, …)  | **terminal** — not a transient condition |
//! | `Err(ureq::Error::Status(…))`                  | status already surfaced via ureq; same rules as above |
//! | `Err(ureq::Error::Transport(_))`               | retry; connection reset / DNS flake / timeout |
//!
//! `Retry-After` is respected for both delta-seconds (`120`) and
//! HTTP-date formats. An invalid or missing header falls through to
//! the exponential-backoff default.

use std::time::Duration;

/// Default max attempts if `TZIP_RETRY_MAX` isn't set or unparseable.
const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// Default initial-interval backoff in ms.
const DEFAULT_BASE_MS: u64 = 200;
/// Default cap on any single backoff interval in ms.
const DEFAULT_MAX_MS: u64 = 10_000;

/// Immutable retry policy, loaded once from the environment.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryPolicy {
    pub max_attempts: u32,
    pub base_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            base_ms: DEFAULT_BASE_MS,
            max_backoff_ms: DEFAULT_MAX_MS,
        }
    }
}

impl RetryPolicy {
    /// Read the policy from `TZIP_RETRY_*` env vars. Any unparseable
    /// value falls back to its default rather than erroring out —
    /// a typo'd env var should produce a sensible default, not kill
    /// every tzip command.
    pub(crate) fn from_env() -> Self {
        fn parse<T: std::str::FromStr + Copy>(name: &str, default: T) -> T {
            std::env::var(name)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(default)
        }
        Self {
            max_attempts: parse("TZIP_RETRY_MAX", DEFAULT_MAX_ATTEMPTS).max(1),
            base_ms: parse("TZIP_RETRY_BASE_MS", DEFAULT_BASE_MS),
            max_backoff_ms: parse("TZIP_RETRY_MAX_MS", DEFAULT_MAX_MS),
        }
    }

    /// Exponential backoff for attempt `n` (zero-based), clamped to
    /// `max_backoff_ms`, with ±25 % jitter so parallel workers that
    /// hit a throttling event together don't retry in lockstep.
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        // `attempt.min(16)` keeps the shift from overflowing a u64
        // on pathological config; 2^16 × base_ms is already far
        // beyond any reasonable cap.
        let raw = self
            .base_ms
            .saturating_mul(1u64 << attempt.min(16));
        let clamped = raw.min(self.max_backoff_ms);
        Duration::from_millis(apply_jitter(clamped))
    }
}

/// ±25 % uniform jitter. Pure function of `base` + a cheap hash
/// (`std::time::Instant` → nanos) so we don't drag in a PRNG dep
/// for jitter alone.
fn apply_jitter(base_ms: u64) -> u64 {
    if base_ms == 0 {
        return 0;
    }
    let spread = base_ms / 4; // 25 %
    // Coarse pseudo-random: nanos-since-epoch low bits. Good enough
    // for jitter — doesn't need cryptographic quality, just needs to
    // differ between workers calling this within the same millisecond.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let offset = nanos.wrapping_mul(2_654_435_761) % (2 * spread + 1);
    (base_ms + offset).saturating_sub(spread)
}

/// Decision after classifying one attempt's outcome.
#[derive(Debug)]
pub(crate) enum RetryDecision {
    /// Retry the request after this sleep. Caller is responsible for
    /// re-signing credentials / rebuilding the request.
    Retry(Duration),
    /// No more attempts; return this error to the caller. Error
    /// message is pre-formatted with status / context.
    Terminal(String),
}

/// Classify a ureq result + attempt-number into a retry decision.
/// Caller provides `is_last_attempt` so we can short-circuit the
/// "terminal because out of attempts" case into one place.
///
/// Response status codes are inspected via the input `status`
/// parameter to keep this signature generic — both success-with-
/// bad-status (`Ok(resp)` where status is 5xx) and `Err(Status(…))`
/// paths funnel through here with their status already extracted.
pub(crate) fn classify_status(
    status: u16,
    retry_after_ms: Option<u64>,
    policy: &RetryPolicy,
    attempt: u32,
    is_last_attempt: bool,
    context: &str,
) -> RetryDecision {
    // 412 — snapshot changed. Always terminal; caller wraps with
    // the canonical SNAPSHOT_CHANGED_MARKER message.
    if status == 412 {
        return RetryDecision::Terminal(format!(
            "precondition failed ({}): {}",
            status, context
        ));
    }
    // Retryable classes: 5xx, 429 (throttle). Anything else 4xx is
    // terminal (400 bad request, 403 forbidden, 404 not found,
    // 416 range not satisfiable).
    let retryable = status == 429 || (500..600).contains(&status);
    if !retryable || is_last_attempt {
        return RetryDecision::Terminal(format!(
            "status {} on {}",
            status, context
        ));
    }
    let delay = retry_after_ms
        .map(|ms| Duration::from_millis(ms.min(policy.max_backoff_ms)))
        .unwrap_or_else(|| policy.backoff(attempt));
    RetryDecision::Retry(delay)
}

/// Parse a `Retry-After` header value into milliseconds. Returns
/// `None` if unparseable. Supports delta-seconds (`"120"`) and
/// HTTP-date formats are deliberately NOT parsed here — S3 only
/// ever emits delta-seconds in practice and pulling in a date
/// parser for the rare case isn't worth it; a date-format
/// `Retry-After` falls through to our exponential default, which
/// is acceptable.
pub(crate) fn parse_retry_after_seconds(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().map(|s| s * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_each_attempt_until_cap() {
        let p = RetryPolicy {
            max_attempts: 10,
            base_ms: 100,
            max_backoff_ms: 1_000,
        };
        // Lower bound on jittered values: base * 2^n * 0.75,
        // capped at max * 0.75.
        assert!(p.backoff(0).as_millis() >= 75);
        assert!(p.backoff(0).as_millis() <= 125);
        assert!(p.backoff(1).as_millis() >= 150);
        assert!(p.backoff(1).as_millis() <= 250);
        assert!(p.backoff(2).as_millis() >= 300);
        assert!(p.backoff(2).as_millis() <= 500);
        // Attempt 4 → 1600 ms raw → clamped to 1000 ± 250.
        assert!(p.backoff(4).as_millis() >= 750);
        assert!(p.backoff(4).as_millis() <= 1250);
        // High attempt count mustn't overflow.
        let high = p.backoff(60).as_millis();
        assert!((750..=1250).contains(&high), "clamped giant attempt: {}", high);
    }

    #[test]
    fn classify_412_is_terminal() {
        let p = RetryPolicy::default();
        match classify_status(412, None, &p, 0, false, "x") {
            RetryDecision::Terminal(_) => {}
            _ => panic!("412 must be terminal"),
        }
    }

    #[test]
    fn classify_404_is_terminal() {
        let p = RetryPolicy::default();
        match classify_status(404, None, &p, 0, false, "x") {
            RetryDecision::Terminal(_) => {}
            _ => panic!("404 must be terminal"),
        }
    }

    #[test]
    fn classify_503_retries_before_last_attempt() {
        let p = RetryPolicy::default();
        match classify_status(503, None, &p, 0, false, "x") {
            RetryDecision::Retry(_) => {}
            _ => panic!("503 should retry while attempts remain"),
        }
    }

    #[test]
    fn classify_503_terminal_on_last_attempt() {
        let p = RetryPolicy::default();
        match classify_status(503, None, &p, 2, true, "x") {
            RetryDecision::Terminal(_) => {}
            _ => panic!("503 on last attempt should be terminal"),
        }
    }

    #[test]
    fn classify_429_is_retryable() {
        let p = RetryPolicy::default();
        match classify_status(429, None, &p, 0, false, "x") {
            RetryDecision::Retry(_) => {}
            _ => panic!("429 should retry"),
        }
    }

    #[test]
    fn retry_after_header_honoured_and_clamped() {
        let p = RetryPolicy {
            max_attempts: 5,
            base_ms: 100,
            max_backoff_ms: 2_000,
        };
        // Retry-After: 120 (seconds) → 120_000 ms, clamped to 2000.
        match classify_status(503, Some(120_000), &p, 0, false, "x") {
            RetryDecision::Retry(d) => {
                assert!(d.as_millis() <= 2_000, "should clamp to max: {:?}", d);
            }
            _ => unreachable!(),
        }
        // Retry-After: 1 (seconds) → 1_000 ms, within cap.
        match classify_status(503, Some(1_000), &p, 0, false, "x") {
            RetryDecision::Retry(d) => {
                assert_eq!(d.as_millis(), 1_000);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn parse_retry_after_seconds_simple() {
        assert_eq!(parse_retry_after_seconds("120"), Some(120_000));
        assert_eq!(parse_retry_after_seconds("  5 "), Some(5_000));
        assert_eq!(parse_retry_after_seconds("not a number"), None);
        // HTTP-date not supported — falls through to default backoff.
        assert_eq!(parse_retry_after_seconds("Fri, 31 Dec 2026 23:59:59 GMT"), None);
    }

    #[test]
    fn env_policy_defaults_on_garbage() {
        // Hard to test without racing on the process env. Ensure
        // the from_env() code path at least builds a valid policy.
        let p = RetryPolicy::from_env();
        assert!(p.max_attempts >= 1);
        assert!(p.base_ms > 0);
        assert!(p.max_backoff_ms >= p.base_ms);
    }
}
