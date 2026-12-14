//! Start the exporter and install the global tracing subscriber.

use std::sync::Arc;

#[cfg(target_os = "linux")]
use rolly::UseMetricsState;
use rolly::{NullSink, TelemetryConfig, TelemetrySink};
use rolly_tracing::LayerConfig;

#[cfg(target_os = "linux")]
use crate::metrics_export::spawn_periodic;
use crate::metrics_export::{metrics_encoding_config, MetricsFlushState, DEFAULT_METRICS_INTERVAL};
use crate::{ExporterConfig, StartError, TelemetryGuard, TokioExporter};

/// Errors returned by [`init`].
#[derive(Debug)]
#[non_exhaustive]
pub enum InitError {
    /// A global tracing subscriber is already set.
    SubscriberAlreadySet(tracing::subscriber::SetGlobalDefaultError),
    /// Global initialization settings are invalid (e.g. a zero interval).
    InvalidConfig(&'static str),
    /// The exporter could not be started (e.g. no tokio runtime, TLS failure).
    Exporter(StartError),
}

/// Each layer shows only its own text; the cause is in `source()`, so
/// error-chain reports print every cause once.
impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SubscriberAlreadySet(_) => f.write_str("global subscriber already set"),
            Self::InvalidConfig(msg) => write!(f, "invalid telemetry config: {msg}"),
            Self::Exporter(_) => f.write_str("failed to start exporter"),
        }
    }
}

impl std::error::Error for InitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SubscriberAlreadySet(e) => Some(e),
            Self::InvalidConfig(_) => None,
            Self::Exporter(e) => Some(e),
        }
    }
}

impl From<tracing::subscriber::SetGlobalDefaultError> for InitError {
    fn from(e: tracing::subscriber::SetGlobalDefaultError) -> Self {
        Self::SubscriberAlreadySet(e)
    }
}

impl From<StartError> for InitError {
    fn from(e: StartError) -> Self {
        Self::Exporter(e)
    }
}

/// Check every configured endpoint, start the exporter, and install the
/// global tracing subscriber. The single way to set up rolly's telemetry.
///
/// Before anything is installed, each configured signal's endpoint must
/// accept a connection, complete TLS for `https`, and answer an empty OTLP
/// export with HTTP 200, sent with the configured headers and compression.
/// Transient failures are retried until
/// [`ExporterLimits::startup_timeout`](rolly::ExporterLimits::startup_timeout).
/// A signal with no endpoint is not exported and not checked. An existing `log`
/// logger is left in place rather than replaced with the tracing log bridge.
///
/// Must be awaited inside a Tokio runtime. Call
/// [`TelemetryGuard::shutdown`] before the runtime stops.
///
/// # Errors
///
/// - [`InitError::InvalidConfig`] for a zero collection interval.
/// - [`InitError::Exporter`] if the exporter cannot start, including
///   [`StartError::Unreachable`] when an endpoint fails its checks.
/// - [`InitError::SubscriberAlreadySet`] if a global tracing subscriber is
///   already installed.
pub async fn init(config: TelemetryConfig) -> Result<TelemetryGuard, InitError> {
    use tracing_log::AsLog;
    use tracing_subscriber::layer::SubscriberExt;

    let export_traces = config.otlp_traces_endpoint.is_some();
    let export_logs = config.otlp_logs_endpoint.is_some();
    let export_metrics = config.otlp_metrics_endpoint.is_some();

    // Reject zero-duration intervals that would panic in tokio::time::interval.
    if config
        .use_metrics_interval
        .is_some_and(|interval| interval.is_zero())
    {
        return Err(InitError::InvalidConfig("use_metrics_interval must be > 0"));
    }
    if config
        .metrics_flush_interval
        .is_some_and(|interval| interval.is_zero())
    {
        return Err(InitError::InvalidConfig(
            "metrics_flush_interval must be > 0",
        ));
    }

    let (exporter, root_paths) = if export_traces || export_logs || export_metrics {
        let (exporter, root_paths) = TokioExporter::start_checked(
            ExporterConfig {
                traces_url: signal_url(&config.otlp_traces_endpoint, "/v1/traces"),
                logs_url: signal_url(&config.otlp_logs_endpoint, "/v1/logs"),
                metrics_url: signal_url(&config.otlp_metrics_endpoint, "/v1/metrics"),
                headers: config.otlp_headers.clone(),
                compression: config.otlp_compression,
                ..ExporterConfig::default()
            },
            config.limits.clone(),
        )
        .await?;
        (Some(exporter), Some(root_paths))
    } else {
        (None, None)
    };

    let sink: Arc<dyn TelemetrySink> = match &exporter {
        Some(exp) => Arc::new(exp.clone()),
        None => Arc::new(NullSink),
    };

    let mut layer_config = LayerConfig::default();
    layer_config.log_to_stderr = config.log_to_stderr;
    layer_config.export_traces = export_traces;
    layer_config.export_logs = export_logs;
    layer_config.service_name = config.service_name.clone();
    layer_config.service_version = config.service_version.clone();
    layer_config.environment = config.environment.clone();
    layer_config.resource_attributes = config.resource_attributes.clone();
    layer_config.sampling_rate = config.sampling_rate.unwrap_or(1.0);
    layer_config.otlp_log_level = config.otlp_log_level;
    layer_config.span_event_level = config.span_event_level;
    layer_config.max_attribute_value_bytes = config.max_attribute_value_bytes;

    let layer = rolly_tracing::build_layer(&layer_config, sink.clone());

    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))?;
    // The subscriber is installed and cannot be uninstalled. Bridge log
    // records if possible; an existing logger belongs to the application.
    let _ = tracing_log::LogTracer::builder()
        .with_max_level(tracing::level_filters::LevelFilter::current().as_log())
        .init();
    // Only now can a subscriber see the exporter's startup warnings.
    if let Some(root_paths) = root_paths {
        root_paths.warn();
    }

    let (service_name, service_version, environment) = layer_config.resource_identity();
    tracing::info!(
        service.name = service_name,
        service.version = service_version,
        environment,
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
                .unwrap_or(DEFAULT_METRICS_INTERVAL),
        );
        task_handles.push(task);
        Some(state)
    } else {
        None
    };

    Ok(TelemetryGuard::new(exporter, task_handles, metrics_flush))
}

fn signal_url(endpoint: &Option<rolly::OtlpEndpoint>, path: &str) -> Option<String> {
    endpoint.as_ref().map(|endpoint| endpoint.resolve(path))
}
