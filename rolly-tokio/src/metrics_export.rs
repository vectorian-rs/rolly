use std::sync::Arc;
use std::time::Duration;

use rolly::{constants, Compression, MetricsExportConfig, MetricsRegistry, TelemetrySink};

use crate::buffer::lock;
use crate::exporter::RedactedHeaders;
use crate::{ExporterConfig, ExporterLimits, StartError, TelemetryGuard, TokioExporter};

pub(super) struct MetricsFlushState {
    config: MetricsExportConfig,
    exporter: TokioExporter,
    registry: Option<Arc<MetricsRegistry>>,
    stopped: std::sync::Mutex<bool>,
}

impl MetricsFlushState {
    pub(super) fn collect(&self, final_flush: bool) {
        // Serialize final collection against a periodic tick already running
        // on another runtime thread: an older snapshot must not publish last.
        let mut stopped = lock(&self.stopped);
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

    pub(super) fn spawn(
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

/// Configuration for standalone metrics export.
///
/// The `Debug` output shows header names but not their values.
#[derive(Clone)]
pub struct MetricsConfig {
    pub service_name: String,
    pub service_version: String,
    pub environment: String,
    pub resource_attributes: Vec<(String, String)>,
    /// Defaults to 60 seconds. The first collection waits one full interval.
    pub interval: Duration,
    /// `disk` is ignored: this exporter only sends cumulative snapshots,
    /// which are never spooled, and leaves the spool directory to others.
    pub limits: ExporterLimits,
    /// HTTP headers sent with every request, as in [`ExporterConfig::headers`].
    pub headers: Vec<(String, String)>,
    /// Compression for request bodies. Defaults to none.
    pub compression: Compression,
}

impl std::fmt::Debug for MetricsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsConfig")
            .field("service_name", &self.service_name)
            .field("service_version", &self.service_version)
            .field("environment", &self.environment)
            .field("resource_attributes", &self.resource_attributes)
            .field("interval", &self.interval)
            .field("limits", &self.limits)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("compression", &self.compression)
            .finish()
    }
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
            headers: Vec::new(),
            compression: Compression::None,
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
            headers: config.headers,
            compression: config.compression,
            ..ExporterConfig::default()
        },
        ExporterLimits {
            disk: None,
            ..config.limits
        },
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
    Ok(TelemetryGuard::new(Some(exporter), vec![task], Some(state)))
}

pub(super) fn metrics_encoding_config(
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

pub(super) fn spawn_periodic(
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
mod tests;
