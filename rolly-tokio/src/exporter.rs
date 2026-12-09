mod stats;
mod worker;

pub use self::stats::{EndpointStats, ExporterStats};

use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rolly::spool::Signal;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::Instant;

use crate::buffer::{lock, Buffer, Rejected, PAYLOAD_OVERHEAD};
use crate::delivery;
pub use rolly::BackpressureStrategy;
use rolly::{Compression, ExporterLimits, OtlpEndpoint, OtlpHeaders};

use self::worker::Worker;

// Keep configured deadlines representable on every supported platform.
const MAX_EXPORT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

// Slots in the live buffer and endpoint state. Convert to `Signal` at the
// spool boundary; the core spool API does not expose these indexes.
pub(super) const SIGNALS: [Signal; 3] = [Signal::Traces, Signal::Logs, Signal::Metrics];
pub(super) const TRACES: usize = 0;
const LOGS: usize = 1;
const METRICS: usize = 2;
// A mismatch would spool one signal's batches into another's directory.
const _: () = assert!(
    matches!(SIGNALS[TRACES], Signal::Traces)
        && matches!(SIGNALS[LOGS], Signal::Logs)
        && matches!(SIGNALS[METRICS], Signal::Metrics)
);

/// Messages exposed by the test/benchmark exporter.
#[cfg(any(test, feature = "_bench"))]
#[derive(Debug)]
pub enum ExportMessage {
    Traces(Bytes),
    Logs(Bytes),
    Metrics(Bytes),
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

/// Configuration for the exporter.
///
/// Start from [`Self::default`] and assign the fields you want to override.
/// The `Debug` output shows header names but not their values.
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let config = rolly_tokio::ExporterConfig { batch_size: 1, ..rolly_tokio::ExporterConfig::default() };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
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
    /// HTTP headers sent with every request, to every endpoint, such as an
    /// API key. Checked by [`OtlpHeaders::validate`] when the exporter
    /// starts. Values are never logged.
    pub headers: OtlpHeaders,
    /// Compression for request bodies, applied once per request, within its
    /// export deadline. Spooled data is stored uncompressed.
    pub compression: Compression,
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
            headers: OtlpHeaders::new(),
            compression: Compression::None,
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
    Http(mpsc::Sender<Ack>, Arc<Shared>),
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
    /// Why producers have dropped telemetry, as [`Drops`] bits. The worker
    /// prints one warning per reason: writing to stderr could block the
    /// producer.
    drops: AtomicU8,
    stats: stats::Stats,
    shutdown_timeout: Duration,
    shutdown: watch::Sender<Option<Instant>>,
    stopped: watch::Receiver<()>,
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

/// A validated exporter with its HTTP client, before the endpoint checks.
struct Prepared {
    config: ExporterConfig,
    limits: ExporterLimits,
    client: reqwest::Client,
    urls: [Option<String>; SIGNALS.len()],
    root_paths: RootPaths,
}

/// Signals whose endpoint URL has the root path `/`, so data goes to `/`
/// instead of `/v1/<signal>`. Warned about once a subscriber can see it:
/// `init` starts the exporter before it installs the subscriber.
#[must_use]
pub(crate) struct RootPaths(Vec<Signal>);

impl RootPaths {
    pub(crate) fn warn(self) {
        for signal in self.0 {
            tracing::warn!(target: crate::DIAGNOSTICS, signal = signal.directory_name(),
                "Collector endpoint has no non-root path; sending to /");
        }
    }
}

impl Prepared {
    fn new(config: ExporterConfig, limits: ExporterLimits) -> Result<Self, StartError> {
        tokio::runtime::Handle::try_current().map_err(|_| StartError::NoRuntime)?;
        if config.flush_interval.is_zero() {
            return Err(StartError::InvalidConfig("flush_interval must be > 0"));
        }
        if limits.max_buffered_bytes < 2 * PAYLOAD_OVERHEAD {
            return Err(StartError::InvalidConfig(
                "max_buffered_bytes must be at least 128",
            ));
        }
        if limits.max_request_bytes == 0 {
            return Err(StartError::InvalidConfig("max_request_bytes must be > 0"));
        }
        if limits.max_metrics_snapshot_bytes == 0 || limits.export_timeout.is_zero() {
            return Err(StartError::InvalidConfig(
                "snapshot budget and export timeout must be > 0",
            ));
        }
        if limits.startup_timeout.is_zero() {
            return Err(StartError::InvalidConfig("startup_timeout must be > 0"));
        }
        if limits.export_timeout > MAX_EXPORT_TIMEOUT {
            return Err(StartError::InvalidConfig(
                "export_timeout must be at most one hour",
            ));
        }
        let endpoints = [
            (
                &config.traces_url,
                "invalid traces endpoint: expected an absolute HTTP(S) URL",
            ),
            (
                &config.logs_url,
                "invalid logs endpoint: expected an absolute HTTP(S) URL",
            ),
            (
                &config.metrics_url,
                "invalid metrics endpoint: expected an absolute HTTP(S) URL",
            ),
        ];
        let mut root_paths = Vec::new();
        for (signal, (url, message)) in SIGNALS.into_iter().zip(endpoints) {
            let Some(url) = url else { continue };
            OtlpEndpoint::validate_url(url).map_err(|_| StartError::InvalidConfig(message))?;
            if reqwest::Url::parse(url).is_ok_and(|url| url.path() == "/") {
                root_paths.push(signal);
            }
        }

        if limits.shutdown_timeout.is_zero() || limits.shutdown_timeout > MAX_EXPORT_TIMEOUT {
            return Err(StartError::InvalidConfig(
                "shutdown_timeout must be nonzero and at most one hour",
            ));
        }
        let headers = delivery::headers(&config.headers).map_err(StartError::InvalidConfig)?;
        let client = delivery::client(headers)
            .map_err(|error| StartError::HttpClient(HttpClientError(error)))?;
        Ok(Self {
            urls: [
                config.traces_url.clone(),
                config.logs_url.clone(),
                config.metrics_url.clone(),
            ],
            config,
            limits,
            client,
            root_paths: RootPaths(root_paths),
        })
    }

