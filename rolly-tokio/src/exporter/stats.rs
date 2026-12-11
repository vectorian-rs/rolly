//! Exporter health statistics, read by the application while the worker
//! updates them.

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use super::SIGNALS;
use crate::delivery::Outcome;
use crate::sync::lock;

/// A point-in-time view of an exporter, for health checks and dashboards.
///
/// Counters start at zero when the exporter starts. Read them with
/// [`TokioExporter::stats`](crate::TokioExporter::stats) or
/// [`TelemetryGuard::exporter_stats`](crate::TelemetryGuard::exporter_stats).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExporterStats {
    /// State and counters for trace uploads.
    pub traces: EndpointStats,
    /// State and counters for log uploads.
    pub logs: EndpointStats,
    /// State and counters for metric uploads.
    pub metrics: EndpointStats,
    /// Bytes in uploads in flight, for all signals, charged as in
    /// [`ExporterLimits::max_buffered_bytes`](rolly::ExporterLimits::max_buffered_bytes).
    pub in_flight_bytes: usize,
    /// [`telemetry_dropped_total`](rolly::telemetry_dropped_total) when read:
    /// every payload this process dropped, in any exporter.
    pub dropped_total: u64,
}

/// One signal's endpoint, as seen by its exporter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EndpointStats {
    /// Whether the exporter sends this signal.
    pub configured: bool,
    /// Bytes waiting in memory for upload, charged as in
    /// [`ExporterLimits::max_buffered_bytes`](rolly::ExporterLimits::max_buffered_bytes).
    pub queued_bytes: usize,
    /// Requests with a valid success acknowledgment, including disk replays
    /// and metric snapshots. Collector warnings and partial rejections count here.
    pub exports_accepted: u64,
    /// Requests that ended any other way, including an HTTP 200 response
    /// whose acknowledgment could not confirm delivery.
    pub exports_failed: u64,
    /// How long the endpoint has looked unavailable, or `None` while it
    /// answers. Set by the first failure that says it is down; cleared by
    /// the next request it takes or refuses.
    pub down_for: Option<Duration>,
}

#[derive(Default, Clone, Copy)]
struct Counters {
    accepted: u64,
    failed: u64,
    /// When a job first found the endpoint unavailable, in this outage.
    down_since: Option<Instant>,
}

/// What a finished job says about whether its endpoint is available.
pub(super) enum Availability {
    /// It looked unavailable, or did not answer.
    Down,
    /// It took the data or refused it for good.
    Answered,
    /// Nothing either way.
    Unknown,
}

/// An endpoint went down, or came back after this long.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HealthChange {
    Down,
    Back(Duration),
}

/// What the worker has learned per endpoint. The worker writes it; the
/// application reads it through [`ExporterStats`].
#[derive(Default)]
pub(super) struct Stats(Mutex<[Counters; SIGNALS.len()]>);

impl Stats {
    /// Record a finished job: the outcome of its upload, if it made one,
    /// and what it says about the endpoint. Returns the endpoint's health
    /// change, if any, so each outage is reported once.
    pub(super) fn record(
        &self,
        endpoint: usize,
        outcome: Option<&Outcome>,
        availability: Availability,
        now: Instant,
    ) -> Option<HealthChange> {
        let mut counters = lock(&self.0);
        let counters = &mut counters[endpoint];
        // A 200 with an invalid acknowledgment is not retried, but is not
        // confirmed delivery either. Count it independently of the replay verdict.
        match outcome {
            Some(outcome) if outcome.accepted() => {
                counters.accepted += 1;
            }
            Some(_) => counters.failed += 1,
            None => {}
        }
        match (availability, counters.down_since) {
            (Availability::Down, None) => {
                counters.down_since = Some(now);
                Some(HealthChange::Down)
            }
            (Availability::Answered, Some(down_at)) => {
                counters.down_since = None;
                Some(HealthChange::Back(now.saturating_duration_since(down_at)))
            }
            _ => None,
        }
    }

    /// Combine the counters with the buffer's current usage.
    pub(super) fn read(
        &self,
        enabled: [bool; SIGNALS.len()],
        queued: [usize; SIGNALS.len()],
        in_flight_bytes: usize,
    ) -> ExporterStats {
        let counters = *lock(&self.0);
        let now = Instant::now();
        let [traces, logs, metrics] = std::array::from_fn(|i| EndpointStats {
            configured: enabled[i],
            queued_bytes: queued[i],
            exports_accepted: counters[i].accepted,
            exports_failed: counters[i].failed,
            down_for: counters[i]
                .down_since
                .map(|since| now.saturating_duration_since(since)),
        });
        ExporterStats {
            traces,
            logs,
            metrics,
            in_flight_bytes,
            dropped_total: rolly::telemetry_dropped_total(),
        }
    }
}
