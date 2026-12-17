//! Background scheduling, upload jobs and drain barriers for the Tokio exporter.

mod diagnostics;
mod replay;
mod upload;

use diagnostics::FailureLog;
use replay::DiskReplay;
use upload::Uploader;

use std::sync::Arc;
use std::time::Duration;

use rolly::spool::SpoolConfig;
use rolly::Compression;
use tokio::sync::{mpsc, watch};
use tokio::task::{Id, JoinError, JoinSet};
use tokio::time::Instant;

use crate::delivery::Outcome;
use crate::spooler::Spooler;

use super::shared::Shared;
use super::stats::Availability;
use super::{Ack, SIGNALS};

/// Dispatch slot for cumulative snapshots, after the signals in [`SIGNALS`].
/// Snapshots go to the metrics endpoint.
const SNAPSHOT: usize = 3;

pub(super) struct Worker {
    uploader: Uploader,
    concurrency: usize,
    shared: Arc<Shared>,
    jobs: JoinSet<Report>,
    next_signal: usize,
    /// Signals whose partial batches the timer marked for sending.
    ready: [bool; 3],
    /// The disk spool, if one is configured and open.
    disk: Option<DiskReplay>,
    failures: FailureLog,
    /// Drop reasons already warned about, as `Drops` bits.
    warned: u8,
}

/// Runs however the worker ends, including when its runtime shuts down or it
/// panics: later sends are refused and counted, and what is still queued is
/// freed and counted instead of waiting for a worker that is gone.
impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.discard_queued();
    }
}

/// What a finished job learned about the endpoint of `signal`.
struct Report {
    signal: usize,
    collector: Collector,
    /// Set by a replay whose merged request was refused, or got no answer:
    /// merge at most this many bytes from now on.
    replay_limit: Option<usize>,
    /// The upload the job made, if it made one.
    attempt: Option<Attempt>,
}

/// One upload and how it ended, for the statistics and diagnostics the
/// worker keeps. Jobs do not log.
struct Attempt {
    outcome: Outcome,
    /// The batch is on disk: spooled after failing, or kept by a replay.
    kept_on_disk: bool,
    kind: AttemptKind,
}

enum AttemptKind {
    Export,
    Replay { retrying_smaller: bool },
}

impl Collector {
    /// What this says about whether the endpoint is available.
    fn availability(&self) -> Availability {
        match self {
            Self::Down(_) => Availability::Down,
            Self::Answered => Availability::Answered,
            Self::Unknown | Self::Failed(_) => Availability::Unknown,
        }
    }
}

impl Report {
    fn new(signal: usize, collector: Collector) -> Self {
        Self {
            signal,
            collector,
            replay_limit: None,
            attempt: None,
        }
    }
}

/// The `Option<Instant>` is the time the collector asked not to be tried
/// before, if it asked.
enum Collector {
    Unknown,
    /// It took the data or refused it for good.
    Answered,
    /// It looked unavailable, or did not answer.
    Down(Option<Instant>),
    /// It failed a replay in a way that says nothing about the data, nor
    /// that it is down, such as an authentication or server error.
    Failed(Option<Instant>),
}

impl Worker {
    pub(super) fn new(
        client: reqwest::Client,
        urls: [Option<String>; SIGNALS.len()],
        compression: Compression,
        shared: Arc<Shared>,
        concurrency: usize,
        timeout: Duration,
    ) -> Self {
        Self {
            uploader: Uploader {
                client,
                urls: Arc::new(urls),
                compression,
                timeout,
            },
            concurrency,
            shared,
            jobs: JoinSet::new(),
            next_signal: 0,
            ready: [false; 3],
            warned: 0,
            disk: None,
            failures: FailureLog::default(),
        }
    }

