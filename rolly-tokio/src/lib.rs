//! Tokio-based transport for the rolly observability crate.
//!
//! Provides [`TokioExporter`] for batching and shipping OTLP telemetry
//! over HTTP, plus convenience functions for one-liner telemetry setup.

mod ack;
mod buffer;
mod delivery;
mod exporter;
mod spooler;
#[cfg(test)]
mod test_http;

// Re-export the public API from the exporter module
pub use exporter::ExportMessage;
pub use exporter::Exporter as TokioExporter;
pub use exporter::StartError;
pub use exporter::{ExporterConfig, ExporterLimits};

/// Guard that flushes pending telemetry on drop.
///
/// Hold this in your main function to let pending export attempts finish
/// before shutdown. On a `current_thread` Tokio runtime, `Drop` can only
/// trigger a best-effort async drain; call [`TelemetryGuard::shutdown`] to
/// wait for the drain. Created by [`init_global_once`] or [`start_metrics`],
/// or manually.
pub struct TelemetryGuard {
    exporter: Option<exporter::Exporter>,
    task_handles: Vec<tokio::task::JoinHandle<()>>,
    /// Stored so we can do one final metrics collect on shutdown.
    metrics_flush: Option<Arc<MetricsFlushState>>,
}

struct MetricsFlushState {
    config: MetricsExportConfig,
    exporter: TokioExporter,
    registry: Option<Arc<MetricsRegistry>>,
    stopped: std::sync::Mutex<bool>,
}

impl MetricsFlushState {
    fn collect(&self, final_flush: bool) {
        // Serialize final collection against a periodic tick already running
        // on another runtime thread: an older snapshot must not publish last.
        let mut stopped = buffer::lock(&self.stopped);
        if *stopped {
            return;
        }
        *stopped = final_flush;
        let registry = match &self.registry {
            Some(registry) => registry.as_ref(),
            None => rolly::metrics::global_registry(),
        };
        if let Some(data) = rolly::collect_and_encode_registry(registry, &self.config) {
            self.exporter.send_metrics_snapshot(data);
        }
    }

    fn spawn(
        exporter: TokioExporter,
        registry: Option<Arc<MetricsRegistry>>,
        config: MetricsExportConfig,
        interval: Duration,
    ) -> (Arc<Self>, tokio::task::JoinHandle<()>) {
        let state = Arc::new(Self {
            config,
            exporter,
            registry,
            stopped: std::sync::Mutex::new(false),
        });
        let periodic = state.clone();
        let task = spawn_periodic(interval, move || periodic.collect(false));
        (state, task)
    }
}

impl From<exporter::Exporter> for TelemetryGuard {
    fn from(exporter: exporter::Exporter) -> Self {
        Self {
            exporter: Some(exporter),
            task_handles: Vec::new(),
            metrics_flush: None,
        }
    }
}

impl TelemetryGuard {
    /// Flush pending telemetry and stop background tasks.
    ///
    /// Prefer this over relying on `Drop` when running on a
    /// `current_thread` tokio runtime and you need a deterministic drain.
    pub async fn shutdown(mut self) {
        self.abort_tasks();
        self.final_metrics_flush();
        if let Some(exporter) = self.exporter.take() {
            exporter.shutdown().await;
        }
    }

    fn abort_tasks(&mut self) {
        for handle in self.task_handles.drain(..) {
            handle.abort();
        }
    }

    /// Collect any metrics still in the registry and send them through
    /// the sink, so the last interval is not lost on shutdown.
    fn final_metrics_flush(&self) {
        if let Some(state) = &self.metrics_flush {
            state.collect(true);
        }
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        self.abort_tasks();
        self.final_metrics_flush();
        if let Some(ref exporter) = self.exporter {
            let shutdown = exporter.shutdown();
            // If we're inside a tokio runtime, use block_in_place to avoid
            // the "cannot start a runtime from within a runtime" panic.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                // block_in_place requires a multi-thread runtime; on
                // current_thread it would deadlock. In that case, spawn
                // the work and hope the runtime lives long enough.
                if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                    tokio::task::block_in_place(|| {
                        handle.block_on(shutdown);
                    });
                } else {
                    // current_thread runtime: spawn the flush and let it
                    // complete on the next poll. We cannot block here.
                    let exporter = exporter.clone();
                    handle.spawn(async move {
                        exporter.shutdown().await;
                    });
                }
            } else {
                // No runtime active — create a temporary one for shutdown.
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                if let Ok(rt) = rt {
                    rt.block_on(shutdown);
                }
            }
        }
    }
}

