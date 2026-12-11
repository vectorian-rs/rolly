//! Background scheduling, upload jobs, and replay for the Tokio exporter.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rolly::spool::SpoolConfig;
use rolly::Compression;
use tokio::sync::{mpsc, watch};
use tokio::task::{Id, JoinError, JoinSet};
use tokio::time::Instant;

use crate::buffer::Reservation;
use crate::delivery::{self, Outcome, Verdict};
use crate::spooler::{Spill, Spooler};
use crate::sync::lock;

use super::stats::{Availability, HealthChange};
use super::{Ack, Shared, SnapshotHold, METRICS, SIGNALS};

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
    disk: Option<Disk>,
    failures: FailureLog,
    /// Drop reasons already warned about, as [`super::Drops`] bits.
    warned: u8,
}

/// Failed exports are warned about at once for each endpoint, then at most
/// once per [`FAILURE_LOG_INTERVAL`], with the number not reported between.
/// An outage would otherwise print one warning per batch.
#[derive(Default)]
struct FailureLog {
    last: [Option<Instant>; SIGNALS.len()],
    suppressed: [u64; SIGNALS.len()],
}

const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);

impl FailureLog {
    /// Whether to warn about a failure now; if so, how many earlier failures
    /// were not reported.
    fn allow(&mut self, endpoint: usize, now: Instant) -> Option<u64> {
        let recent = self.last[endpoint]
            .is_some_and(|last| now.saturating_duration_since(last) < FAILURE_LOG_INTERVAL);
        if recent {
            self.suppressed[endpoint] += 1;
            return None;
        }
        self.last[endpoint] = Some(now);
        Some(std::mem::take(&mut self.suppressed[endpoint]))
    }

    /// The endpoint answered again: report its next failure at once.
    /// Returns the failures not reported so far.
    fn reset(&mut self, endpoint: usize) -> u64 {
        self.last[endpoint] = None;
        std::mem::take(&mut self.suppressed[endpoint])
    }
}

struct Disk {
    spool: Arc<Spooler>,
    endpoints: [Endpoint; SIGNALS.len()],
    /// Most body bytes one replay request merges, within the request limit.
    max_replay: usize,
}

/// Replay state of one signal's endpoint.
#[derive(Clone, Copy)]
struct Endpoint {
    /// The job replaying its spooled data, if one is running. Replay jobs do
    /// not count against `concurrency`.
    replay: Option<Id>,
    /// The most body bytes one replay request merges. Halved each time the
    /// endpoint rejects a merged request as invalid or too large; reset once
    /// the signal's spool is empty.
    replay_limit: usize,
    /// Set while replay waits: the endpoint looks unavailable, or failed the
    /// last replay.
    probe: Option<Probe>,
}

impl Endpoint {
    /// Wait before the next replay, and at least until `retry_at`. A failed
    /// replay doubles the wait; uploads that fail in the same outage do not.
    fn back_off(&mut self, retry_at: Option<Instant>, replayed: bool, hold_back: bool) {
        let now = Instant::now();
        let retry_at = retry_at.unwrap_or(now);
        self.probe = Some(match self.probe {
            Some(current) if !replayed => Probe {
                at: current.at.max(retry_at),
                hold_back,
                ..current
            },
            // Start probing, or a replay failed: wait longer.
            current => {
                let delay = current.map_or(PROBE_MIN, |p| (p.delay * 2).min(PROBE_MAX));
                Probe {
                    at: (now + delay).max(retry_at),
                    delay,
                    hold_back,
                }
            }
        });
    }
}

impl Endpoint {
    fn new(replay_limit: usize) -> Self {
        Self {
            replay: None,
            replay_limit,
            probe: None,
        }
    }
}

/// Runs however the worker ends, including when its runtime shuts down or it
/// panics: later sends are refused and counted, and what is still queued is
/// freed and counted instead of waiting for a worker that is gone.
impl Drop for Worker {
    fn drop(&mut self) {
        let pending = {
            let mut state = lock(&self.shared.snapshots.state);
            state.closed = true;
            state.pending.take()
        };
        rolly::__private::add_dropped_total(
            self.shared.buffer.discard() + u64::from(pending.is_some()),
        );
    }
}

/// Sends request bodies to the configured endpoints.
#[derive(Clone)]
struct Uploader {
    client: reqwest::Client,
    urls: Arc<[Option<String>; SIGNALS.len()]>,
    compression: Compression,
    timeout: Duration,
}

impl Uploader {
    /// Send `body` to the endpoint of `signal`, which must be configured.
    async fn upload(&self, signal: usize, body: Bytes) -> (Outcome, Option<Instant>) {
        let url = self.urls[signal].as_deref().unwrap();
        delivery::upload(&self.client, url, body, self.compression, self.timeout).await
    }
}

