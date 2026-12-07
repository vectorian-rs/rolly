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
use crate::spooler::{AppendOutcome, Spooler};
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
            replay_one_at_a_time: [false; 3],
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
    /// Stop merging for a signal after its endpoint rejects a merged chunk.
    replay_one_at_a_time: [bool; 3],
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
    /// A merged replay was rejected; keep its records and send them individually.
    SplitReplay,
    /// It looked unavailable, and asked to wait at least this long.
    Unavailable(Duration),
}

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
            Collector::SplitReplay => {
                self.replay_one_at_a_time[report.signal] = true;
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
        // Without spooled data there is nothing to probe with.
        for (signal, probe) in self.probes.iter_mut().enumerate() {
            if !self
                .spool
                .as_ref()
                .is_some_and(|spool| spool.has_data(signal))
            {
                *probe = None;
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
                spool.append(signal, body, payloads).await;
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
                    spool.append(signal, body, payloads).await == AppendOutcome::Stored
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
                        self.replay_one_at_a_time[signal],
                    );
                    self.replays[signal] = Some(self.jobs.spawn(job).id());
                }
            }
        }
        next_probe
    }
}

/// Replay the oldest records of one signal. A merged request rejected as
/// invalid or too large must be split before dropping any of its records.
async fn replay(
    spool: Arc<Spooler>,
    uploader: Uploader,
    signal: usize,
    one_at_a_time: bool,
) -> Report {
    let mut report = Report {
        signal,
        collector: Collector::Unknown,
    };
    let (Some(url), Some(mut chunk)) = (
        uploader.urls[signal].as_deref(),
        spool.read(signal, one_at_a_time).await,
    ) else {
        return report;
    };
    let body = Bytes::from(std::mem::take(&mut chunk.body));
    let (outcome, retry_after) = uploader.upload(url, body).await;
    let split = chunk.record_count() > 1 && outcome.rejected_request();
    let settled = !split && outcome.settled();
    if outcome != Outcome::Delivered {
        let kept = if split {
            "; replaying original batches individually"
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
        Collector::SplitReplay
    } else if settled {
        spool.consume(chunk).await;
        Collector::Answered
    } else {
        Collector::Unavailable(retry_after)
    };
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_counter_is_callable() {
        let _count = rolly::telemetry_dropped_total();
    }

    #[tokio::test]
    async fn drop_counter_increments_on_channel_full() {
        let before = rolly::telemetry_dropped_total();
        // Capacity 2: fill channel, then the 3rd send should drop
        let (exporter, _rx) = Exporter::start_test_with_capacity(2, BackpressureStrategy::Drop);
        exporter.send_traces(vec![0x0A]);
        exporter.send_traces(vec![0x0A]);
        // Channel is full now
        exporter.send_traces(vec![0x0A]);
        let delta = rolly::telemetry_dropped_total() - before;
        assert!(delta >= 1, "expected at least 1 drop, got {}", delta);
    }

    #[tokio::test]
    async fn drop_counter_increments_for_logs_and_traces() {
        let before = rolly::telemetry_dropped_total();
        let (exporter, _rx) = Exporter::start_test_with_capacity(1, BackpressureStrategy::Drop);
        exporter.send_traces(vec![0x0A]); // fills the channel
        exporter.send_traces(vec![0x0A]); // dropped
        exporter.send_logs(vec![0x0A]); // dropped
        let delta = rolly::telemetry_dropped_total() - before;
        assert!(delta >= 2, "expected at least 2 drops, got {}", delta);
    }

    fn test_config(traces_url: Option<String>, logs_url: Option<String>) -> ExporterConfig {
        ExporterConfig {
            traces_url,
            logs_url,
            metrics_url: None,
            batch_size: 512,
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        }
    }

    #[tokio::test]
    async fn exporter_queues_and_flushes_without_panic() {
        let config = test_config(
            Some("http://127.0.0.1:1/v1/traces".to_string()),
            Some("http://127.0.0.1:1/v1/logs".to_string()),
        );
        let exporter = Exporter::start(config).unwrap();

        exporter.send_traces(vec![0x0A, 0x00]);
        exporter.send_logs(vec![0x0A, 0x00]);

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_flush_completes() {
        let config = test_config(
            Some("http://127.0.0.1:1/v1/traces".to_string()),
            Some("http://127.0.0.1:1/v1/logs".to_string()),
        );
        let exporter = Exporter::start(config).unwrap();

        tokio::time::timeout(Duration::from_secs(5), exporter.flush())
            .await
            .expect("flush should complete within timeout");

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn stalled_collector_keeps_the_newest_payloads_within_budget() {
        use crate::test_http::{accept_request, OK};
        use tokio::io::AsyncWriteExt;
        use tokio::time::timeout;

        const COST: usize = 4 + PAYLOAD_OVERHEAD;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let exporter = Exporter::start_with_limits(
            ExporterConfig {
                metrics_url: Some(format!("{base}/v1/metrics")),
                traces_url: Some(format!("{base}/v1/traces")),
                logs_url: Some(format!("{base}/v1/logs")),
                batch_size: 1,
                flush_interval: Duration::from_secs(60),
                max_concurrent_exports: 2,
                ..ExporterConfig::default()
            },
            ExporterLimits {
                max_buffered_bytes: 6 * COST,
                max_metrics_snapshot_bytes: 4,
                export_timeout: Duration::from_secs(10),
                disk: None,
            },
        )
        .unwrap();
        let Transport::Http(_, shared) = &exporter.transport else {
            unreachable!()
        };

        // Occupy both upload slots with a stalled snapshot and trace upload.
        exporter.send_metrics_snapshot(vec![1; 4]);
        let (mut metrics, request) = accept_request(&listener).await;
        assert_eq!(request, ("/v1/metrics".into(), vec![1; 4]));
        exporter.send_traces(vec![11; 4]);
        let (mut traces, request) = accept_request(&listener).await;
        assert_eq!(request, ("/v1/traces".into(), vec![11; 4]));

        // Five logs fit beside the trace upload; the oldest four are dropped.
        let before = rolly::telemetry_dropped_total();
        for n in 12..=20 {
            exporter.send_logs(vec![n; 4]);
            exporter.send_metrics_snapshot(vec![n; 4]);
        }
        exporter.send_metrics_snapshot(vec![21; 5]); // cannot displace the valid snapshot
        assert_eq!(shared.buffer.usage(), (5 * COST, COST));
        assert!(rolly::telemetry_dropped_total() - before >= 5);
        assert_eq!(
            lock(&shared.snapshots.state).pending.as_deref(),
            Some(&[20; 4][..])
        );

        // Once the trace upload ends, the newest logs follow in order.
        traces.write_all(OK).await.unwrap();
        for n in 16..=20 {
            let (mut log, request) = accept_request(&listener).await;
            assert_eq!(request, ("/v1/logs".into(), vec![n; 4]));
            log.write_all(OK).await.unwrap();
        }
        // Metrics never start a second upload while the first is stalled.
        metrics.write_all(OK).await.unwrap();
        let (mut newest, request) = accept_request(&listener).await;
        assert_eq!(request, ("/v1/metrics".into(), vec![20; 4]));
        newest.write_all(OK).await.unwrap();
        timeout(Duration::from_secs(2), exporter.shutdown())
            .await
            .unwrap();
        assert_eq!(shared.buffer.usage(), (0, 0));
    }

    #[tokio::test]
    async fn a_panicking_snapshot_upload_releases_the_slot() {
        let shared = Arc::new(Shared {
            enabled: [true; 3],
            buffer: Arc::new(Buffer::new(1024, 1)),
            snapshots: SnapshotSlot {
                limit: 16,
                state: Mutex::default(),
                warned_oversized: AtomicBool::new(false),
            },
            wake: Notify::new(),
            full: AtomicBool::new(false),
        });
        shared.snapshots.replace(vec![1], &shared.wake);
        let (_, hold) = shared.take_snapshot().unwrap();
        shared.snapshots.replace(vec![2], &shared.wake);
        assert!(
            shared.take_snapshot().is_none(),
            "one snapshot upload at a time"
        );
        let result = tokio::spawn(async move {
            let _hold = hold;
            panic!("upload panicked");
        })
        .await;
        assert!(result.is_err());
        let (body, _) = shared.take_snapshot().unwrap();
        assert_eq!(body, Bytes::from_static(&[2]));
    }

    /// libtest captures test output, so this runs again as a child process
    /// with `--nocapture`: only there do producers reach the real stderr,
    /// whose lock the test holds.
    #[test]
    fn a_full_buffer_never_blocks_producers_on_stderr() {
        const CHILD: &str = "ROLLY_TOKIO_STDERR_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "exporter::tests::a_full_buffer_never_blocks_producers_on_stderr",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _context = runtime.enter();
        let exporter = Exporter::start_with_limits(
            test_config(Some("http://127.0.0.1:1/v1/traces".to_string()), None),
            ExporterLimits {
                max_buffered_bytes: 2 * (4 + PAYLOAD_OVERHEAD),
                ..ExporterLimits::default()
            },
        )
        .unwrap();
        // Nothing polls the runtime, so the worker never runs here.
        let stderr = std::io::stderr().lock();
        let producer = std::thread::spawn(move || {
            for n in 0..3 {
                exporter.send_traces(vec![n; 4]); // the third one overflows
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !producer.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let finished = producer.is_finished();
        drop(stderr);
        assert!(finished, "a producer blocked on stderr");
    }

    #[test]
    fn sends_after_the_worker_is_gone_are_refused_and_counted() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let exporter = runtime.block_on(async {
            Exporter::start(test_config(
                Some("http://127.0.0.1:1/v1/traces".to_string()),
                None,
            ))
            .unwrap()
        });
        let Transport::Http(_, shared) = &exporter.transport else {
            unreachable!()
        };
        exporter.send_traces(vec![1; 4]);
        exporter.send_traces(vec![2; 4]);
        let before = rolly::telemetry_dropped_total();
        // The worker ends with its runtime, without a shutdown.
        drop(runtime);
        exporter.send_traces(vec![3; 4]);
        assert_eq!(shared.buffer.usage(), (0, 0));
        assert!(rolly::telemetry_dropped_total() - before >= 3);
    }

    #[tokio::test]
    async fn flushes_whose_callers_gave_up_are_skipped() {
        use crate::test_http::{accept_request, OK};
        use tokio::io::AsyncWriteExt;
        use tokio::time::timeout;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
        let exporter = Exporter::start(test_config(Some(url), None)).unwrap();

        // A flush gives up while its upload stalls.
        exporter.send_traces(vec![1; 4]);
        assert!(timeout(Duration::from_millis(100), exporter.flush())
            .await
            .is_err());
        let (mut stalled, request) = accept_request(&listener).await;
        assert_eq!(request, ("/v1/traces".into(), vec![1; 4]));

        // Start more flushes than the queue can hold while the worker is
        // stalled. Poll each once and cancel it, as a timeout would.
        use std::{
            future::{poll_fn, Future},
            task::Poll,
        };
        exporter.send_traces(vec![2; 4]);
        let Transport::Http(tx, _) = &exporter.transport else {
            unreachable!()
        };
        for n in 1..=CONTROL_CAPACITY + 4 {
            {
                let mut flush = std::pin::pin!(exporter.flush());
                poll_fn(|cx| {
                    assert!(flush.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert_eq!(tx.capacity(), CONTROL_CAPACITY.saturating_sub(n));
        }
        // Draining for any of the abandoned commands would send the new payload.
        stalled.write_all(OK).await.unwrap();
        assert!(
            timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "a flush nobody waits for started a drain"
        );

        // A flush that waits still gets its drain.
        let flush = tokio::spawn({
            let exporter = exporter.clone();
            async move { exporter.flush().await }
        });
        let (mut upload, request) = accept_request(&listener).await;
        assert_eq!(request, ("/v1/traces".into(), vec![2; 4]));
        upload.write_all(OK).await.unwrap();
        timeout(Duration::from_secs(2), flush)
            .await
            .unwrap()
            .unwrap();
        exporter.shutdown().await;
    }

    fn spooling_exporter(base: &str, dir: &std::path::Path) -> (ExporterConfig, ExporterLimits) {
        (
            ExporterConfig {
                traces_url: Some(format!("{base}/v1/traces")),
                batch_size: 1,
                flush_interval: Duration::from_secs(60),
                ..ExporterConfig::default()
            },
            ExporterLimits {
                export_timeout: Duration::from_millis(300),
                disk: Some(SpoolConfig::new(dir.to_path_buf())),
                ..ExporterLimits::default()
            },
        )
    }

    fn spool_is_empty(dir: &std::path::Path) -> bool {
        let spool = rolly::spool::Spool::open(SpoolConfig::new(dir.to_path_buf())).unwrap();
        !(0..SIGNALS.len()).any(|signal| spool.has_data(signal))
    }

    #[tokio::test]
    async fn an_unavailable_collector_spools_then_replays_in_order() {
        use crate::test_http::{collector, TempDir};
        use std::sync::atomic::Ordering;
        use tokio::time::timeout;

        let dir = TempDir::new("replay");
        let mut collector = collector("503 Service Unavailable").await;
        let (config, limits) = spooling_exporter(&collector.base, &dir.0);
        let exporter = Exporter::start_with_limits(config, limits).unwrap();

        exporter.send_traces(vec![1; 4]);
        exporter.flush().await;
        let attempts = collector.attempts.load(Ordering::SeqCst);
        assert!(attempts >= 1);
        // The collector looks down: the next batch goes to disk untried.
        exporter.send_traces(vec![2; 4]);
        exporter.flush().await;
        assert_eq!(collector.attempts.load(Ordering::SeqCst), attempts);

        // A probe about a second later fails and keeps the data...
        timeout(Duration::from_secs(5), async {
            while collector.attempts.load(Ordering::SeqCst) == attempts {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        // ...and the next one replays both batches, oldest first, as one request.
        collector.up.store(true, Ordering::SeqCst);
        let request = timeout(Duration::from_secs(10), collector.delivered.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request, ("/v1/traces".into(), [[1; 4], [2; 4]].concat()));
        exporter.shutdown().await;
        assert!(spool_is_empty(&dir.0));
    }

    #[tokio::test]
    async fn oversized_degraded_batches_count_each_payload_once() {
        use crate::test_http::{collector, TempDir};

        // Isolate this assertion from other tests updating the global counter.
        const CHILD: &str = "ROLLY_TOKIO_SPOOL_DROP_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "exporter::tests::oversized_degraded_batches_count_each_payload_once",
                    "--exact",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let dir = TempDir::new("oversized-degraded");
        let collector = collector("503 Service Unavailable").await;
        let (mut config, mut limits) = spooling_exporter(&collector.base, &dir.0);
        config.batch_size = 2;
        limits.disk.as_mut().unwrap().max_bytes = 32;
        let exporter = Exporter::start_with_limits(config, limits).unwrap();

        // Establish an outage with a small batch that fits on disk.
        exporter.send_traces(vec![1; 4]);
        exporter.flush().await;
        let attempts = collector.attempts.load(Ordering::SeqCst);
        assert!(attempts > 0);
        let before = rolly::telemetry_dropped_total();

        // These form one batch too large to spool and are not sent over HTTP.
        exporter.send_traces(vec![2; 32]);
        exporter.send_traces(vec![3; 32]);
        exporter.flush().await;
        assert_eq!(collector.attempts.load(Ordering::SeqCst), attempts);
        assert_eq!(rolly::telemetry_dropped_total() - before, 2);
        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn spooled_batches_survive_an_exporter_restart() {
        use crate::test_http::{collector, TempDir};
        use std::sync::atomic::Ordering;
        use tokio::time::timeout;

        let dir = TempDir::new("restart");
        let mut collector = collector("503 Service Unavailable").await;
        let (config, limits) = spooling_exporter(&collector.base, &dir.0);
        let exporter = Exporter::start_with_limits(config.clone(), limits.clone()).unwrap();
        exporter.send_traces(vec![7; 4]);
        exporter.shutdown().await;
        assert!(!spool_is_empty(&dir.0));

        collector.up.store(true, Ordering::SeqCst);
        let exporter = Exporter::start_with_limits(config, limits).unwrap();
        let request = timeout(Duration::from_secs(5), collector.delivered.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request, ("/v1/traces".into(), vec![7; 4]));
        exporter.shutdown().await;
        assert!(spool_is_empty(&dir.0));
    }

    #[tokio::test]
    async fn rejected_batches_and_snapshots_are_never_spooled() {
        use crate::test_http::{collector, TempDir};
        use std::sync::atomic::Ordering;

        let dir = TempDir::new("rejected");
        let rejecting = collector("400 Bad Request").await;
        let unavailable = collector("503 Service Unavailable").await;
        let (mut config, limits) = spooling_exporter(&rejecting.base, &dir.0);
        config.metrics_url = Some(format!("{}/v1/metrics", unavailable.base));
        let exporter = Exporter::start_with_limits(config, limits).unwrap();
        exporter.send_traces(vec![1; 4]);
        exporter.send_metrics_snapshot(vec![2; 4]);
        exporter.shutdown().await;
        assert_eq!(rejecting.attempts.load(Ordering::SeqCst), 1);
        assert!(unavailable.attempts.load(Ordering::SeqCst) >= 1);
        assert!(spool_is_empty(&dir.0));
    }

    #[tokio::test]
    async fn replay_keeps_spooled_data_the_collector_did_not_take() {
        use crate::test_http::{collector, TempDir};
        use std::sync::atomic::Ordering;

        let dir = TempDir::new("kept");
        let unavailable = collector("503 Service Unavailable").await;
        let (config, limits) = spooling_exporter(&unavailable.base, &dir.0);
        let exporter = Exporter::start_with_limits(config, limits).unwrap();
        exporter.send_traces(vec![1; 4]);
        exporter.shutdown().await;
        assert!(!spool_is_empty(&dir.0));

        // Authentication failures say nothing about the data: keep it.
        let unauthorized = collector("401 Unauthorized").await;
        let (config, limits) = spooling_exporter(&unauthorized.base, &dir.0);
        let exporter = Exporter::start_with_limits(config, limits).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while unauthorized.attempts.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        exporter.shutdown().await;
        assert_eq!(unauthorized.attempts.load(Ordering::SeqCst), 1);
        assert!(!spool_is_empty(&dir.0));
    }

    #[tokio::test]
    async fn rejected_merged_replay_falls_back_to_original_batches() {
        use crate::test_http::{accept_request, TempDir, OK};
        use tokio::io::AsyncWriteExt;

        const TOO_LARGE: &[u8] =
            b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        const INVALID: &[u8] =
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        for (combined_reply, first_reply) in [(TOO_LARGE, OK), (INVALID, INVALID)] {
            let dir = TempDir::new("split-replay");
            let mut spool = rolly::spool::Spool::open(SpoolConfig::new(dir.0.clone())).unwrap();
            spool.append(TRACES, &[1; 4], 1).unwrap();
            spool.append(TRACES, &[2; 4], 1).unwrap();
            drop(spool);

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (config, limits) = spooling_exporter(&base, &dir.0);
            let exporter = Exporter::start_with_limits(config, limits).unwrap();

            for (expected, reply) in [
                ([[1; 4], [2; 4]].concat(), combined_reply),
                (vec![1; 4], first_reply),
                (vec![2; 4], OK),
            ] {
                let (mut socket, (path, body)) = accept_request(&listener).await;
                assert_eq!(path, "/v1/traces");
                assert_eq!(body, expected);
                socket.write_all(reply).await.unwrap();
            }
            exporter.shutdown().await;
            assert!(spool_is_empty(&dir.0));
        }
    }

    #[tokio::test]
    async fn an_unavailable_endpoint_does_not_hold_back_other_signals() {
        use crate::test_http::{collector, TempDir};
        use std::sync::atomic::Ordering;

        let dir = TempDir::new("per_signal");
        let traces = collector("503 Service Unavailable").await;
        let mut logs = collector("503 Service Unavailable").await;
        logs.up.store(true, Ordering::SeqCst);
        let (mut config, limits) = spooling_exporter(&traces.base, &dir.0);
        config.logs_url = Some(format!("{}/v1/logs", logs.base));
        let exporter = Exporter::start_with_limits(config, limits).unwrap();

        exporter.send_traces(vec![1; 4]);
        exporter.flush().await;
        let trace_attempts = traces.attempts.load(Ordering::SeqCst);
        // Traces now go to disk untried; logs are still sent.
        exporter.send_traces(vec![2; 4]);
        exporter.send_logs(vec![3; 4]);
        exporter.flush().await;
        assert_eq!(traces.attempts.load(Ordering::SeqCst), trace_attempts);
        assert_eq!(
            logs.delivered.try_recv().unwrap(),
            ("/v1/logs".into(), vec![3; 4])
        );
        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_sends_to_correct_url_paths() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (path_tx, mut path_rx) = mpsc::channel::<String>(16);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let path_tx = path_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let path = request
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    let _ = path_tx.send(path).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let config = test_config(
            Some(format!("http://{}/v1/traces", addr)),
            Some(format!("http://{}/v1/logs", addr)),
        );
        let exporter = Exporter::start(config).unwrap();

        exporter.send_traces(vec![0x0A, 0x00]);
        exporter.send_logs(vec![0x0A, 0x00]);
        exporter.flush().await;

        let mut paths = Vec::new();
        while let Ok(Some(path)) =
            tokio::time::timeout(Duration::from_secs(5), path_rx.recv()).await
        {
            paths.push(path);
            if paths.len() >= 2 {
                break;
            }
        }

        assert!(
            paths.contains(&"/v1/traces".to_string()),
            "missing /v1/traces, got {:?}",
            paths
        );
        assert!(
            paths.contains(&"/v1/logs".to_string()),
            "missing /v1/logs, got {:?}",
            paths
        );

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_skips_logs_when_no_logs_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (path_tx, mut path_rx) = mpsc::channel::<String>(16);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let path_tx = path_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let path = request
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    let _ = path_tx.send(path).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        // Only traces_url set, logs_url is None
        let config = test_config(Some(format!("http://{}/v1/traces", addr)), None);
        let exporter = Exporter::start(config).unwrap();

        exporter.send_traces(vec![0x0A, 0x00]);
        exporter.send_logs(vec![0x0A, 0x00]); // should be silently dropped
        exporter.flush().await;

        let mut paths = Vec::new();
        while let Ok(Some(path)) =
            tokio::time::timeout(Duration::from_millis(500), path_rx.recv()).await
        {
            paths.push(path);
        }

        assert!(
            paths.contains(&"/v1/traces".to_string()),
            "expected /v1/traces, got {:?}",
            paths
        );
        assert!(
            !paths.contains(&"/v1/logs".to_string()),
            "should NOT have received /v1/logs, got {:?}",
            paths
        );

        exporter.shutdown().await;
    }

    #[test]
    fn exporter_config_with_batch_settings() {
        let config = ExporterConfig {
            traces_url: None,
            logs_url: None,
            metrics_url: None,
            batch_size: 100,
            flush_interval: Duration::from_millis(500),
            max_concurrent_exports: 2,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        assert_eq!(config.batch_size, 100);
        assert_eq!(config.flush_interval, Duration::from_millis(500));
        assert_eq!(config.max_concurrent_exports, 2);
    }

    #[tokio::test]
    async fn exporter_batches_traces_up_to_batch_size() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (body_tx, mut body_rx) = mpsc::channel::<Vec<u8>>(16);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let body_tx = body_tx.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    buf.truncate(n);
                    // Extract body after \r\n\r\n
                    let request = &buf[..n];
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let body = request[pos + 4..].to_vec();
                        let _ = body_tx.send(body).await;
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let config = ExporterConfig {
            traces_url: Some(format!("http://{}/v1/traces", addr)),
            logs_url: None,
            metrics_url: None,
            batch_size: 3,
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        let exporter = Exporter::start(config).unwrap();

        // Send exactly batch_size items
        let payload = vec![0x0A, 0x00]; // minimal protobuf
        exporter.send_traces(payload.clone());
        exporter.send_traces(payload.clone());
        exporter.send_traces(payload.clone());
        exporter.flush().await;

        // Should receive exactly 1 HTTP POST containing all 3 concatenated
        let body = tokio::time::timeout(Duration::from_secs(5), body_rx.recv())
            .await
            .expect("timeout waiting for POST")
            .expect("channel closed");

        // 3 * 2 bytes = 6 bytes total (concatenated payloads)
        assert_eq!(body.len(), 6);

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_flushes_on_interval() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let done_tx = done_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = done_tx.send(()).await;
                });
            }
        });

        let config = ExporterConfig {
            traces_url: Some(format!("http://{}/v1/traces", addr)),
            logs_url: None,
            metrics_url: None,
            batch_size: 100, // large batch size — won't trigger batch flush
            flush_interval: Duration::from_millis(200), // short interval
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        let exporter = Exporter::start(config).unwrap();

        // Send 1 item — won't reach batch_size, must flush on interval
        exporter.send_traces(vec![0x0A, 0x00]);

        // Should arrive within ~500ms (interval + processing)
        let result = tokio::time::timeout(Duration::from_millis(1000), done_rx.recv()).await;
        assert!(result.is_ok(), "data should arrive via interval flush");

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_explicit_flush_drains_batch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let done_tx = done_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = done_tx.send(()).await;
                });
            }
        });

        let config = ExporterConfig {
            traces_url: Some(format!("http://{}/v1/traces", addr)),
            logs_url: None,
            metrics_url: None,
            batch_size: 100, // large — won't trigger automatically
            flush_interval: Duration::from_secs(60), // long — won't trigger on time
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        let exporter = Exporter::start(config).unwrap();

        exporter.send_traces(vec![0x0A, 0x00]);
        exporter.flush().await;

        // Should have been sent by now
        let result = tokio::time::timeout(Duration::from_millis(500), done_rx.recv()).await;
        assert!(result.is_ok(), "flush should drain pending batch");

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_shutdown_drains_remaining_batch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let done_tx = done_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = done_tx.send(()).await;
                });
            }
        });

        let config = ExporterConfig {
            traces_url: Some(format!("http://{}/v1/traces", addr)),
            logs_url: None,
            metrics_url: None,
            batch_size: 100,
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        let exporter = Exporter::start(config).unwrap();

        exporter.send_traces(vec![0x0A, 0x00]);
        exporter.shutdown().await;

        // Shutdown should have drained the batch
        let result = tokio::time::timeout(Duration::from_millis(500), done_rx.recv()).await;
        assert!(result.is_ok(), "shutdown should drain remaining batch");
    }

    #[tokio::test]
    async fn exporter_batches_traces_and_logs_independently() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (path_tx, mut path_rx) = mpsc::channel::<String>(16);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let path_tx = path_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let path = request
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    let _ = path_tx.send(path).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let config = ExporterConfig {
            traces_url: Some(format!("http://{}/v1/traces", addr)),
            logs_url: Some(format!("http://{}/v1/logs", addr)),
            metrics_url: None,
            batch_size: 2,
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        let exporter = Exporter::start(config).unwrap();

        // Fill trace batch (batch_size = 2)
        exporter.send_traces(vec![0x0A, 0x00]);
        exporter.send_traces(vec![0x0A, 0x00]);
        // Fill log batch (batch_size = 2)
        exporter.send_logs(vec![0x0A, 0x00]);
        exporter.send_logs(vec![0x0A, 0x00]);
        exporter.flush().await;

        let mut paths = Vec::new();
        while let Ok(Some(path)) =
            tokio::time::timeout(Duration::from_secs(5), path_rx.recv()).await
        {
            paths.push(path);
            if paths.len() >= 2 {
                break;
            }
        }

        assert!(
            paths.contains(&"/v1/traces".to_string()),
            "missing /v1/traces, got {:?}",
            paths
        );
        assert!(
            paths.contains(&"/v1/logs".to_string()),
            "missing /v1/logs, got {:?}",
            paths
        );

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_sends_concurrently_not_sequentially() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let concurrent = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));

        let concurrent_c = concurrent.clone();
        let max_concurrent_c = max_concurrent.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conc = concurrent_c.clone();
                let max_conc = max_concurrent_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf).await;
                    let current = conc.fetch_add(1, AtomOrd::SeqCst) + 1;
                    max_conc.fetch_max(current, AtomOrd::SeqCst);
                    // Hold the connection open for a bit to allow overlap
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    conc.fetch_sub(1, AtomOrd::SeqCst);
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let config = ExporterConfig {
            traces_url: Some(format!("http://{}/v1/traces", addr)),
            logs_url: None,
            metrics_url: None,
            batch_size: 1, // flush on every message — creates many concurrent posts
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: 8,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        let exporter = Exporter::start(config).unwrap();

        // Send many items rapidly to trigger concurrent exports
        for _ in 0..8 {
            exporter.send_traces(vec![0x0A, 0x00]);
        }
        exporter.flush().await;

        assert!(
            max_concurrent.load(AtomOrd::SeqCst) > 1,
            "expected concurrent exports > 1, got {}",
            max_concurrent.load(AtomOrd::SeqCst)
        );

        exporter.shutdown().await;
    }

    #[tokio::test]
    async fn exporter_limits_concurrent_exports() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let concurrent = Arc::new(AtomicUsize::new(0));

        let concurrent_c = concurrent.clone();
        let max_concurrent_c = max_concurrent.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conc = concurrent_c.clone();
                let max_conc = max_concurrent_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf).await;
                    let current = conc.fetch_add(1, AtomOrd::SeqCst) + 1;
                    max_conc.fetch_max(current, AtomOrd::SeqCst);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    conc.fetch_sub(1, AtomOrd::SeqCst);
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });

        let max_exports = 2;
        let config = ExporterConfig {
            traces_url: Some(format!("http://{}/v1/traces", addr)),
            logs_url: None,
            metrics_url: None,
            batch_size: 1,
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: max_exports,
            backpressure_strategy: BackpressureStrategy::Drop,
        };
        let exporter = Exporter::start(config).unwrap();

        for _ in 0..8 {
            exporter.send_traces(vec![0x0A, 0x00]);
        }
        exporter.flush().await;

        assert!(
            max_concurrent.load(AtomOrd::SeqCst) <= max_exports,
            "expected max concurrent <= {}, got {}",
            max_exports,
            max_concurrent.load(AtomOrd::SeqCst)
        );

        exporter.shutdown().await;
    }
}
