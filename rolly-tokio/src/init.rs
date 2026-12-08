use std::sync::Arc;

#[cfg(target_os = "linux")]
use rolly::UseMetricsState;
use rolly::{LayerConfig, NullSink, TelemetryConfig, TelemetrySink};

#[cfg(target_os = "linux")]
use crate::metrics_export::spawn_periodic;
use crate::metrics_export::{metrics_encoding_config, MetricsFlushState, DEFAULT_METRICS_INTERVAL};
use crate::{ExporterConfig, ExporterLimits, StartError, TelemetryGuard, TokioExporter};

/// Errors returned by [`try_init_global`].
#[derive(Debug)]
#[non_exhaustive]
pub enum InitError {
    /// A global tracing subscriber is already set. The cause uses the
    /// `tracing-subscriber` 0.3 API.
    SubscriberAlreadySet(tracing_subscriber::util::TryInitError),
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

/// `error` and each of its causes, joined with `: `.
pub(crate) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        text.push_str(": ");
        text.push_str(&error.to_string());
        cause = error.source();
    }
    text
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
            TelemetryGuard::new(None, Vec::new(), None)
        }
        Err(e) => panic!("failed to initialize telemetry: {}", error_chain(&e)),
    }
}

/// Same as [`init_global_once`], but returns an error instead of panicking.
///
/// # Errors
///
/// Returns [`InitError::InvalidConfig`] for zero global collection intervals,
/// [`InitError::Exporter`] if the exporter cannot start, or
/// [`InitError::SubscriberAlreadySet`] if a global tracing subscriber is
/// already installed.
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

    let exporter = if export_traces || export_logs || export_metrics {
        Some(TokioExporter::start_with_limits(
            ExporterConfig {
                traces_url: signal_url(&config.otlp_traces_endpoint, "/v1/traces"),
                logs_url: signal_url(&config.otlp_logs_endpoint, "/v1/logs"),
                metrics_url: signal_url(&config.otlp_metrics_endpoint, "/v1/metrics"),
                backpressure_strategy: config.backpressure_strategy,
                headers: config.otlp_headers.clone(),
                compression: config.otlp_compression,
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

    let mut layer_config = LayerConfig::default();
    layer_config.log_to_stderr = config.log_to_stderr;
    layer_config.export_traces = export_traces;
    layer_config.export_logs = export_logs;
    layer_config.service_name = config.service_name.clone();
    layer_config.service_version = config.service_version.clone();
    layer_config.environment = config.environment.clone();
    layer_config.resource_attributes = config.resource_attributes.clone();
    layer_config.sampling_rate = config.sampling_rate.unwrap_or(1.0);

    let layer = rolly::build_layer(&layer_config, sink.clone());

    tracing_subscriber::registry().with(layer).try_init()?;

    // A custom resource attribute overrides the generated one on the wire
    // (the last value wins), so log what is actually sent.
    let sent = |key: &str, generated: &'_ str| -> String {
        config
            .resource_attributes
            .iter()
            .rev()
            .find(|(custom, _)| custom == key)
            .map_or(generated, |(_, value)| value.as_str())
            .to_owned()
    };
    tracing::info!(
        service.name = sent("service.name", &layer_config.service_name),
        service.version = sent("service.version", &layer_config.service_version),
        environment = sent(
            rolly::constants::resource::DEPLOYMENT_ENVIRONMENT_NAME,
            &layer_config.environment
        ),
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