#[derive(Clone, Copy)]
struct Probe {
    /// When to replay next.
    at: Instant,
    delay: Duration,
    /// The endpoint looks unavailable: new batches go to disk untried.
    /// Otherwise only replay waits.
    hold_back: bool,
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

/// Replay merges consecutive spooled batches of one signal into requests of
/// up to this size, or the request limit if that is smaller.
const REPLAY_BYTES: usize = 1024 * 1024;
const PROBE_MIN: Duration = Duration::from_secs(1);
const PROBE_MAX: Duration = Duration::from_secs(30);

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
            self.disk = spool.map(|spool| Disk {
                spool,
                endpoints: [Endpoint::new(REPLAY_BYTES.min(max_request)); SIGNALS.len()],
                max_replay: REPLAY_BYTES.min(max_request),
            });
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
            let probe_at = self.start_replays();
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
            lock(&self.shared.snapshots.state).closed = true;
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
            for (endpoint, signal) in SIGNALS.iter().enumerate() {
                let not_reported = self.failures.reset(endpoint);
                if not_reported > 0 {
                    tracing::warn!(target: crate::DIAGNOSTICS, signal = signal.directory_name(),
                        not_reported, "Collector exports failed since the last warning");
                }
            }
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
            let signal = SIGNALS[endpoint].directory_name();
            let attempt = report.attempt.as_ref();
            let change = self.shared.stats.record(
                endpoint,
                attempt.map(|a| &a.outcome),
                report.collector.availability(),
                now,
            );
            match change {
                Some(HealthChange::Down) => tracing::warn!(target: crate::DIAGNOSTICS,
                    signal, "Collector endpoint is down"),
                Some(HealthChange::Back(duration)) => {
                    let not_reported = self.failures.reset(endpoint);
                    tracing::info!(target: crate::DIAGNOSTICS,
                        signal, outage_seconds = duration.as_secs_f64(), failures_not_reported = not_reported,
                        "Collector endpoint is back");
                }
                None => {}
            }
            let failed = attempt.filter(|a| a.outcome != Outcome::Delivered);
            if let Some(attempt) = failed {
                if let Some(not_reported) = self.failures.allow(endpoint, now) {
                    // Outcome's Display omits request URLs and untrusted collector text.
                    let (outcome, kept_on_disk) = (&attempt.outcome, attempt.kept_on_disk);
                    match attempt.kind {
                        AttemptKind::Export => tracing::warn!(target: crate::DIAGNOSTICS,
                            signal, outcome = %outcome, kept_on_disk, not_reported,
                            "Collector export did not complete cleanly"),
                        AttemptKind::Replay { retrying_smaller } => {
                            tracing::warn!(target: crate::DIAGNOSTICS,
                            signal, outcome = %outcome, retrying_smaller, kept_on_disk, not_reported,
                            "Collector replay did not complete cleanly")
                        }
                    }
                }
            }
        }
        if let Some(disk) = &mut self.disk {
            disk.finished(id, report);
        }
    }

    /// Warn once about each reason producers have dropped telemetry for.
    /// Producers only set a bit: writing a warning could block them.
    fn warn_about_drops(&mut self) {
        let new = self.shared.drops.load(Ordering::Relaxed) & !self.warned;
        self.warned |= new;
        for (bit, message) in super::Drops::MESSAGES {
            if new & bit != 0 {
                tracing::warn!(target: crate::DIAGNOSTICS, "{message} (counted by telemetry_dropped_total)");
            }
        }
    }

    fn dispatch(&mut self, barrier: Option<u64>, take_snapshot: &mut bool) {
        let replays = self.disk.as_ref().map_or(0, |disk| {
            disk.endpoints.iter().filter(|e| e.replay.is_some()).count()
        });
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
        // Snapshots share the metrics endpoint but are never spooled: the
        // next one supersedes them.
        let endpoint = signal.min(METRICS);
        let disk = self.disk.as_ref().filter(|_| signal != SNAPSHOT);

        let mut pending = crate::loss::PendingLoss(payloads as u64);
        if let Some(disk) = disk.filter(|disk| {
            let probe = disk.endpoints[endpoint].probe;
            probe.is_some_and(|probe| probe.hold_back)
        }) {
            // The endpoint looks unavailable: spool without trying it.
            let spool = disk.spool.clone();
            self.jobs.spawn(async move {
                let _reservation = reservation;
                pending.disarm(); // The spool owns drop accounting from here.
                spool.append(signal, body, payloads, Spill::HeldBack).await;
                Report::new(signal, Collector::Unknown)
            });
            return true;
        }

        let spool = disk.map(|disk| disk.spool.clone());
        let uploader = self.uploader.clone();
        self.jobs.spawn(async move {
            // Budgets are released when the job ends, even on panic.
            let _held: (Option<Reservation>, Option<SnapshotHold>) = (reservation, snapshot);
            let (outcome, retry_at) = uploader.upload(endpoint, body.clone()).await;
            pending.disarm(); // Completed uploads are reported, even on failure.
            let verdict = outcome.verdict();
            let kept = match spool {
                Some(spool) if verdict.spillable() => {
                    spool
                        .append(signal, body, payloads, Spill::UploadFailed)
                        .await
                }
                _ => false,
            };
            let collector = match verdict {
                Verdict::Taken | Verdict::Refused => Collector::Answered,
                Verdict::Unanswered | Verdict::Down => Collector::Down(retry_at),
                // Not retried and not spooled, per the delivery rules.
                Verdict::Failed => Collector::Unknown,
            };
            Report {
                attempt: Some(Attempt {
                    outcome,
                    kept_on_disk: kept,
                    kind: AttemptKind::Export,
                }),
                ..Report::new(endpoint, collector)
            }
        });
        true
    }

    /// Start replaying spooled data of each signal where it is due: right
    /// away while its endpoint is up, at the probe time after a failure.
    /// Returns the earliest probe time still ahead.
    fn start_replays(&mut self) -> Option<Instant> {
        let disk = self.disk.as_mut()?;
        let now = Instant::now();
        let mut next_probe: Option<Instant> = None;
        for (signal, endpoint) in disk.endpoints.iter_mut().enumerate() {
            // Data of signals this exporter does not send stays on disk.
            if endpoint.replay.is_some()
                || self.uploader.urls[signal].is_none()
                || !disk.spool.has_data(signal)
            {
                continue;
            }
            match endpoint.probe {
                Some(probe) if now < probe.at => {
                    next_probe = Some(next_probe.map_or(probe.at, |at| at.min(probe.at)));
                }
                _ => {
                    let job = replay(
                        disk.spool.clone(),
                        self.uploader.clone(),
                        signal,
                        endpoint.replay_limit,
                    );
                    endpoint.replay = Some(self.jobs.spawn(job).id());
                }
            }
        }
        next_probe
    }
}

