use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rolly::spool::{SpoolConfig, LOGS, METRICS, SIGNALS, TRACES};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::{Id, JoinError, JoinSet};
use tokio::time::Instant;

use crate::buffer::{lock, Buffer, Reservation, PAYLOAD_OVERHEAD};
use crate::delivery::{self, Outcome};
use crate::spooler::{Spill, Spooler};
pub use rolly::BackpressureStrategy;

/// Messages exposed by the test/benchmark exporter.
#[derive(Debug)]
pub enum ExportMessage {
    Traces(Bytes),
    Logs(Bytes),
    Metrics(Bytes),
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

/// Configuration for the exporter.
#[derive(Debug, Clone)]
pub struct ExporterConfig {
    pub traces_url: Option<String>,
    pub logs_url: Option<String>,
    pub metrics_url: Option<String>,
    /// Maximum number of payloads per HTTP batch. Batches are also limited so
    /// uploads in flight stay within half of
    /// [`ExporterLimits::max_buffered_bytes`].
    pub batch_size: usize,
    pub flush_interval: Duration,
    pub max_concurrent_exports: usize,
    pub backpressure_strategy: BackpressureStrategy,
}

impl Default for ExporterConfig {
    fn default() -> Self {
        Self {
            traces_url: None,
            logs_url: None,
            metrics_url: None,
            batch_size: 512,
            flush_interval: Duration::from_secs(1),
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        }
    }
}

/// Memory budgets and delivery deadline for the Tokio exporter.
#[derive(Debug, Clone)]
pub struct ExporterLimits {
    /// Memory for traces, logs and caller-supplied metrics, covering queued
    /// payloads and uploads in flight. Each payload is charged its size plus
    /// 64 bytes. When full, the oldest queued payloads are dropped; uploads in
    /// flight use at most half. Batch assembly may briefly use one extra copy
    /// of a batch.
    pub max_buffered_bytes: usize,
    /// Maximum size of each full cumulative snapshot. At most one is pending
    /// and one is in flight, with a separate budget from ordinary payloads.
    pub max_metrics_snapshot_bytes: usize,
    /// Maximum time spent on one export, including all attempts and delays.
    pub export_timeout: Duration,
    /// Opt-in disk spool. Batches that fail because the collector looks
    /// unavailable are kept on disk, within a size and age limit that drops
    /// the oldest data first, and are replayed once the collector answers.
    /// Cumulative metric snapshots are never spooled.
    pub disk: Option<SpoolConfig>,
}

impl Default for ExporterLimits {
    fn default() -> Self {
        Self {
            max_buffered_bytes: 8 * 1024 * 1024,
            max_metrics_snapshot_bytes: 4 * 1024 * 1024,
            export_timeout: Duration::from_secs(10),
            disk: None,
        }
    }
}

/// Handle to the exporter background task.
#[derive(Clone)]
pub struct Exporter {
    transport: Transport,
}

#[derive(Clone)]
enum Transport {
    Http(mpsc::Sender<Command>, Arc<Shared>),
    #[cfg(any(test, feature = "_bench"))]
    Test(mpsc::Sender<ExportMessage>),
}

/// State shared by producers and the background worker.
struct Shared {
    enabled: [bool; 3],
    buffer: Arc<Buffer>,
    snapshots: SnapshotSlot,
    /// Wakes the worker when a full batch or a snapshot is ready.
    wake: Notify,
    /// Set when the buffer drops payloads. The worker prints the warning:
    /// writing to stderr could block the producer.
    full: AtomicBool,
}

struct SnapshotSlot {
    limit: usize,
    state: Mutex<SnapshotState>,
    warned_oversized: AtomicBool,
}

#[derive(Default)]
struct SnapshotState {
    pending: Option<Bytes>,
    in_flight: bool,
    closed: bool,
}

/// Marks the snapshot upload finished when dropped, even if the upload panics.
struct SnapshotHold(Arc<Shared>);

impl Drop for SnapshotHold {
    fn drop(&mut self) {
        lock(&self.0.snapshots.state).in_flight = false;
    }
}

type Ack = oneshot::Sender<()>;

// Control callers may wait for a slot, but no telemetry producer uses this queue.
const CONTROL_CAPACITY: usize = 8;

enum Command {
    Flush(Ack),
    Shutdown(Ack),
}

/// Dispatch slot for cumulative snapshots, after the signals in [`SIGNALS`].
/// Snapshots go to the metrics endpoint.
const SNAPSHOT: usize = 3;

impl Exporter {
    /// Start the exporter with the default memory budgets and export deadline.
    pub fn start(config: ExporterConfig) -> Result<Self, StartError> {
        Self::start_with_limits(config, ExporterLimits::default())
    }

