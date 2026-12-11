use std::time::Duration;

use tokio::time::Instant;

use super::super::stats::{HealthChange, Stats};
use super::Collector;

/// Record a job that learned `collector` about `endpoint`, with no upload.
fn observe(
    stats: &Stats,
    endpoint: usize,
    collector: &Collector,
    now: Instant,
) -> Option<HealthChange> {
    stats.record(endpoint, None, collector.availability(), now)
}

#[test]
fn each_change_is_reported_once_in_both_directions() {
    let health = Stats::default();
    let start = Instant::now();
    let logs = 1;

    // Answers while up and failures that say nothing about it are quiet.
    assert_eq!(observe(&health, logs, &Collector::Answered, start), None);
    assert_eq!(observe(&health, logs, &Collector::Unknown, start), None);
    assert_eq!(
        observe(&health, logs, &Collector::Failed(None), start),
        None
    );

    assert_eq!(
        observe(&health, logs, &Collector::Down(None), start),
        Some(HealthChange::Down)
    );
    // Further failures in the same outage, and failed requests that got a
    // non-transient answer, do not end or repeat it.
    let later = start + Duration::from_millis(1500);
    assert_eq!(observe(&health, logs, &Collector::Down(None), later), None);
    assert_eq!(
        observe(&health, logs, &Collector::Failed(None), later),
        None
    );
    assert_eq!(observe(&health, logs, &Collector::Unknown, later), None);

    let back = start + Duration::from_millis(42_300);
    assert_eq!(
        observe(&health, logs, &Collector::Answered, back),
        Some(HealthChange::Back(Duration::from_millis(42_300)))
    );
    assert_eq!(observe(&health, logs, &Collector::Answered, back), None);
}

#[test]
fn endpoints_are_tracked_separately() {
    let health = Stats::default();
    let now = Instant::now();
    let (traces, metrics) = (0, 2);
    assert!(observe(&health, traces, &Collector::Down(None), now).is_some());
    assert!(observe(&health, metrics, &Collector::Down(None), now).is_some());
    assert_eq!(
        observe(&health, traces, &Collector::Answered, now),
        Some(HealthChange::Back(Duration::ZERO))
    );
    // Metrics stay down until their own endpoint answers.
    assert_eq!(observe(&health, metrics, &Collector::Down(None), now), None);
    assert_eq!(
        observe(&health, metrics, &Collector::Answered, now),
        Some(HealthChange::Back(Duration::ZERO))
    );
}

#[test]
fn failures_are_reported_at_once_then_at_most_once_a_minute() {
    let mut log = super::FailureLog::default();
    let start = tokio::time::Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    assert_eq!(log.allow(0, at(0)), Some(0));
    assert_eq!(log.allow(0, at(1)), None);
    assert_eq!(log.allow(0, at(2)), None);
    // Endpoints are limited separately.
    assert_eq!(log.allow(1, at(2)), Some(0));
    // The next report says how many were not reported.
    assert_eq!(log.allow(0, at(61)), Some(2));
    assert_eq!(log.allow(0, at(62)), None);
    // Once the endpoint answers again, the held-back count is handed over
    // for the recovery event, and its next failure is news.
    assert_eq!(log.reset(0), 1);
    assert_eq!(log.allow(0, at(63)), Some(0));
}
