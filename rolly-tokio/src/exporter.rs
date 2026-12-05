use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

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
    /// Maximum number of ordinary payloads retained across the channel,
    /// worker batches and in-flight requests.
    pub channel_capacity: usize,
    /// Maximum number of ordinary payloads per HTTP batch.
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
            channel_capacity: 1024,
            batch_size: 512,
            flush_interval: Duration::from_secs(1),
            max_concurrent_exports: 4,
            backpressure_strategy: BackpressureStrategy::Drop,
        }
    }
}

/// Byte budgets and delivery deadline for the Tokio exporter.
#[derive(Debug, Clone)]
pub struct ExporterLimits {
    /// Ordinary payload bytes retained across the channel, batching and uploads.
    /// Batch assembly may briefly use up to one extra copy of a batch.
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
    Http(mpsc::Sender<Command>, Arc<Admission>),
    #[cfg(any(test, feature = "_bench"))]
    Test(mpsc::Sender<ExportMessage>),
}

struct Admission {
    enabled: [bool; 3],
    count: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    snapshots: SnapshotSlot,
}

struct SnapshotSlot {
    limit: usize,
    state: Mutex<SnapshotState>,
    ready: Notify,
}

#[derive(Default)]
struct SnapshotState {
    pending: Option<Bytes>,
    closed: bool,
}

struct Payload {
    data: Bytes,
    _count: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

type Ack = oneshot::Sender<()>;

enum Command {
    Data(usize, Payload),
    Flush(Ack),
    Shutdown(Ack),
}

const TRACES: usize = 0;
const LOGS: usize = 1;
const METRICS: usize = 2;
const SNAPSHOT: usize = 3;

impl Exporter {
    /// Start the exporter with the default byte budgets and export deadline.
    pub fn start(config: ExporterConfig) -> Result<Self, StartError> {
        Self::start_with_limits(config, ExporterLimits::default())
    }

