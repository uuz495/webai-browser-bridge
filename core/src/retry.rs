//! Shared, deadline-aware exponential backoff used by every retry path in the daemon.
//!
//! [`backoff_delay`] computes the delay before the next retry attempt as a pure function of the
//! attempt number, an optional server-supplied `Retry-After`, a hard deadline, and the caller's
//! base/cap/jitter knobs. It is **deadline-aware**: the returned delay is always clamped to the
//! time remaining until `deadline`, and `None` means "the deadline has passed (or would be
//! reached by sleeping); stop retrying". This is the single primitive both the NVIDIA upstream
//! retry loop (`nvidia::upstream`) and the web-lane admission-aware retry (`provider::chatgpt`)
//! build on, so backoff math is defined and tested in exactly one place.

use chrono::{DateTime, Utc};
use std::time::{Duration, Instant};

pub const ATLAS_MINI_RETRY_MODE: &str = "atlas_mini";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDeferred {
    pub not_before: String,
    pub retry_mode: String,
    pub next_model_attempt: u32,
}

#[allow(clippy::too_many_arguments)]
pub fn validate_deferred(
    not_before: &str,
    retry_mode: &str,
    next_model_attempt: u32,
    current_model_attempt: u32,
    max_model_attempts: u32,
    reconstructable: bool,
    observed_at: DateTime<Utc>,
    minimum_delay: Duration,
) -> Result<ValidatedDeferred, String> {
    if !reconstructable {
        return Err("Pro downgrade retry context is not reconstructable".to_string());
    }
    if retry_mode != ATLAS_MINI_RETRY_MODE {
        return Err(format!(
            "retry_mode must be {ATLAS_MINI_RETRY_MODE:?}, got {retry_mode:?}"
        ));
    }
    let expected_attempt = current_model_attempt.saturating_add(1);
    if next_model_attempt != expected_attempt || next_model_attempt > max_model_attempts {
        return Err(format!(
            "next_model_attempt must be {expected_attempt} and <= {max_model_attempts}, got {next_model_attempt}"
        ));
    }
    let parsed = DateTime::parse_from_rfc3339(not_before)
        .map_err(|_| format!("invalid deferred not_before timestamp {not_before:?}"))?
        .with_timezone(&Utc);
    let minimum = chrono::Duration::from_std(minimum_delay)
        .map_err(|_| "deferred minimum delay is out of range".to_string())?;
    let earliest = observed_at + minimum;
    if parsed < earliest {
        return Err(format!(
            "deferred not_before must be at least {} seconds after observation",
            minimum_delay.as_secs()
        ));
    }
    let latest = earliest + chrono::Duration::minutes(30);
    if parsed > latest {
        return Err("deferred not_before exceeds the 30-minute scheduling headroom".to_string());
    }
    Ok(ValidatedDeferred {
        not_before: parsed.to_rfc3339(),
        retry_mode: retry_mode.to_string(),
        next_model_attempt,
    })
}

/// Compute the backoff delay before the next retry attempt, or `None` if the deadline leaves no
/// room to sleep+retry.
///
/// - `attempt` is 1-based; the exponential term uses `attempt - 1` so the first retry waits
///   `retry_base_seconds` (not `2 * base`).
/// - `retry_after` (seconds) is a server hint (e.g. HTTP `Retry-After`); when present the delay is
///   raised to at least it.
/// - The result is always clamped to `deadline - now` so a single total deadline bounds the sum of
///   all backoffs; if no positive remaining time exists, returns `None`.
/// - `jitter` is clamped to `[0, 1]` and adds up to `25%` of the base to de-synchronize retriers.
///
/// Pure and panic-free, so it is unit-tested directly and reused identically across providers.
pub fn backoff_delay(
    attempt: u32,
    retry_after: Option<f64>,
    deadline: Instant,
    now: Instant,
    retry_base_seconds: f64,
    retry_cap_seconds: f64,
    jitter: f64,
) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(now).as_secs_f64();
    if remaining <= 0.0 {
        return None;
    }
    let exponent = attempt.saturating_sub(1) as i32;
    let base = (retry_base_seconds * 2_f64.powi(exponent)).min(retry_cap_seconds);
    let jitter = jitter.clamp(0.0, 1.0);
    let mut delay = base + jitter * base * 0.25;
    if let Some(retry_after) = retry_after {
        delay = delay.max(retry_after.max(0.0));
    }
    delay = delay.min(remaining);
    if delay > 0.0 {
        Some(Duration::from_secs_f64(delay))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{backoff_delay, validate_deferred, ATLAS_MINI_RETRY_MODE};
    use chrono::{TimeZone, Utc};
    use std::time::{Duration, Instant};

    #[test]
    fn backoff_honors_retry_after_jitter_cap_and_deadline() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        let delay = backoff_delay(2, Some(3.0), deadline, now, 1.0, 20.0, 1.0).unwrap();
        assert!((3.0..=5.0).contains(&delay.as_secs_f64()));

        let short_deadline = now + Duration::from_millis(1500);
        let bounded = backoff_delay(6, Some(10.0), short_deadline, now, 1.0, 20.0, 1.0).unwrap();
        assert!(bounded <= Duration::from_millis(1500));

        assert!(backoff_delay(1, None, now, now, 1.0, 20.0, 0.0).is_none());
    }

    #[test]
    fn deferred_contract_rejects_short_mode_and_attempt_drift() {
        let observed = Utc.with_ymd_and_hms(2026, 7, 10, 0, 0, 0).unwrap();
        let at_599 = (observed + chrono::Duration::seconds(599)).to_rfc3339();
        assert!(validate_deferred(
            &at_599,
            ATLAS_MINI_RETRY_MODE,
            2,
            1,
            3,
            true,
            observed,
            Duration::from_secs(600),
        )
        .is_err());
        let valid = (observed + chrono::Duration::seconds(600)).to_rfc3339();
        assert!(validate_deferred(
            &valid,
            "anything",
            2,
            1,
            3,
            true,
            observed,
            Duration::from_secs(600),
        )
        .is_err());
        assert!(validate_deferred(
            &valid,
            ATLAS_MINI_RETRY_MODE,
            4,
            1,
            3,
            true,
            observed,
            Duration::from_secs(600),
        )
        .is_err());
        assert!(validate_deferred(
            &valid,
            ATLAS_MINI_RETRY_MODE,
            2,
            1,
            3,
            true,
            observed,
            Duration::from_secs(600),
        )
        .is_ok());
    }
}