    /// Keep the worker alive until it drains or the earliest requested deadline expires.
    pub(super) fn spawn(
        self,
        rx: mpsc::Receiver<Ack>,
        shutdown_rx: watch::Receiver<Option<Instant>>,
        running: watch::Sender<()>,
        flush_interval: Duration,
        disk: Option<SpoolConfig>,
        max_request_bytes: usize,
    ) {
        let mut deadline_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            let _running = running;
            let deadline = async move {
                while let Some(at) = deadline_rx
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|value| *value)
                {
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(at) => break,
                        result = deadline_rx.changed() => { if result.is_err() { break; } }
                    }
                }
            };
            tokio::select! {
                biased;
                _ = deadline => tracing::warn!(target: crate::DIAGNOSTICS, "Shutdown deadline expired; discarding unfinished telemetry"),
                _ = self.run(rx, shutdown_rx, flush_interval, disk, max_request_bytes) => {},
            }
        });
    }

    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Ack>,
        mut shutdown: watch::Receiver<Option<Instant>>,
        flush_interval: Duration,
        disk: Option<SpoolConfig>,
        max_request: usize,
    ) {
        if let Some(config) = disk {
            let spool = Spooler::open(config, self.uploader.timeout).await;
            self.disk = spool.map(|spool| DiskReplay::new(spool, max_request));
        }
        let shared = self.shared.clone();
        let mut interval = tokio::time::interval(flush_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        loop {
            if shutdown.borrow().is_some() {
                self.drain(true).await;
                break;
            }
            self.warn_about_drops();
            self.dispatch(None, &mut true);
            let probe_at = self
                .disk
                .as_mut()
                .and_then(|disk| disk.start_due(&self.uploader, &mut self.jobs));
            tokio::select! {
                biased;
                _ = shutdown.changed() => {},
                command = rx.recv() => {
                    let Some(done) = command else {
                        shared.request_shutdown(shared.shutdown_deadline());
                        continue;
                    };
                    if !done.is_closed() {
                        self.drain(false).await;
                        let _ = done.send(());
                    }
                }
                Some(result) = self.jobs.join_next_with_id(), if !self.jobs.is_empty() => {
                    self.finished(result);
                }
                _ = interval.tick() => {
                    self.ready = std::array::from_fn(|s| shared.buffer.queued_len(s) > 0);
                }
                _ = tokio::time::sleep_until(probe_at.unwrap_or_else(Instant::now)), if probe_at.is_some() => {}
                _ = shared.wake.notified() => {}
            }
        }
    }

    /// Send or spool everything queued so far and wait for all jobs to finish.
    /// Spooled data is not replayed during a drain.
    async fn drain(&mut self, shutdown: bool) {
        let barrier = if shutdown {
            self.shared.close_snapshots();
            self.shared.buffer.close()
        } else {
            self.shared.buffer.barrier()
        };
        // Just one additional snapshot per flush. A live periodic producer
        // must not keep this barrier open indefinitely.
        let mut take_snapshot = true;
        loop {
            self.dispatch(Some(barrier), &mut take_snapshot);
            match self.jobs.join_next_with_id().await {
                Some(result) => self.finished(result),
                None => break,
            }
        }
        self.warn_about_drops();
        if shutdown {
            self.failures.report_suppressed();
            // Release the spool directory before acknowledging shutdown.
            self.disk = None;
        }
    }

    fn finished(&mut self, result: Result<(Id, Report), JoinError>) {
        let (id, report) = match result {
            Ok((id, report)) => (id, Some(report)),
            Err(error) => {
                tracing::error!(target: crate::DIAGNOSTICS, cancelled = error.is_cancelled(),
                    "Export task failed");
                (error.id(), None)
            }
        };
        if let Some(report) = &report {
            let now = Instant::now();
            let endpoint = report.signal;
            let attempt = report.attempt.as_ref();
            let change = self.shared.stats.record(
                endpoint,
                attempt.map(|a| &a.outcome),
                report.collector.availability(),
                now,
            );
            self.failures.report(endpoint, change, attempt, now);
        }
        if let Some(disk) = &mut self.disk {
            disk.finished(id, report);
        }
    }

    fn dispatch(&mut self, barrier: Option<u64>, take_snapshot: &mut bool) {
        let replays = self.disk.as_ref().map_or(0, DiskReplay::active);
        while self.jobs.len() - replays < self.concurrency {
            if !(0..4).any(|offset| {
                let signal = (self.next_signal + offset) % 4;
                if self.dispatch_one(signal, barrier, take_snapshot) {
                    self.next_signal = (signal + 1) % 4;
                    true
                } else {
                    false
                }
            }) {
                break;
            }
        }
    }

    fn dispatch_one(
        &mut self,
        signal: usize,
        barrier: Option<u64>,
        take_snapshot: &mut bool,
    ) -> bool {
        let (body, payloads, reservation, snapshot) = if signal == SNAPSHOT {
            if !*take_snapshot {
                return false;
            }
            let Some((body, hold)) = self.shared.take_snapshot() else {
                return false;
            };
            *take_snapshot = false;
            (body, 1, None, Some(hold))
        } else {
            // Partial batches wait for the timer, except during a drain.
            let partial = barrier.is_some() || self.ready[signal];
            let Some(batch) = self.shared.buffer.take(signal, barrier, partial) else {
                return false;
            };
            // Keep a partial remainder ready if a timer marked it.
            self.ready[signal] &= batch.remaining > 0;
            (batch.body, batch.payloads, Some(batch.reservation), None)
        };
        self.spawn_upload(signal, body, payloads, reservation, snapshot);
        true
    }
}

#[cfg(test)]
mod tests;