    fn spawn(self) -> Exporter {
        let Self {
            config,
            limits,
            client,
            urls,
            root_paths: _,
        } = self;
        let (shutdown, shutdown_rx) = watch::channel(None);
        let (running, stopped) = watch::channel(());
        let shared = Arc::new(Shared {
            enabled: std::array::from_fn(|i| urls[i].is_some()),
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
            stats: stats::Stats::default(),
            shutdown_timeout: limits.shutdown_timeout,
            shutdown,
            stopped,
        });
        let (tx, rx) = mpsc::channel(CONTROL_CAPACITY);
        let worker = Worker::new(
            client,
            urls,
            config.compression,
            shared.clone(),
            config.max_concurrent_exports.max(1),
            limits.export_timeout,
        );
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
                _ = worker.run(rx, shutdown_rx, config.flush_interval, limits.disk, limits.max_request_bytes) => {},
            }
        });
        Exporter {
            transport: Transport::Http(tx, shared),
        }
    }
}

/// Marks the snapshot upload finished when dropped, even if the upload panics.
struct SnapshotHold(Arc<Shared>);

impl Drop for SnapshotHold {
    fn drop(&mut self) {
        lock(&self.0.snapshots.state).in_flight = false;
    }
}

/// A flush request, answered once everything queued before it is settled.
type Ack = oneshot::Sender<()>;

// Control callers may wait for a slot, but no telemetry producer uses this queue.
const CONTROL_CAPACITY: usize = 8;

impl Exporter {
    /// Start the exporter with the default limits. See
    /// [`Self::start_with_limits`].
    pub async fn start(config: ExporterConfig) -> Result<Self, StartError> {
        Self::start_with_limits(config, ExporterLimits::default()).await
    }

