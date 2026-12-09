//! Exporter health statistics, read by the application while the worker
//! updates them.

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use super::SIGNALS;
use crate::buffer::lock;
use crate::delivery::Verdict;

/// A point-in-time view of an exporter, for health checks and dashboards.
///
/// Counters start at zero when the exporter starts. Read them with
/// [`TokioExporter::stats`](crate::TokioExporter::stats) or
/// [`TelemetryGuard::exporter_stats`](crate::TelemetryGuard::exporter_stats).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExporterStats {
    pub traces: EndpointStats,
    pub logs: EndpointStats,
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
    /// Requests the collector took, including disk replays and metric
    /// snapshots. Partial rejections count here.
    pub exports_accepted: u64,
    /// Requests that ended any other way: refused, unanswered, unavailable,
    /// or failed in transport.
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
    down_since: Option<Instant>,
}

/// What the worker has learned per endpoint.
#[derive(Default)]
pub(super) struct Stats(Mutex<[Counters; SIGNALS.len()]>);

impl Stats {
    /// Record a finished job: the verdict of its upload, if it made one,
    /// and whether the endpoint now looks down.
    pub(super) fn record(
        &self,
        endpoint: usize,
        verdict: Option<Verdict>,
        down_since: Option<Instant>,
    ) {
        let mut counters = lock(&self.0);
        let counters = &mut counters[endpoint];
        match verdict {
            Some(Verdict::Taken) => counters.accepted += 1,
            Some(_) => counters.failed += 1,
            None => {}
        }
        counters.down_since = down_since;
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