    /// Start the exporter with custom byte budgets and export deadline.
    ///
    /// Requires a Tokio runtime. Returns an error for invalid limits or if the
    /// HTTP client cannot be built.
    pub fn start_with_limits(
        config: ExporterConfig,
        limits: ExporterLimits,
    ) -> Result<Self, StartError> {
        tokio::runtime::Handle::try_current().map_err(|_| StartError::NoRuntime)?;
        if config.channel_capacity == 0 || config.channel_capacity > Semaphore::MAX_PERMITS {
            return Err(StartError::InvalidConfig("channel_capacity out of range"));
        }
        if config.flush_interval.is_zero() {
            return Err(StartError::InvalidConfig("flush_interval must be > 0"));
        }
        if limits.max_buffered_bytes == 0
            || limits.max_buffered_bytes > Semaphore::MAX_PERMITS
            || u32::try_from(limits.max_buffered_bytes).is_err()
        {
            return Err(StartError::InvalidConfig("max_buffered_bytes out of range"));
        }
        if limits.max_metrics_snapshot_bytes == 0 || limits.export_timeout.is_zero() {
            return Err(StartError::InvalidConfig(
                "snapshot budget and export timeout must be > 0",
            ));
        }

        let client = delivery::client().map_err(StartError::HttpClient)?;
        let urls = [config.traces_url, config.logs_url, config.metrics_url];
        let admission = Arc::new(Admission {
            enabled: std::array::from_fn(|i| urls[i].is_some()),
            count: Arc::new(Semaphore::new(config.channel_capacity)),
            bytes: Arc::new(Semaphore::new(limits.max_buffered_bytes)),
            snapshots: SnapshotSlot {
                limit: limits.max_metrics_snapshot_bytes,
                state: Mutex::default(),
                ready: Notify::new(),
            },
        });
        let (tx, rx) = mpsc::channel(config.channel_capacity);
        let worker = Worker {
            client,
            urls,
            timeout: limits.export_timeout,
            batch_size: config.batch_size.max(1),
            concurrency: config.max_concurrent_exports.max(1),
            buffers: std::array::from_fn(|_| VecDeque::new()),
            jobs: JoinSet::new(),
            snapshot_in_flight: false,
            next_signal: 0,
            ready: [false; 3],
        };
        tokio::spawn(worker.run(rx, admission.clone(), config.flush_interval));
        Ok(Self {
            transport: Transport::Http(tx, admission),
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
        let accepted = match &self.transport {
            Transport::Http(tx, admission) => {
                if !admission.enabled[signal] {
                    return;
                }
                (|| {
                    let count = admission.count.clone().try_acquire_owned().ok()?;
                    let len = data.len().try_into().ok()?;
                    let bytes = admission.bytes.clone().try_acquire_many_owned(len).ok()?;
                    let slot = tx.try_reserve().ok()?;
                    slot.send(Command::Data(
                        signal,
                        Payload {
                            data: Bytes::from(data.into_boxed_slice()),
                            _count: count,
                            _bytes: bytes,
                        },
                    ));
                    Some(())
                })()
                .is_some()
            }
            #[cfg(any(test, feature = "_bench"))]
            Transport::Test(tx) => {
                let data = Bytes::from(data);
                let message = match signal {
                    TRACES => ExportMessage::Traces(data),
                    LOGS => ExportMessage::Logs(data),
                    _ => ExportMessage::Metrics(data),
                };
                tx.try_send(message).is_ok()
            }
        };
        if !accepted {
            rolly::increment_dropped_total();
        }
    }

    // Only the built-in collector can assert that every submission contains
    // all cumulative series, so never replace caller-supplied metrics.
    pub(crate) fn send_metrics_snapshot(&self, data: Vec<u8>) {
        match &self.transport {
            Transport::Http(_, admission) if admission.enabled[METRICS] => {
                admission.snapshots.replace(data);
            }
            _ => {}
        }
    }

    /// Wait for pending uploads to finish attempting delivery.
    /// Failures and partial rejections are reported to stderr.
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
    /// A configuration value is invalid (e.g. zero capacity or zero interval).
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

impl SnapshotSlot {
    fn replace(&self, data: Vec<u8>) {
        if data.len() > self.limit {
            rolly::increment_dropped_total();
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.closed {
            rolly::increment_dropped_total();
            return;
        }
        // Coalescing is intentional: the newer snapshot carries the cumulative
        // values. Older exemplars and intermediate gauge values may be lost.
        state.pending = Some(Bytes::from(data.into_boxed_slice()));
        self.ready.notify_one();
    }

    fn take(&self) -> Option<Bytes> {
        self.state.lock().unwrap().pending.take()
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
    }
}

struct Worker {
    client: reqwest::Client,
    urls: [Option<String>; 3],
    timeout: Duration,
    batch_size: usize,
    concurrency: usize,
    buffers: [VecDeque<Payload>; 3],
    jobs: JoinSet<usize>,
    snapshot_in_flight: bool,
    next_signal: usize,
    ready: [bool; 3],
}

impl Worker {
    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Command>,
        admission: Arc<Admission>,
        flush_interval: Duration,
    ) {
        let slot = &admission.snapshots;
        let mut interval = tokio::time::interval(flush_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        loop {
            let mut take_snapshot = true;
            self.dispatch(slot, &mut take_snapshot);
            tokio::select! {
                command = rx.recv() => match command {
                    Some(Command::Data(signal, data)) => self.buffers[signal].push_back(data),
                    Some(Command::Flush(done)) => {
                        self.drain(slot).await;
                        let _ = done.send(());
                    }
                    Some(Command::Shutdown(done)) => {
                        slot.close();
                        rx.close();
                        while let Some(command) = rx.recv().await {
                            if let Command::Data(signal, data) = command {
                                self.buffers[signal].push_back(data);
                            }
                        }
                        self.drain(slot).await;
                        let _ = done.send(());
                        break;
                    }
                    None => {
                        slot.close();
                        self.drain(slot).await;
                        break;
                    }
                },
                _ = slot.ready.notified() => {}
                _ = interval.tick() => {
                    self.mark_ready();
                }
                result = self.jobs.join_next(), if !self.jobs.is_empty() => {
                    self.finished(result);
                }
            }
        }
    }

    fn mark_ready(&mut self) {
        self.ready = std::array::from_fn(|i| !self.buffers[i].is_empty());
    }

    async fn drain(&mut self, slot: &SnapshotSlot) {
        self.mark_ready();
        // Just one additional snapshot per flush. A live periodic producer
        // must not keep this barrier open indefinitely.
        let mut take_snapshot = true;
        loop {
            self.dispatch(slot, &mut take_snapshot);
            let result = self.jobs.join_next().await;
            if result.is_none() {
                break;
            }
            self.finished(result);
        }
    }

    fn finished(&mut self, result: Option<Result<usize, tokio::task::JoinError>>) {
        match result {
            Some(Ok(SNAPSHOT)) => self.snapshot_in_flight = false,
            Some(Err(error)) => eprintln!("rolly-tokio: export task failed: {error}"),
            _ => {}
        }
    }

    fn dispatch(&mut self, slot: &SnapshotSlot, take_snapshot: &mut bool) {
        while self.jobs.len() < self.concurrency {
            if !(0..4).any(|offset| {
                let signal = (self.next_signal + offset) % 4;
                if self.dispatch_one(signal, slot, take_snapshot) {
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
        slot: &SnapshotSlot,
        take_snapshot: &mut bool,
    ) -> bool {
        let (body, reservations) = if signal == SNAPSHOT {
            if self.snapshot_in_flight || !*take_snapshot {
                return false;
            }
            let Some(body) = slot.take() else {
                return false;
            };
            self.snapshot_in_flight = true;
            *take_snapshot = false;
            (body, Vec::new())
        } else {
            let buffer = &mut self.buffers[signal];
            if !self.ready[signal] && buffer.len() < self.batch_size {
                return false;
            }
            let count = buffer.len().min(self.batch_size);
            // Keep a partial remainder ready if a timer or barrier marked it.
            self.ready[signal] &= buffer.len() > count;
            if count == 1 {
                let Payload {
                    data,
                    _count,
                    _bytes,
                } = buffer.pop_front().unwrap();
                (data, vec![(_count, _bytes)])
            } else {
                let len = buffer.iter().take(count).map(|p| p.data.len()).sum();
                let mut body = Vec::with_capacity(len);
                let mut reservations = Vec::with_capacity(count);
                for Payload {
                    data,
                    _count,
                    _bytes,
                } in buffer.drain(..count)
                {
                    body.extend_from_slice(&data);
                    reservations.push((_count, _bytes));
                }
                (Bytes::from(body), reservations)
            }
        };

        let url = self.urls[signal.min(METRICS)].as_ref().unwrap().clone();
        let client = self.client.clone();
        let timeout = self.timeout;
        self.jobs.spawn(async move {
            let _reservations = reservations;
            let outcome = delivery::upload(&client, &url, body, timeout).await;
            if outcome != Outcome::Delivered {
                let label = ["traces", "logs", "metrics", "metrics"][signal];
                // Do not feed exporter diagnostics back through the tracing layer,
                // or print request URLs or untrusted collector messages.
                eprintln!("rolly-tokio: {label} export: {outcome}");
            }
            signal
        });
        true
    }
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
            channel_capacity: 16,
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
    async fn stalled_collector_bounds_all_payloads_and_coalesces_snapshots() {
        use crate::test_http::{read_request, OK};
        use tokio::io::AsyncWriteExt;
        use tokio::time::timeout;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let exporter = Exporter::start_with_limits(
            ExporterConfig {
                metrics_url: Some(format!("{base}/v1/metrics")),
                traces_url: Some(format!("{base}/v1/traces")),
                logs_url: Some(format!("{base}/v1/logs")),
                channel_capacity: 3,
                batch_size: 1,
                max_concurrent_exports: 2,
                ..ExporterConfig::default()
            },
            ExporterLimits {
                max_buffered_bytes: 8,
                max_metrics_snapshot_bytes: 4,
                export_timeout: Duration::from_secs(10),
            },
        )
        .unwrap();

        // Occupy both upload slots. The ordinary budget must still account for
        // the in-flight bytes, even after the channel and worker have drained.
        exporter.send_metrics_snapshot(vec![1; 4]);
        let (mut metrics, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            read_request(&mut metrics).await,
            ("/v1/metrics".into(), vec![1; 4])
        );
        exporter.send_traces(vec![11; 4]);
        let (mut traces, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            read_request(&mut traces).await,
            ("/v1/traces".into(), vec![11; 4])
        );

        let Transport::Http(_, admission) = &exporter.transport else {
            unreachable!()
        };
        exporter.send_logs(vec![12; 4]);
        let before = rolly::telemetry_dropped_total();
        for n in 2..=100 {
            exporter.send_metrics_snapshot(vec![n; 4]);
            exporter.send_logs(vec![13; 4]);
            tokio::task::yield_now().await;
            assert_eq!(admission.bytes.available_permits(), 0);
        }
        // Zero-byte payloads cannot circumvent the count limit.
        exporter.send_traces(vec![]);
        exporter.send_traces(vec![]);
        assert_eq!(admission.count.available_permits(), 0);
        exporter.send_metrics_snapshot(vec![101; 5]); // cannot displace the valid snapshot
        assert!(rolly::telemetry_dropped_total() - before >= 101);
        assert_eq!(
            admission.snapshots.state.lock().unwrap().pending.as_deref(),
            Some(&[100; 4][..])
        );

        // Free the other signal's slot first: metrics must not start a second
        // upload while the original is stalled.
        traces.write_all(OK).await.unwrap();
        let (mut log, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            read_request(&mut log).await,
            ("/v1/logs".into(), vec![12; 4])
        );
        log.write_all(OK).await.unwrap();
        let (mut empty, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            read_request(&mut empty).await,
            ("/v1/traces".into(), vec![])
        );
        empty.write_all(OK).await.unwrap();
        metrics.write_all(OK).await.unwrap();

        let (mut newest, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            read_request(&mut newest).await,
            ("/v1/metrics".into(), vec![100; 4])
        );
        newest.write_all(OK).await.unwrap();
        timeout(Duration::from_secs(2), exporter.shutdown())
            .await
            .unwrap();
        assert_eq!(admission.bytes.available_permits(), 8);
        assert_eq!(admission.count.available_permits(), 3);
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
            channel_capacity: 16,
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
            channel_capacity: 16,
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
            channel_capacity: 16,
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
            channel_capacity: 16,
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
            channel_capacity: 16,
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
            channel_capacity: 16,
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
            channel_capacity: 64,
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
            channel_capacity: 64,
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