impl Disk {
    /// Update the replay state with what the job `id` learned, if it did not
    /// panic.
    fn finished(&mut self, id: Id, report: Option<Report>) {
        let replayed = self.endpoints.iter().position(|e| e.replay == Some(id));
        if let Some(signal) = replayed {
            self.endpoints[signal].replay = None;
        }
        if let Some(report) = report {
            let endpoint = &mut self.endpoints[report.signal];
            if let Some(limit) = report.replay_limit {
                endpoint.replay_limit = limit;
            }
            match report.collector {
                Collector::Answered if replayed.is_some() => endpoint.probe = None,
                // A live answer ends an outage, not a replay's own backoff.
                Collector::Answered => endpoint.probe = endpoint.probe.filter(|p| !p.hold_back),
                Collector::Down(retry_at) => endpoint.back_off(retry_at, replayed.is_some(), true),
                Collector::Failed(retry_at) => endpoint.back_off(retry_at, true, false),
                Collector::Unknown => {}
            }
        }
        // Without spooled data there is nothing to probe with or split.
        for (signal, endpoint) in self.endpoints.iter_mut().enumerate() {
            if !self.spool.has_data(signal) {
                endpoint.probe = None;
                endpoint.replay_limit = self.max_replay;
            }
        }
    }
}

/// Replay the oldest records of one signal, merged up to `max_bytes`. A
/// merged request that is refused as invalid or too large, or gets no
/// answer, is retried in halves, so only a batch rejected on its own is
/// deleted. Other failures keep the data on disk.
async fn replay(
    spool: Arc<Spooler>,
    uploader: Uploader,
    signal: usize,
    max_bytes: usize,
) -> Report {
    let Some(mut chunk) = spool.read(signal, max_bytes).await else {
        return Report::new(signal, Collector::Unknown);
    };
    let len = chunk.body.len();
    let body = Bytes::from(std::mem::take(&mut chunk.body));
    let (outcome, retry_at) = uploader.upload(signal, body).await;
    let verdict = outcome.verdict();
    let split = chunk.records > 1 && matches!(verdict, Verdict::Refused | Verdict::Unanswered);
    let settled = !split && matches!(verdict, Verdict::Taken | Verdict::Refused);
    if settled {
        spool.consume(chunk).await;
    }
    let collector = match verdict {
        Verdict::Taken | Verdict::Refused => Collector::Answered,
        Verdict::Unanswered | Verdict::Down => Collector::Down(retry_at),
        Verdict::Failed => Collector::Failed(retry_at),
    };
    Report {
        signal,
        collector,
        replay_limit: split.then_some(len / 2),
        attempt: Some(Attempt {
            outcome,
            kept_on_disk: !settled,
            kind: AttemptKind::Replay {
                retrying_smaller: split,
            },
        }),
    }
}

#[cfg(test)]
mod tests;