// Re-export everything from rolly core
pub use rolly::*;

#[cfg(feature = "_bench")]
#[doc(hidden)]
pub mod bench {
    pub use crate::exporter::{ExportMessage, Exporter, ExporterConfig};
    pub use rolly::bench::*;
}

use std::sync::Arc;
use std::time::Duration;

/// Errors returned by [`try_init_global`].
#[derive(Debug)]
#[non_exhaustive]
pub enum InitError {
    /// A global tracing subscriber is already set.
    SubscriberAlreadySet(tracing_subscriber::util::TryInitError),
    /// The exporter could not be started (e.g. no tokio runtime, TLS failure).
    Exporter(StartError),
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SubscriberAlreadySet(e) => write!(f, "global subscriber already set: {}", e),
            Self::Exporter(e) => write!(f, "failed to start exporter: {}", e),
        }
    }
}

impl std::error::Error for InitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SubscriberAlreadySet(e) => Some(e),
            Self::Exporter(e) => Some(e),
        }
    }
}

impl From<tracing_subscriber::util::TryInitError> for InitError {
    fn from(e: tracing_subscriber::util::TryInitError) -> Self {
        Self::SubscriberAlreadySet(e)
    }
}

impl From<StartError> for InitError {
    fn from(e: StartError) -> Self {
        Self::Exporter(e)
    }
}

/// Initialize the full telemetry stack and set the global subscriber.
///
/// Creates a [`TokioExporter`], calls [`rolly::build_layer()`], installs the
/// global subscriber, and spawns background tasks for metrics aggregation
/// and USE polling.
///
/// # Panics
///
/// Panics if initialization fails for any reason. For fallible
/// initialization, use [`try_init_global`].
///
/// # Requirements
///
/// Must be called from within a tokio runtime context.
pub fn init_global_once(config: TelemetryConfig) -> TelemetryGuard {
    match try_init_global(config) {
        Ok(guard) => guard,
        Err(InitError::SubscriberAlreadySet(_)) => {
            tracing::warn!(
                "rolly: global tracing subscriber already set, \
                 skipping telemetry initialization"
            );
            TelemetryGuard {
                exporter: None,
                task_handles: Vec::new(),
                metrics_flush: None,
            }
        }
        Err(e) => panic!("failed to initialize telemetry: {}", e),
    }
}

/// Same as [`init_global_once`], but returns an error instead of panicking.
///
/// # Errors
///
/// Returns [`InitError::Exporter`] if no tokio runtime is active or the
/// HTTP client cannot be built. Returns [`InitError::SubscriberAlreadySet`]
/// if a global tracing subscriber is already installed.
pub fn try_init_global(config: TelemetryConfig) -> Result<TelemetryGuard, InitError> {
    try_init_global_with_limits(config, ExporterLimits::default())
}