    /// Start the exporter with custom memory budgets and export deadline.
    ///
    /// Requires a Tokio runtime. Returns an error for invalid limits or if the
    /// HTTP client cannot be built.
    pub fn start_with_limits(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<Self, StartError> {
        tokio::runtime::Handle::try_current().map_err(|_| StartError::NoRuntime)?;
        if config.flush_interval.is_zero() {
            return Err(StartError::InvalidConfig("flush_interval must be > 0"));
        }
        if limits.max_buffered_bytes < 2 * PAYLOAD_OVERHEAD {
            return Err(StartError::InvalidConfig(
                "max_buffered_bytes must be at least 128",
            ));
        }
        if limits.max_metrics_snapshot_bytes == 0 || limits.export_timeout.is_zero() {
            return Err(StartError::InvalidConfig(
                "snapshot budget and export timeout must be > 0",
            ));
        }

        let client = delivery::client().map_err(StartError::HttpClient)?;
        let urls = [config.traces_url, config.logs_url, config.metrics_url];
        let shared = Arc::new(Shared {
            enabled: std::array::from_fn(|i| urls[i].is_some()),
            buffer: Arc::new(Buffer::new(
                limits.max_buffered_bytes,
                config.batch_size.max(1),
            )),
            snapshots: SnapshotSlot {
                limit: limits.max_metrics_snapshot_bytes,
                state: Mutex::default(),
                warned_oversized: AtomicBool::new(false),
            },
            wake: Notify::new(),
            full: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel(CONTROL_CAPACITY);
        let worker = Worker {
            uploader: Uploader {
                client,
                urls: Arc::new(urls),
                timeout: limits.export_timeout,
            },
            concurrency: config.max_concurrent_exports.max(1),
            shared: shared.clone(),
            jobs: JoinSet::new(),
            next_signal: 0,
            ready: [false; 3],
            warned_full: false,
            spool: None,
            replays: [None; 3],
            replay_limits: [REPLAY_BYTES; 3],
            probes: [None; 3],
        };
        tokio::spawn(worker.run(rx, config.flush_interval, limits.disk));
        Ok(Self {
            transport: Transport::Http(tx, shared),
        })
    }

    /// Create an exporter for testing that doesn't spawn the HTTP loop.
    #[cfg(any(test, feature = "_bench"))]
    pub fn start_test() -> (Self, mpsc::Receiver<ExportMessage>) {
        Self::start_test_with_capacity(64, BackpressureStrategy::Drop)
    }

    /// Create a test exporter with a specific channel capacity.
    #[cfg(any(test, feature = "_bench"))]
    pub fn start_test_with_capacity(
        capacity: usize,
        _strategy: BackpressureStrategy,
    ) -> (Self, mpsc::Receiver<ExportMessage>) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            Self {
                transport: Transport::Test(tx),
            },
            rx,
        )
    }

    /// Send encoded trace data to the exporter (non-blocking).
    pub fn send_traces(&self, data: Vec<u8>) {
        self.send_data(TRACES, data);
    }

    /// Send encoded log data to the exporter (non-blocking).
    pub fn send_logs(&self, data: Vec<u8>) {
        self.send_data(LOGS, data);
    }

    /// Send encoded metrics without assuming they are full cumulative snapshots.
    pub fn send_metrics(&self, data: Vec<u8>) {
        self.send_data(METRICS, data);
    }

    fn send_data(&self, signal: usize, data: Vec<u8>) {
        let dropped = match &self.transport {
            Transport::Http(_, shared) => shared.push(signal, data),
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(tx) => {
                let data = Bytes::from(data);
                let message = match signal {
                    TRACES => ExportMessage::Traces(data),
                    LOGS => ExportMessage::Logs(data),
                    _ => ExportMessage::Metrics(data),
                };
                u64::from(tx.try_send(message).is_err())
            }
        };
        rolly::add_dropped_total(dropped);
    }

    // Only the built-in collector can assert that every submission contains
    // all cumulative series, so never replace caller-supplied metrics.
    pub(crate) fn send_metrics_snapshot(&self, data: Vec<u8>) {
        match &self.transport {
            Transport::Http(_, shared) if shared.enabled[METRICS] => {
                shared.snapshots.replace(data, &shared.wake);
            }
            _ => {}
        }
    }

    /// Wait for pending uploads to finish attempting delivery.
    /// Failures and partial rejections are reported to stderr. A flush whose
    /// caller stops waiting before the exporter gets to it is skipped.
    /// Waits for control queue capacity if other requests are pending.
    pub async fn flush(&self) {
        self.control(false).await;
    }

    /// Signal the exporter to stop after attempting delivery of queued data.
    pub async fn shutdown(&self) {
        self.control(true).await;
    }

    async fn control(&self, shutdown: bool) {
        let (done, rx) = oneshot::channel();
        let sent = match &self.transport {
            Transport::Http(tx, _) => tx
                .send(if shutdown {
                    Command::Shutdown(done)
                } else {
                    Command::Flush(done)
                })
                .await
                .is_ok(),
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(tx) => tx
                .send(if shutdown {
                    ExportMessage::Shutdown(done)
                } else {
                    ExportMessage::Flush(done)
                })
                .await
                .is_ok(),
        };
        if sent {
            let _ = rx.await;
        }
    }
}

impl rolly::TelemetrySink for Exporter {
    fn send_traces(&self, data: Vec<u8>) {
        self.send_traces(data);
    }
    fn send_logs(&self, data: Vec<u8>) {
        self.send_logs(data);
    }
    fn send_metrics(&self, data: Vec<u8>) {
        self.send_metrics(data);
    }
}

// ── Error types ─────────────────────────────────────────────────────────

/// Errors that can occur when starting the exporter.
#[derive(Debug)]
#[non_exhaustive]
pub enum StartError {
    /// The HTTP client could not be built (e.g. TLS misconfiguration).
    HttpClient(reqwest::Error),
    /// No tokio runtime is active. Call from within a `#[tokio::main]`
    /// or `tokio::runtime::Runtime` context.
    NoRuntime,
    /// A configuration value is invalid (e.g. a zero interval).
    InvalidConfig(&'static str),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HttpClient(e) => write!(f, "failed to build HTTP client: {}", e),
            Self::NoRuntime => write!(f, "no tokio runtime active"),
            Self::InvalidConfig(msg) => write!(f, "invalid exporter config: {}", msg),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::HttpClient(e) => Some(e),
            Self::NoRuntime | Self::InvalidConfig(_) => None,
        }
    }
}

// ── Exporter background loop ────────────────────────────────────────────

impl Shared {
    /// Queue a payload; returns how many payloads were dropped.
    fn push(&self, signal: usize, data: Vec<u8>) -> u64 {
        if !self.enabled[signal] {
            return 0;
        }
        let dropped = self.buffer.push(signal, data, &self.wake);
        if dropped > 0 {
            self.full.store(true, Ordering::Relaxed);
        }
        dropped
    }

