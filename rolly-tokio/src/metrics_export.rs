//! Schedule periodic metrics collection and export on Tokio.

use std::sync::Arc;
use std::time::Duration;

use rolly::{
    constants, Compression, MetricsExportConfig, MetricsRegistry, OtlpHeaders, TelemetrySink,
};

use crate::sync::lock;
use crate::{ExporterConfig, ExporterLimits, StartError, TelemetryGuard, TokioExporter};

pub(super) const DEFAULT_METRICS_INTERVAL: Duration = Duration::from_secs(60);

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
/// Start from [`Self::default`] and assign the fields you want to override.
/// The `Debug` output shows header names but not their values.
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let config = rolly_tokio::MetricsConfig { interval: std::time::Duration::from_secs(1), ..rolly_tokio::MetricsConfig::default() };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MetricsConfig {
    /// Service name exported as `service.name`.
    pub service_name: String,
    /// Service version exported as `service.version`.
    pub service_version: String,
    /// Deployment reported as `deployment.environment.name`.
    pub environment: String,
    /// Additional OTLP resource attributes; later values override earlier ones.
    pub resource_attributes: Vec<(String, String)>,
    /// Defaults to 60 seconds. The first collection waits one full interval.
    pub interval: Duration,
    /// `disk` is ignored: this exporter only sends cumulative snapshots,
    /// which are never spooled, and leaves the spool directory to others.
    pub limits: ExporterLimits,
    /// HTTP headers sent with every request, as in [`ExporterConfig::headers`].
    pub headers: OtlpHeaders,
    /// Compression for request bodies. Defaults to none.
    pub compression: Compression,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            service_name: constants::defaults::SERVICE_NAME.to_string(),
            service_version: constants::defaults::SERVICE_VERSION.to_string(),
            environment: constants::defaults::ENVIRONMENT.to_string(),
            resource_attributes: Vec::new(),
            interval: DEFAULT_METRICS_INTERVAL,
            limits: ExporterLimits::default(),
            headers: OtlpHeaders::new(),
            compression: Compression::None,
        }
    }
}

/// Start metrics-only OTLP/HTTP export from an app-owned registry.
/// Does not install or modify a tracing subscriber. Use
/// [`MetricsRegistry::new()`] for no exemplars, or opt in using
/// [`MetricsRegistry::with_exemplars()`] with a compatible tracing layer.
///
/// Pass the full metrics URL (normally ending in `/v1/metrics`). No path is
/// appended. To build it from a base URL, resolve an [`rolly::OtlpEndpoint`]
/// with `/v1/metrics` before calling this function. Call
/// [`TelemetryGuard::shutdown`] to collect once more and drain the exporter.
/// The endpoint is checked first, as in [`TokioExporter::start_with_limits`].
pub async fn start_metrics(
    metrics_url: impl Into<String>,
    registry: Arc<MetricsRegistry>,
    config: MetricsConfig,
) -> Result<TelemetryGuard, StartError> {
    let (exporter_config, limits) = metrics_exporter_config(metrics_url.into(), &config)?;
    let exporter = TokioExporter::start_with_limits(exporter_config, limits).await?;
    Ok(spawn_metrics(exporter, registry, config))
}

/// [`start_metrics`] without the endpoint check, for tests whose collector
/// is deliberately down.
#[cfg(test)]
pub(crate) fn start_metrics_unchecked(
    metrics_url: impl Into<String>,
    registry: Arc<MetricsRegistry>,
    config: MetricsConfig,
) -> Result<TelemetryGuard, StartError> {
    let (exporter_config, limits) = metrics_exporter_config(metrics_url.into(), &config)?;
    let exporter = TokioExporter::start_unchecked(exporter_config, limits)?;
    Ok(spawn_metrics(exporter, registry, config))
}

fn metrics_exporter_config(
    metrics_url: String,
    config: &MetricsConfig,
) -> Result<(ExporterConfig, ExporterLimits), StartError> {
    if config.interval.is_zero() {
        return Err(StartError::InvalidConfig("metrics interval must be > 0"));
    }
    // Cumulative snapshots are never spooled.
    let mut limits = config.limits.clone();
    limits.disk = None;
    let exporter_config = ExporterConfig {
        metrics_url: Some(metrics_url),
        // Snapshots wake the worker directly; the batch timer has no work here.
        flush_interval: config.interval,
        headers: config.headers.clone(),
        compression: config.compression,
        ..ExporterConfig::default()
    };
    Ok((exporter_config, limits))
}

fn spawn_metrics(
    exporter: TokioExporter,
    registry: Arc<MetricsRegistry>,
    config: MetricsConfig,
) -> TelemetryGuard {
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
    TelemetryGuard::new(Some(exporter), vec![task], Some(state))
}

pub(super) fn metrics_encoding_config(
    service_name: String,
    service_version: String,
    environment: String,
    resource_attributes: Vec<(String, String)>,
) -> MetricsExportConfig {
    let mut config = MetricsExportConfig::new(service_name);
    config.service_version = service_version;
    config.environment = environment;
    config.resource_attributes = resource_attributes;
    config
}

/// Start the metrics aggregation loop as a background tokio task.
///
/// Calls [`rolly::collect_and_encode_metrics()`] on the configured
/// interval and calls [`TelemetrySink::send_metrics_snapshot`]. With a
/// [`TokioExporter`], use only one snapshot stream per exporter: pending
/// snapshots are replaced rather than queued or spooled.
///
/// Returns a `JoinHandle` the caller can use to abort the task.
pub fn spawn_metrics_loop(
    config: MetricsExportConfig,
    sink: Arc<dyn TelemetrySink>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_periodic(interval, move || {
        if let Some(data) = rolly::collect_and_encode_metrics(&config) {
            sink.send_metrics_snapshot(data);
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