    /// Check every configured endpoint, then start the exporter.
    ///
    /// Each endpoint must accept a connection, complete TLS for `https`, and
    /// answer an empty OTLP export with HTTP 200, like every export, sent
    /// with the configured headers and compression. Connection failures,
    /// timeouts and HTTP 429, 502, 503 and 504 are retried until
    /// [`ExporterLimits::startup_timeout`]; TLS failures and other statuses
    /// fail at once.
    ///
    /// # Errors
    ///
    /// [`StartError::Unreachable`] names the signal and the failed check.
    /// Also fails outside a Tokio runtime, for invalid limits, or if the
    /// HTTP client cannot be built.
    pub async fn start_with_limits(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<Self, StartError> {
        let (exporter, root_paths) = Self::start_checked(config, limits).await?;
        root_paths.warn();
        Ok(exporter)
    }

    /// [`Self::start_with_limits`], returning the root-path warnings for the
    /// caller to emit.
    pub(crate) async fn start_checked(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<(Self, RootPaths), StartError> {
        let mut prepared = Prepared::new(config, limits)?;
        crate::probe::check_all(
            &prepared.client,
            &prepared.urls,
            prepared.config.compression,
            prepared.limits.startup_timeout,
        )
        .await
        .map_err(StartError::Unreachable)?;
        let root_paths = std::mem::replace(&mut prepared.root_paths, RootPaths(Vec::new()));
        Ok((prepared.spawn(), root_paths))
    }

    /// Start without the endpoint checks, for tests whose collector is
    /// deliberately down.
    #[cfg(test)]
    pub(crate) fn start_unchecked(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<Self, StartError> {
        Ok(Prepared::new(config, limits)?.spawn())
    }

    /// Create an exporter for testing that doesn't spawn the HTTP loop.
    #[cfg(any(test, feature = "_bench"))]
    #[doc(hidden)]
    pub fn start_test() -> (Self, mpsc::Receiver<ExportMessage>) {
        Self::start_test_with_capacity(64, BackpressureStrategy::Drop)
    }

    /// Create a test exporter with a specific channel capacity.
    #[cfg(any(test, feature = "_bench"))]
    #[doc(hidden)]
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

    /// Health statistics: per-endpoint state, accepted and failed requests,
    /// and memory use. Cheap enough to read on every health check.
    pub fn stats(&self) -> ExporterStats {
        match &self.transport {
            Transport::Http(_, shared) => {
                let (queued, in_flight) = shared.buffer.usage_by_signal();
                shared.stats.read(shared.enabled, queued, in_flight)
            }
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(_) => ExporterStats::default(),
        }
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
                shared.replace_snapshot(data);
            }
            _ => {}
        }
    }

    /// Wait until everything queued so far has been sent, or written to the
    /// disk spool, and those jobs have finished. While an endpoint looks
    /// unavailable its batches go to disk untried; a flush does not replay
    /// spooled data. Failures and partial rejections are reported to
    /// stderr. A flush whose caller stops waiting before the exporter gets
    /// to it is skipped. Waits for control queue capacity if other requests
    /// are pending.
    pub async fn flush(&self) {
        let (done, rx) = oneshot::channel();
        let sent = match &self.transport {
            Transport::Http(tx, _) => tx.send(done).await.is_ok(),
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(tx) => tx.send(ExportMessage::Flush(done)).await.is_ok(),
        };
        if sent {
            let _ = rx.await;
        }
    }

    pub(crate) fn shutdown_deadline(&self) -> Instant {
        match &self.transport {
            Transport::Http(_, shared) => shared.shutdown_deadline(),
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(_) => Instant::now() + Duration::from_secs(1),
        }
    }

    /// Stop the exporter after attempting delivery, within
    /// [`ExporterLimits::shutdown_timeout`]. At expiry, queued and unfinished
    /// live payloads are counted as dropped; existing spool data is preserved.
    /// A blocking disk operation already running is not waited for; it keeps
    /// the spool directory locked until it finishes, so an exporter started
    /// at once on the same directory may run without the disk buffer.
    pub async fn shutdown(&self) {
        self.shutdown_at(self.shutdown_deadline()).await;
    }

    pub(crate) async fn shutdown_at(&self, deadline: Instant) {
        match &self.transport {
            Transport::Http(_, shared) => {
                let deadline = shared.request_shutdown(deadline);
                let mut stopped = shared.stopped.clone();
                let _ = tokio::time::timeout_at(deadline, stopped.changed()).await;
            }
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(tx) => {
                let (done, rx) = oneshot::channel();
                let _ = tokio::time::timeout_at(deadline, async {
                    if tx.send(ExportMessage::Shutdown(done)).await.is_ok() {
                        let _ = rx.await;
                    }
                })
                .await;
            }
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
    HttpClient(HttpClientError),
    /// No tokio runtime is active. Call from within a `#[tokio::main]`
    /// or `tokio::runtime::Runtime` context.
    NoRuntime,
    /// A configuration value is invalid (e.g. a zero interval).
    InvalidConfig(&'static str),
    /// A configured endpoint failed its startup checks.
    Unreachable(crate::EndpointError),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The cause is in `source()`; repeating it here would print it
            // once per layer in error-chain reports.
            Self::HttpClient(_) => f.write_str("failed to build HTTP client"),
            Self::NoRuntime => write!(f, "no tokio runtime active"),
            Self::InvalidConfig(msg) => write!(f, "invalid exporter config: {}", msg),
            Self::Unreachable(_) => f.write_str("an OTLP endpoint is unavailable"),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::HttpClient(e) => Some(e),
            Self::Unreachable(e) => Some(e),
            Self::NoRuntime | Self::InvalidConfig(_) => None,
        }
    }
}

/// The HTTP transport could not initialize its client.
///
/// The underlying transport error is available through [`std::error::Error::source`].
#[derive(Debug)]
pub struct HttpClientError(reqwest::Error);

impl fmt::Display for HttpClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HTTP transport initialization failed")
    }
}

impl std::error::Error for HttpClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl Shared {
    /// `shutdown_timeout` from now; `Prepared::new` caps it at an hour.
    fn shutdown_deadline(&self) -> Instant {
        Instant::now() + self.shutdown_timeout
    }

    fn request_shutdown(&self, deadline: Instant) -> Instant {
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
    fn push(&self, signal: usize, data: Vec<u8>) -> u64 {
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

    fn replace_snapshot(&self, data: Vec<u8>) {
        if data.len() > self.snapshots.limit {
            rolly::add_dropped_total(self.dropped(Drops::SNAPSHOT_TOO_LARGE, 1));
            return;
        }
        self.snapshots.replace(data, &self.wake);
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

#[cfg(test)]
mod test_buffering;
#[cfg(test)]
mod test_control;
#[cfg(test)]
mod test_replay;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod test_upload;