    fn take_snapshot(self: &Arc<Self>) -> Option<(Bytes, SnapshotHold)> {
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
        if data.len() > self.limit {
            if !self.warned_oversized.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "rolly-tokio: dropping a {}-byte metrics snapshot over the {}-byte limit; \
                     raise ExporterLimits::max_metrics_snapshot_bytes",
                    data.len(),
                    self.limit
                );
            }
            rolly::increment_dropped_total();
            return;
        }
        // Convert outside the lock; the worker takes it on every loop pass.
        let data = Bytes::from(data.into_boxed_slice());
        let mut state = lock(&self.state);
        if state.closed {
            rolly::increment_dropped_total();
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

struct Worker {
    uploader: Uploader,
    concurrency: usize,
    shared: Arc<Shared>,
    jobs: JoinSet<Report>,
    next_signal: usize,
    /// Signals whose partial batches the timer marked for sending.
    ready: [bool; 3],
    spool: Option<Arc<Spooler>>,
    /// Per signal: the job replaying its spooled data, if one is running.
    /// Replay jobs do not count against `concurrency`.
    replays: [Option<Id>; 3],
    /// Per signal: the most body bytes one replay request merges. Halved
    /// each time the endpoint rejects a merged request as invalid or too
    /// large; reset once the signal's spool is empty.
    replay_limits: [usize; 3],
    /// Per signal: set while its endpoint looks unavailable. New batches are
    /// then spooled without trying it, and replay waits for the probe time.
    probes: [Option<Probe>; 3],
    warned_full: bool,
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
        rolly::add_dropped_total(self.shared.buffer.discard() + u64::from(pending.is_some()));
    }
}

/// Sends request bodies to the configured endpoints.
#[derive(Clone)]
struct Uploader {
    client: reqwest::Client,
    urls: Arc<[Option<String>; 3]>,
    timeout: Duration,
}

impl Uploader {
    async fn upload(&self, url: &str, body: Bytes) -> (Outcome, Duration) {
        delivery::upload(&self.client, url, body, self.timeout).await
    }
}

#[derive(Clone, Copy)]
struct Probe {
    at: Instant,
    delay: Duration,
}

/// What a finished job learned about the endpoint of `signal`.
struct Report {
    signal: usize,
    collector: Collector,
}

enum Collector {
    Unknown,
    /// It took the data or refused it for good.
    Answered,
    /// It rejected a merged replay as invalid or too large: merge at most
    /// this many bytes from now on.
    SplitReplay(usize),
    /// It looked unavailable, and asked to wait at least this long.
    Unavailable(Duration),
}

/// Replay merges consecutive spooled batches of one signal into requests of
/// up to this size.
const REPLAY_BYTES: usize = 1024 * 1024;
const PROBE_MIN: Duration = Duration::from_secs(1);
const PROBE_MAX: Duration = Duration::from_secs(30);
/// Longest server-requested wait honored before probing again.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(60 * 60);

impl Worker {
    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Command>,
        flush_interval: Duration,
        disk: Option<SpoolConfig>,
    ) {
        if let Some(config) = disk {
            self.spool = Spooler::open(config, self.uploader.timeout).await;
        }
        let shared = self.shared.clone();
        let mut interval = tokio::time::interval(flush_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        loop {
            self.warn_if_full();
            self.dispatch(None, &mut true);
            let probe_at = self.start_replays();
            tokio::select! {
                command = rx.recv() => {
                    // A flush whose caller stopped waiting, e.g. after a
                    // timeout, needs no drain. Draining for each would leave
                    // later commands queued behind a stalled collector.
                    if matches!(&command, Some(Command::Flush(done)) if done.is_closed()) {
                        continue;
                    }
                    let flush = matches!(command, Some(Command::Flush(_)));
                    self.drain(!flush).await;
                    if let Some(Command::Flush(done) | Command::Shutdown(done)) = command {
                        let _ = done.send(());
                    }
                    if !flush {
                        break;
                    }
                }
                _ = shared.wake.notified() => {}
                _ = interval.tick() => {
                    self.ready = std::array::from_fn(|s| shared.buffer.queued_len(s) > 0);
                }
                _ = tokio::time::sleep_until(probe_at.unwrap_or_else(Instant::now)), if probe_at.is_some() => {}
                Some(result) = self.jobs.join_next_with_id(), if !self.jobs.is_empty() => {
                    self.finished(result);
                }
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
        self.warn_if_full();
        if shutdown {
            // Release the spool directory before acknowledging shutdown.
            self.spool = None;
        }
    }

    fn finished(&mut self, result: Result<(Id, Report), JoinError>) {
        let (id, report) = result.unwrap_or_else(|error| {
            eprintln!("rolly-tokio: export task failed: {error}");
            let report = Report {
                signal: TRACES,
                collector: Collector::Unknown,
            };
            (error.id(), report)
        });
        let replayed = self.replays.iter().position(|job| *job == Some(id));
        if let Some(signal) = replayed {
            self.replays[signal] = None;
        }
        let probe = &mut self.probes[report.signal];
        match report.collector {
            Collector::Answered => *probe = None,
            Collector::SplitReplay(limit) => {
                self.replay_limits[report.signal] = limit;
                *probe = None;
            }
            Collector::Unavailable(retry_after) => {
                let now = Instant::now();
                let retry_at = now + retry_after.min(RETRY_AFTER_MAX);
                *probe = Some(match *probe {
                    // Uploads that failed in the same outage do not back off further.
                    Some(current) if replayed.is_none() => Probe {
                        at: current.at.max(retry_at),
                        ..current
                    },
                    // Start probing, or a probe failed: wait longer.
                    current => {
                        let delay = current.map_or(PROBE_MIN, |p| (p.delay * 2).min(PROBE_MAX));
                        Probe {
                            at: (now + delay).max(retry_at),
                            delay,
                        }
                    }
                });
            }
            Collector::Unknown => {}
        }
        // Without spooled data there is nothing to probe with or split.
        for signal in 0..SIGNALS.len() {
            if !self
                .spool
                .as_ref()
                .is_some_and(|spool| spool.has_data(signal))
            {
                self.probes[signal] = None;
                self.replay_limits[signal] = REPLAY_BYTES;
            }
        }
    }

    fn warn_if_full(&mut self) {
        if !self.warned_full && self.shared.full.load(Ordering::Relaxed) {
            self.warned_full = true;
            eprintln!(
                "rolly-tokio: export buffer full; dropping the oldest queued telemetry \
                 (counted by telemetry_dropped_total)"
            );
        }
    }

    fn dispatch(&mut self, barrier: Option<u64>, take_snapshot: &mut bool) {
        let replays = self.replays.iter().flatten().count();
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
        let spool = self.spool.clone().filter(|_| signal != SNAPSHOT);

        if let Some(spool) = spool.clone().filter(|_| self.probes[endpoint].is_some()) {
            // The endpoint looks unavailable: spool without trying it.
            self.jobs.spawn(async move {
                let _reservation = reservation;
                spool.append(signal, body, payloads, Spill::HeldBack).await;
                Report {
                    signal,
                    collector: Collector::Unknown,
                }
            });
            return true;
        }

        let uploader = self.uploader.clone();
        self.jobs.spawn(async move {
            // Budgets are released when the job ends, even on panic.
            let _held: (Option<Reservation>, Option<SnapshotHold>) = (reservation, snapshot);
            let url = uploader.urls[endpoint].as_deref().unwrap();
            let (outcome, retry_after) = uploader.upload(url, body.clone()).await;
            let kept = match spool {
                Some(spool) if outcome.spillable() => {
                    spool
                        .append(signal, body, payloads, Spill::UploadFailed)
                        .await
                }
                _ => false,
            };
            if outcome != Outcome::Delivered {
                let kept = if kept { "; kept on disk" } else { "" };
                // Do not feed exporter diagnostics back through the tracing layer,
                // or print request URLs or untrusted collector messages.
                eprintln!("rolly-tokio: {} export: {outcome}{kept}", SIGNALS[endpoint]);
            }
            let collector = if outcome.settled() {
                Collector::Answered
            } else if outcome.spillable() {
                Collector::Unavailable(retry_after)
            } else {
                // Not retried and not spooled, per the delivery rules.
                Collector::Unknown
            };
            Report {
                signal: endpoint,
                collector,
            }
        });
        true
    }

    /// Start replaying spooled data of each signal where it is due: right
    /// away while its endpoint is up, at the probe time while it looks
    /// unavailable. Returns the earliest probe time still ahead.
    fn start_replays(&mut self) -> Option<Instant> {
        let spool = self.spool.clone()?;
        let now = Instant::now();
        let mut next_probe: Option<Instant> = None;
        for signal in 0..SIGNALS.len() {
            // Data of signals this exporter does not send stays on disk.
            if self.replays[signal].is_some()
                || self.uploader.urls[signal].is_none()
                || !spool.has_data(signal)
            {
                continue;
            }
            match self.probes[signal] {
                Some(probe) if now < probe.at => {
                    next_probe = Some(next_probe.map_or(probe.at, |at| at.min(probe.at)));
                }
                _ => {
                    let job = replay(
                        spool.clone(),
                        self.uploader.clone(),
                        signal,
                        self.replay_limits[signal],
                    );
                    self.replays[signal] = Some(self.jobs.spawn(job).id());
                }
            }
        }
        next_probe
    }
}

/// Replay the oldest records of one signal, merged up to `max_bytes`. A
/// merged request rejected as invalid or too large is retried in halves, so
/// only a batch rejected on its own is deleted.
async fn replay(
    spool: Arc<Spooler>,
    uploader: Uploader,
    signal: usize,
    max_bytes: usize,
) -> Report {
    let mut report = Report {
        signal,
        collector: Collector::Unknown,
    };
    let (Some(url), Some(mut chunk)) = (
        uploader.urls[signal].as_deref(),
        spool.read(signal, max_bytes).await,
    ) else {
        return report;
    };
    let len = chunk.body.len();
    let body = Bytes::from(std::mem::take(&mut chunk.body));
    let (outcome, retry_after) = uploader.upload(url, body).await;
    let split = chunk.records > 1 && outcome.rejected_request();
    let settled = !split && outcome.settled();
    if outcome != Outcome::Delivered {
        let kept = if split {
            "; retrying in smaller requests"
        } else if settled {
            ""
        } else {
            "; kept on disk"
        };
        eprintln!(
            "rolly-tokio: {} export from disk: {outcome}{kept}",
            SIGNALS[signal]
        );
    }
    report.collector = if split {
        Collector::SplitReplay(len / 2)
    } else if settled {
        spool.consume(chunk).await;
        Collector::Answered
    } else {
        Collector::Unavailable(retry_after)
    };
    report
}

#[cfg(test)]
mod tests;
