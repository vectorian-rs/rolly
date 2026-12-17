//! Retry timing for live uploads and the collector's not-before deadline for replay.

use std::time::{Duration, SystemTime};

use reqwest::header::RETRY_AFTER;
use tokio::time::Instant;

pub(super) const BACKOFF: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(400),
    Duration::from_millis(1600),
];

pub(super) fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    parse_retry_after(response.headers().get(RETRY_AFTER)?.to_str().ok()?)
}

pub(super) fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

/// Replay can wait longer than a live upload. Substitute a far-future deadline
/// only when the platform cannot represent the requested instant.
pub(super) fn replay_deadline(delay: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(delay)
        .unwrap_or_else(|| now + Duration::from_secs(100 * 365 * 24 * 60 * 60))
}

/// Add jitter only to our fallback, not to a server-supplied delay.
pub(super) fn delay(backoff: Duration, retry_after: Option<Duration>) -> Duration {
    retry_after.unwrap_or_else(|| {
        backoff + Duration::from_millis(rand::random_range(0..=backoff.as_millis() as u64 / 2))
    })
}