/// Same as [`try_init_global`], with custom exporter memory budgets and
/// export deadline, e.g. a larger `max_metrics_snapshot_bytes`.
pub fn try_init_global_with_limits(
    config: TelemetryConfig,
    limits: ExporterLimits,
) -> Result<TelemetryGuard, InitError> {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    let export_traces = config.otlp_traces_endpoint.is_some();
    let export_logs = config.otlp_logs_endpoint.is_some();
    let export_metrics = config.otlp_metrics_endpoint.is_some();

    // Reject zero-duration intervals that would panic in tokio::time::interval.
    if let Some(interval) = config.use_metrics_interval {
        if interval.is_zero() {
            return Err(InitError::Exporter(StartError::InvalidConfig(
                "use_metrics_interval must be > 0",
            )));
        }
    }
    if let Some(interval) = config.metrics_flush_interval {
        if interval.is_zero() {
            return Err(InitError::Exporter(StartError::InvalidConfig(
                "metrics_flush_interval must be > 0",
            )));
        }
    }

    let metrics_url = config
        .otlp_metrics_endpoint
        .as_deref()
        .map(|ep| format!("{}/v1/metrics", ep));

    let exporter = if export_traces || export_logs || export_metrics {
        let traces_url = config
            .otlp_traces_endpoint
            .as_deref()
            .map(|ep| format!("{}/v1/traces", ep));
        let logs_url = config
            .otlp_logs_endpoint
            .as_deref()
            .map(|ep| format!("{}/v1/logs", ep));
        Some(exporter::Exporter::start_with_limits(
            ExporterConfig {
                traces_url,
                logs_url,
                metrics_url,
                backpressure_strategy: config.backpressure_strategy,
                ..ExporterConfig::default()
            },
            limits,
        )?)
    } else {
        None
    };

    let sink: Arc<dyn TelemetrySink> = match &exporter {
        Some(exp) => Arc::new(exp.clone()),
        None => Arc::new(NullSink),
    };

    let layer_config = LayerConfig {
        log_to_stderr: config.log_to_stderr,
        export_traces,
        export_logs,
        service_name: config.service_name.clone(),
        service_version: config.service_version.clone(),
        environment: config.environment.clone(),
        resource_attributes: config.resource_attributes.clone(),
        sampling_rate: config.sampling_rate.unwrap_or(1.0),
        ..LayerConfig::default()
    };

    let layer = rolly::build_layer(&layer_config, sink.clone());

    tracing_subscriber::registry().with(layer).try_init()?;

    tracing::info!(
        service.name = layer_config.service_name.as_str(),
        service.version = layer_config.service_version.as_str(),
        environment = layer_config.environment.as_str(),
        "telemetry initialized"
    );

    let mut task_handles = Vec::new();

    // Spawn USE metrics polling (Linux only)
    #[cfg(target_os = "linux")]
    if let Some(interval) = config.use_metrics_interval {
        let mut state = UseMetricsState::default();
        task_handles.push(spawn_periodic(interval, move || {
            rolly::collect_use_metrics(&mut state)
        }));
    }

    let metrics_flush = if export_metrics {
        let (state, task) = MetricsFlushState::spawn(
            exporter.as_ref().unwrap().clone(),
            None,
            metrics_encoding_config(
                config.service_name,
                config.service_version,
                config.environment,
                config.resource_attributes,
            ),
            config
                .metrics_flush_interval
                .unwrap_or(Duration::from_secs(10)),
        );
        task_handles.push(task);
        Some(state)
    } else {
        None
    };

    Ok(TelemetryGuard {
        exporter,
        task_handles,
        metrics_flush,
    })
}

/// Configuration for standalone metrics export.
#[derive(Debug, Clone)]
pub struct MetricsConfig {
    pub service_name: String,
    pub service_version: String,
    pub environment: String,
    pub resource_attributes: Vec<(String, String)>,
    /// Defaults to 60 seconds. The first collection waits one full interval.
    pub interval: Duration,
    pub limits: ExporterLimits,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            service_name: constants::defaults::SERVICE_NAME.to_string(),
            service_version: constants::defaults::SERVICE_VERSION.to_string(),
            environment: constants::defaults::ENVIRONMENT.to_string(),
            resource_attributes: Vec::new(),
            interval: Duration::from_secs(60),
            limits: ExporterLimits::default(),
        }
    }
}

/// Start metrics-only OTLP/HTTP export from an app-owned registry.
/// Does not install or modify a tracing subscriber. Use
/// [`MetricsRegistry::new()`] for no exemplars, or opt in using
/// [`MetricsRegistry::with_exemplars()`] with a compatible tracing layer.
///
/// Pass the full metrics URL (including `/v1/metrics`), and call
/// [`TelemetryGuard::shutdown`] to collect once more and drain the exporter.
pub fn start_metrics(
    metrics_url: impl Into<String>,
    registry: Arc<MetricsRegistry>,
    config: MetricsConfig,
) -> Result<TelemetryGuard, StartError> {
    if config.interval.is_zero() {
        return Err(StartError::InvalidConfig("metrics interval must be > 0"));
    }
    let exporter = TokioExporter::start_with_limits(
        ExporterConfig {
            metrics_url: Some(metrics_url.into()),
            // Snapshots wake the worker directly; the batch timer has no work here.
            flush_interval: config.interval,
            ..ExporterConfig::default()
        },
        config.limits,
    )?;
    let (state, task) = MetricsFlushState::spawn(
        exporter.clone(),
        Some(registry),
        metrics_encoding_config(
            config.service_name,
            config.service_version,
            config.environment,
            config.resource_attributes,
        ),
        config.interval,
    );
    Ok(TelemetryGuard {
        exporter: Some(exporter),
        task_handles: vec![task],
        metrics_flush: Some(state),
    })
}

