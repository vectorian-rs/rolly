//! Admission state shared by exporter handles and their worker. Snapshots have
//! their own slot and budget, separate from ordinary queued payloads.

use bytes::Bytes;
use rolly::ExporterLimits;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::stats::Stats;
use super::ExporterConfig;
use crate::buffer::{Buffer, Rejected};
use crate::sync::lock;

/// State shared by producers and the background worker.
pub(super) struct Shared {
    pub(super) enabled: [bool; 3],
    pub(super) buffer: Arc<Buffer>,
    snapshots: SnapshotSlot,
    /// Wakes the worker when a full batch or a snapshot is ready.
    pub(super) wake: Notify,
    /// Why producers have dropped telemetry, as [`Drops`] bits. The worker
    /// emits one tracing warning per reason: running a subscriber could block the
    /// producer.
    pub(super) drops: AtomicU8,
    pub(super) stats: Stats,
    shutdown_timeout: Duration,
    shutdown: watch::Sender<Option<Instant>>,
    pub(super) stopped: watch::Receiver<()>,
}

/// Reasons producers drop telemetry, as bits of [`Shared::drops`].
pub(super) struct Drops;

impl Drops {
    const FULL: u8 = 1;
    const OVER_REQUEST_LIMIT: u8 = 2;
    const OVER_BUDGET: u8 = 4;
    const SNAPSHOT_TOO_LARGE: u8 = 8;
    pub(super) const MESSAGES: [(u8, &str); 4] = [
        (
            Self::FULL,
            "Export buffer full; dropping the oldest queued telemetry",
        ),
        (
            Self::OVER_REQUEST_LIMIT,
            "Dropping telemetry larger than ExporterLimits::max_request_bytes",
        ),
        (
            Self::OVER_BUDGET,
            "Dropping telemetry larger than half of ExporterLimits::max_buffered_bytes",
        ),
        (
            Self::SNAPSHOT_TOO_LARGE,
            "Dropping oversized metrics snapshot; raise ExporterLimits::max_metrics_snapshot_bytes or max_request_bytes",
        ),
    ];
}

struct SnapshotSlot {
    limit: usize,
    state: Mutex<SnapshotState>,
}

#[derive(Default)]
struct SnapshotState {
    pending: Option<Bytes>,
    in_flight: bool,
    closed: bool,
}

/// Marks the snapshot upload finished when dropped, even if the upload panics.
pub(super) struct SnapshotHold(Arc<Shared>);

impl Drop for SnapshotHold {
    fn drop(&mut self) {
        lock(&self.0.snapshots.state).in_flight = false;
    }
}

impl Shared {
    pub(super) fn new(
        enabled: [bool; 3],
        config: &ExporterConfig,
        limits: &ExporterLimits,
        shutdown: watch::Sender<Option<Instant>>,
        stopped: watch::Receiver<()>,
    ) -> Self {
        Self {
            enabled,
            buffer: Arc::new(Buffer::new(
                limits.max_buffered_bytes,
                config.batch_size.max(1),
                limits.max_request_bytes,
            )),
            snapshots: SnapshotSlot {
                limit: limits
                    .max_metrics_snapshot_bytes
                    .min(limits.max_request_bytes),
                state: Mutex::default(),
            },
            wake: Notify::new(),
            drops: AtomicU8::new(0),
            stats: Stats::default(),
            shutdown_timeout: limits.shutdown_timeout,
            shutdown,
            stopped,
        }
    }

    pub(super) fn close_snapshots(&self) {
        lock(&self.snapshots.state).closed = true;
    }

    pub(super) fn discard_queued(&self) {
        let pending = {
            let mut state = lock(&self.snapshots.state);
            state.closed = true;
            state.pending.take()
        };
        rolly::__private::add_dropped_total(self.buffer.discard() + u64::from(pending.is_some()));
    }

    /// `shutdown_timeout` from now; `Prepared::new` caps it at an hour.
    pub(super) fn shutdown_deadline(&self) -> Instant {
        Instant::now() + self.shutdown_timeout
    }

    pub(super) fn request_shutdown(&self, deadline: Instant) -> Instant {
        self.shutdown.send_if_modified(|current| {
            if current.is_some_and(|at| at <= deadline) {
                return false;
            }
            *current = Some(deadline);
            true
        });
        self.shutdown.borrow().unwrap_or(deadline)
    }

    /// Queue a payload; returns how many payloads were dropped.
    pub(super) fn push(&self, signal: usize, data: Vec<u8>) -> u64 {
        if !self.enabled[signal] {
            return 0;
        }
        match self.buffer.push(signal, data, &self.wake) {
            Ok(0) => 0,
            Ok(evicted) => self.dropped(Drops::FULL, evicted),
            Err(Rejected::OverRequestLimit) => self.dropped(Drops::OVER_REQUEST_LIMIT, 1),
            Err(Rejected::OverBudget) => self.dropped(Drops::OVER_BUDGET, 1),
            // Sent after shutdown: counted, with nothing to warn about.
            Err(Rejected::Closed) => 1,
        }
    }

    /// Note why `count` payloads were dropped. The first time for a reason,
    /// wake the worker so its warning is not held back until the next tick.
    fn dropped(&self, reason: u8, count: u64) -> u64 {
        if self.drops.fetch_or(reason, Ordering::Relaxed) & reason == 0 {
            self.wake.notify_one();
        }
        count
    }

    pub(super) fn replace_snapshot(&self, data: Vec<u8>) {
        if data.len() > self.snapshots.limit {
            rolly::__private::add_dropped_total(self.dropped(Drops::SNAPSHOT_TOO_LARGE, 1));
            return;
        }
        self.snapshots.replace(data, &self.wake);
    }

    pub(super) fn take_snapshot(self: &Arc<Self>) -> Option<(Bytes, SnapshotHold)> {
        let mut state = lock(&self.snapshots.state);
        if state.in_flight {
            return None;
        }
        let body = state.pending.take()?;
        state.in_flight = true;
        Some((body, SnapshotHold(self.clone())))
    }
}

impl SnapshotSlot {
    fn replace(&self, data: Vec<u8>, wake: &Notify) {
        // Convert outside the lock; the worker takes it on every loop pass.
        let data = Bytes::from(data.into_boxed_slice());
        let mut state = lock(&self.state);
        if state.closed {
            rolly::__private::increment_dropped_total();
            return;
        }
        // Coalescing is intentional: the newer snapshot carries the cumulative
        // values. Older exemplars and intermediate gauge values may be lost.
        let previous = state.pending.replace(data);
        drop(state);
        drop(previous);
        wake.notify_one();
    }
}

#[cfg(test)]
mod tests;
