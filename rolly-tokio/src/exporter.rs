//! Exporter configuration, startup errors and the nonblocking producer handle.

mod shared;
mod startup;
mod stats;
mod worker;

use self::shared::Shared;
pub use self::stats::{EndpointStats, ExporterStats};

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

#[cfg(any(test, feature = "_bench"))]
use bytes::Bytes;
use rolly::spool::Signal;
use rolly::{Compression, OtlpHeaders};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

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
    /// Encoded trace request.
    Traces(Bytes),
    /// Encoded log request.
    Logs(Bytes),
    /// Encoded metrics request.
    Metrics(Bytes),
    /// Flush barrier with acknowledgment channel.
    Flush(oneshot::Sender<()>),
    /// Shutdown request with acknowledgment channel.
    Shutdown(oneshot::Sender<()>),
}

/// Configuration for the exporter.
///
/// Start from [`Self::default`] and assign the fields you want to override.
/// The `Debug` output omits endpoint URLs and header values.
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let config = rolly_tokio::ExporterConfig { batch_size: 1, ..rolly_tokio::ExporterConfig::default() };
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct ExporterConfig {
    /// Full trace request URL. `None` disables traces.
    pub traces_url: Option<String>,
    /// Full log request URL. `None` disables logs.
    pub logs_url: Option<String>,
    /// Full metrics request URL. `None` disables metrics.
    pub metrics_url: Option<String>,
    /// Maximum number of payloads per HTTP batch. Batches are also limited so
    /// uploads in flight stay within half of
    /// [`rolly::ExporterLimits::max_buffered_bytes`].
    pub batch_size: usize,
    /// How often to send a partial batch; must be nonzero.
    pub flush_interval: Duration,
    /// Maximum concurrent live exports; zero is treated as one.
    pub max_concurrent_exports: usize,
    /// HTTP headers sent with every request, to every endpoint, such as an
    /// API key. Checked by [`OtlpHeaders::validate`] when the exporter
    /// starts. Values are never logged.
    pub headers: OtlpHeaders,
    /// Compression for request bodies, applied once per request, within its
    /// export deadline. Spooled data is stored uncompressed.
    pub compression: Compression,
}

impl fmt::Debug for ExporterConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExporterConfig")
            .field("traces_enabled", &self.traces_url.is_some())
            .field("logs_enabled", &self.logs_url.is_some())
            .field("metrics_enabled", &self.metrics_url.is_some())
            .field("batch_size", &self.batch_size)
            .field("flush_interval", &self.flush_interval)
            .field("max_concurrent_exports", &self.max_concurrent_exports)
            .field("headers", &self.headers)
            .field("compression", &self.compression)
            .finish()
    }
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

impl fmt::Debug for Exporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exporter")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
enum Transport {
    Http(mpsc::Sender<Ack>, Arc<Shared>),
    #[cfg(any(test, feature = "_bench"))]
    Test(mpsc::Sender<ExportMessage>),
}

/// A flush request, answered once everything queued before it is settled.
type Ack = oneshot::Sender<()>;

// Control callers may wait for a slot, but no telemetry producer uses this queue.
const CONTROL_CAPACITY: usize = 8;

impl Exporter {
    /// Create an exporter for testing that doesn't spawn the HTTP loop.
    #[cfg(any(test, feature = "_bench"))]
    #[doc(hidden)]
    pub fn start_test() -> (Self, mpsc::Receiver<ExportMessage>) {
        Self::start_test_with_capacity(64)
    }

    /// Create a test exporter with a specific channel capacity.
    #[cfg(any(test, feature = "_bench"))]
    #[doc(hidden)]
    pub fn start_test_with_capacity(capacity: usize) -> (Self, mpsc::Receiver<ExportMessage>) {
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
        if dropped != 0 {
            rolly::__private::add_dropped_total(dropped);
        }
    }

    /// Send a complete cumulative snapshot, replacing any pending snapshot
    /// on this exporter without spooling. Use one snapshot stream per exporter;
    /// send deltas or unrelated requests with [`Self::send_metrics`].
    pub fn send_metrics_snapshot(&self, data: Vec<u8>) {
        match &self.transport {
            Transport::Http(_, shared) if shared.enabled[METRICS] => {
                shared.replace_snapshot(data);
            }
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(_) => self.send_metrics(data),
            _ => {}
        }
    }

    /// Wait until everything queued so far has been sent, or written to the
    /// disk spool, and those jobs have finished. While an endpoint looks
    /// unavailable its batches go to disk untried; a flush does not replay
    /// spooled data. Failures and partial rejections are reported through
    /// tracing diagnostics. A flush whose caller stops waiting before the exporter gets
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
    /// [`rolly::ExporterLimits::shutdown_timeout`]. At expiry, queued and unfinished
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
    fn send_metrics_snapshot(&self, data: Vec<u8>) {
        self.send_metrics_snapshot(data);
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

#[cfg(test)]
mod tests;