fn metrics_encoding_config(
    service_name: String,
    service_version: String,
    environment: String,
    resource_attributes: Vec<(String, String)>,
) -> MetricsExportConfig {
    MetricsExportConfig {
        service_name,
        service_version,
        environment,
        resource_attributes,
        scope_name: constants::scope::DEFAULT_NAME.to_string(),
        scope_version: constants::scope::DEFAULT_VERSION.to_string(),
    }
}

/// Start the metrics aggregation loop as a background tokio task.
///
/// Calls [`rolly::collect_and_encode_metrics()`] on the configured
/// interval and sends results through the provided sink.
///
/// Returns a `JoinHandle` the caller can use to abort the task.
pub fn spawn_metrics_loop(
    config: MetricsExportConfig,
    sink: Arc<dyn TelemetrySink>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_periodic(interval, move || {
        if let Some(data) = rolly::collect_and_encode_metrics(&config) {
            sink.send_metrics(data);
        }
    })
}

fn spawn_periodic(
    interval: Duration,
    mut collect: impl FnMut() + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // `interval` saturates huge periods instead of overflowing; its first
        // tick completes immediately, so skip it.
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            collect();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{accept_request, OK};
    use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
    use opentelemetry_proto::tonic::metrics::v1::metric::Data;
    use prost::Message;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn restarting_only_the_exporter_keeps_cumulative_counts_and_start_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
        let registry = Arc::new(MetricsRegistry::new());
        registry
            .histogram("request.duration", "", &[1.0])
            .observe(0.5, &[]);
        let config = MetricsConfig {
            resource_attributes: vec![("service.instance.id".into(), "instance-1".into())],
            ..MetricsConfig::default()
        };

        let mut points = Vec::new();
        for _ in 0..2 {
            // The 60 s interval never fires, so each run uploads only the
            // final collection made on shutdown. Nothing is recorded between.
            let guard = start_metrics(url.as_str(), registry.clone(), config.clone()).unwrap();
            let ((), body) = tokio::join!(guard.shutdown(), async {
                let (mut stream, (_, body)) = accept_request(&listener).await;
                stream.write_all(OK).await.unwrap();
                body
            });
            let request = ExportMetricsServiceRequest::decode(body.as_slice()).unwrap();
            let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
            let Some(Data::Histogram(histogram)) = &metric.data else {
                panic!("expected a histogram");
            };
            let point = &histogram.data_points[0];
            assert!(point.start_time_unix_nano > 0);
            assert!(point.start_time_unix_nano <= point.time_unix_nano);
            points.push((point.count, point.start_time_unix_nano));
        }
        assert_eq!(points[0].0, 1);
        assert_eq!(
            points[1], points[0],
            "exporter restart reset the cumulative series"
        );
    }

    #[tokio::test]
    async fn huge_intervals_and_poisoned_locks_do_not_panic() {
        let registry = Arc::new(MetricsRegistry::new());
        registry.counter("requests", "").add(1, &[]);
        let guard = start_metrics(
            "http://127.0.0.1:1/v1/metrics",
            registry,
            MetricsConfig {
                interval: Duration::MAX,
                limits: ExporterLimits {
                    export_timeout: Duration::from_millis(100),
                    ..ExporterLimits::default()
                },
                ..MetricsConfig::default()
            },
        )
        .unwrap();
        let state = guard.metrics_flush.clone().unwrap();
        let poisoner = state.clone();
        let poisoned = std::thread::spawn(move || {
            let _stopped = poisoner.stopped.lock().unwrap();
            panic!("poison the metrics lock");
        })
        .join();
        assert!(poisoned.is_err() && state.stopped.is_poisoned());
        // The final collection still runs; the unreachable collector just fails.
        tokio::time::timeout(Duration::from_secs(5), guard.shutdown())
            .await
            .unwrap();
    }
}
