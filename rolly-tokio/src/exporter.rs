use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinSet;

use crate::buffer::{lock, Buffer, Reservation, PAYLOAD_OVERHEAD};
use crate::delivery::{self, Outcome};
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
}

impl Default for ExporterLimits {
    fn default() -> Self {
        Self {
            max_buffered_bytes: 8 * 1024 * 1024,
            max_metrics_snapshot_bytes: 4 * 1024 * 1024,
            export_timeout: Duration::from_secs(10),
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

const TRACES: usize = 0;
const LOGS: usize = 1;
const METRICS: usize = 2;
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
            client,
            urls,
            timeout: limits.export_timeout,
            concurrency: config.max_concurrent_exports.max(1),
            shared: shared.clone(),
            jobs: JoinSet::new(),
            next_signal: 0,
            ready: [false; 3],
            warned_full: false,
        };
        tokio::spawn(worker.run(rx, config.flush_interval));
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
        for _ in 0..dropped {
            rolly::increment_dropped_total();
        }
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
    client: reqwest::Client,
    urls: [Option<String>; 3],
    timeout: Duration,
    concurrency: usize,
    shared: Arc<Shared>,
    jobs: JoinSet<()>,
    next_signal: usize,
    /// Signals whose partial batches the timer marked for sending.
    ready: [bool; 3],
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
        let dropped = self.shared.buffer.discard() + u64::from(pending.is_some());
        for _ in 0..dropped {
            rolly::increment_dropped_total();
        }
    }
}

impl Worker {
    async fn run(mut self, mut rx: mpsc::Receiver<Command>, flush_interval: Duration) {
        let shared = self.shared.clone();
        let mut interval = tokio::time::interval(flush_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        loop {
            self.warn_if_full();
            self.dispatch(None, &mut true);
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
                Some(result) = self.jobs.join_next(), if !self.jobs.is_empty() => {
                    report_panic(result);
                }
            }
        }
    }

    /// Send everything queued so far and wait for all uploads to finish.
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
            match self.jobs.join_next().await {
                Some(result) => report_panic(result),
                None => break,
            }
        }
        self.warn_if_full();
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
        while self.jobs.len() < self.concurrency {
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
        let (body, reservation, snapshot) = if signal == SNAPSHOT {
            if !*take_snapshot {
                return false;
            }
            let Some((body, hold)) = self.shared.take_snapshot() else {
                return false;
            };
            *take_snapshot = false;
            (body, None, Some(hold))
        } else {
            // Partial batches wait for the timer, except during a drain.
            let partial = barrier.is_some() || self.ready[signal];
            let Some(batch) = self.shared.buffer.take(signal, barrier, partial) else {
                return false;
            };
            // Keep a partial remainder ready if a timer marked it.
            self.ready[signal] &= batch.remaining > 0;
            (batch.body, Some(batch.reservation), None)
        };

        let url = self.urls[signal.min(METRICS)].as_ref().unwrap().clone();
        let client = self.client.clone();
        let timeout = self.timeout;
        self.jobs.spawn(async move {
            // Budgets are released when the upload ends, even on panic.
            let _held: (Option<Reservation>, Option<SnapshotHold>) = (reservation, snapshot);
            let outcome = delivery::upload(&client, &url, body, timeout).await;
            if outcome != Outcome::Delivered {
                let label = ["traces", "logs", "metrics", "metrics"][signal];
                // Do not feed exporter diagnostics back through the tracing layer,
                // or print request URLs or untrusted collector messages.
                eprintln!("rolly-tokio: {label} export: {outcome}");
            }
        });
        true
    }
}

fn report_panic(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        eprintln!("rolly-tokio: export task failed: {error}");
    }
}

#[cfg(test)]
mod tests;
