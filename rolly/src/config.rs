//! Public configuration for the telemetry stack and tracing layers.

mod endpoint;
mod env;

pub use endpoint::{InvalidOtlpEndpoint, OtlpEndpoint};

use std::time::Duration;

use crate::{constants, BackpressureStrategy, OtlpHeaders};

/// Compression applied to OTLP/HTTP request bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Compression {
    /// Send bodies uncompressed.
    #[default]
    None,
    /// Gzip bodies and send `Content-Encoding: gzip`.
    Gzip,
}

/// Configuration for the telemetry stack.
///
/// Start from [`Self::default`] or [`Self::from_env`], then assign any
/// fields you want to override:
///
/// ```
/// use rolly::TelemetryConfig;
///
/// let mut config = TelemetryConfig::default();
/// config.service_name = "my-service".into();
/// config.service_version = "0.1.0".into();
/// config.otlp_traces_endpoint = Some(rolly::OtlpEndpoint::base("http://collector:4318"));
/// ```
///
/// Even struct update syntax requires the full struct definition, so it
/// cannot be used from another crate:
///
/// ```compile_fail,E0639
/// use rolly::TelemetryConfig;
///
/// let config = TelemetryConfig {
///     service_name: "my-service".into(),
///     ..TelemetryConfig::default()
/// };
/// ```
///
/// The `Debug` output shows header names but not their values.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TelemetryConfig {
    pub service_name: String,
    pub service_version: String,
    pub environment: String,
    /// OTLP/HTTP endpoint for traces. `None` disables trace export.
    pub otlp_traces_endpoint: Option<OtlpEndpoint>,
    /// OTLP/HTTP endpoint for logs. `None` disables log export.
    pub otlp_logs_endpoint: Option<OtlpEndpoint>,
    /// OTLP/HTTP endpoint for metrics. `None` disables metrics export.
    pub otlp_metrics_endpoint: Option<OtlpEndpoint>,
    /// Whether to emit JSON-formatted logs to stderr.
    pub log_to_stderr: bool,
    /// Polling interval for USE metrics (cpu, memory) from `/proc/self/stat`.
    /// If None, USE metrics collection is disabled.
    /// Only active on Linux; no-op on other platforms.
    pub use_metrics_interval: Option<Duration>,
    /// How often to flush aggregated metrics to the OTLP endpoint.
    /// Defaults to 60 seconds if None.
    pub metrics_flush_interval: Option<Duration>,
    /// Probabilistic trace sampling rate: 1.0 = export all traces, 0.01 = export 1%.
    /// Sampling is deterministic based on trace_id, so the same trace always gets the
    /// same decision across services. Log and metric export are independent of this setting.
    /// Defaults to 1.0 (no sampling) if None.
    pub sampling_rate: Option<f64>,
    /// What to do when the export channel is full.
    /// Defaults to `BackpressureStrategy::Drop`.
    pub backpressure_strategy: BackpressureStrategy,
    /// Custom OTel resource attributes. The last value for a key wins;
    /// custom values can override generated resource attributes.
    pub resource_attributes: Vec<(String, String)>,
    /// HTTP headers sent with every OTLP request, for all three signals, such
    /// as an API key for a hosted backend. Header values are never logged.
    pub otlp_headers: OtlpHeaders,
    /// Compression for OTLP request bodies. Defaults to none.
    pub otlp_compression: Compression,
}

impl TelemetryConfig {
    /// The defaults, overridden by the standard OpenTelemetry environment
    /// variables that are set and not empty:
    ///
    /// | Variable | Sets |
    /// |----------|------|
    /// | `OTEL_SERVICE_NAME` | `service_name` |
    /// | `OTEL_RESOURCE_ATTRIBUTES` | `service.name`, `service.version` and `deployment.environment.name` (or `deployment.environment`) set the matching fields; other keys go to `resource_attributes` |
    /// | `OTEL_EXPORTER_OTLP_ENDPOINT` | the base URL for all three signals; appends their `/v1/...` paths |
    /// | `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `_LOGS_`, `_METRICS_` | the full URL of one signal, used as-is |
    /// | `OTEL_EXPORTER_OTLP_HEADERS` | `otlp_headers` |
    /// | `OTEL_EXPORTER_OTLP_COMPRESSION` | `otlp_compression`: `gzip` or `none` |
    ///
    /// Endpoints must be `http://` or `https://` URLs with a host and no
    /// fragment. A query is preserved, including when a signal path is
    /// appended to a base URL.
    ///
    /// Lists use the OpenTelemetry format: `key1=value1,key2=value2`, with
    /// percent-encoded values. A signal-specific endpoint overrides the
    /// generic one, and `OTEL_SERVICE_NAME` overrides `service.name`.
    /// Without an endpoint variable, export stays off.
    ///
    /// Invalid values are ignored with a warning on stderr that never
    /// includes a header value or an endpoint URL. So are variables rolly does not support:
    /// a protocol other than `http/protobuf`, signal-specific headers or
    /// compression, and timeouts (use the Tokio exporter's
    /// `ExporterLimits::export_timeout` instead).
    ///
    /// To override environment settings, assign fields after calling this method:
    ///
    /// ```
    /// use rolly::TelemetryConfig;
    ///
    /// let mut config = TelemetryConfig::from_env();
    /// config.service_version = "1.2.3".into();
    /// ```
    pub fn from_env() -> Self {
        let (config, warnings) = env::read(|name| std::env::var(name).ok());
        for warning in warnings {
            eprintln!("rolly: {warning}");
        }
        config
    }
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            service_name: constants::defaults::SERVICE_NAME.to_string(),
            service_version: constants::defaults::SERVICE_VERSION.to_string(),
            environment: constants::defaults::ENVIRONMENT.to_string(),
            otlp_traces_endpoint: None,
            otlp_logs_endpoint: None,
            otlp_metrics_endpoint: None,
            log_to_stderr: true,
            use_metrics_interval: None,
            metrics_flush_interval: None,
            sampling_rate: None,
            backpressure_strategy: BackpressureStrategy::Drop,
            resource_attributes: Vec::new(),
            otlp_headers: OtlpHeaders::new(),
            otlp_compression: Compression::None,
        }
    }
}

/// Configuration for building telemetry layers.
///
/// Start from [`Self::default`] and assign the fields you want to override.
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let config = rolly::LayerConfig { export_logs: false, ..rolly::LayerConfig::default() };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LayerConfig {
    /// Whether to emit JSON-formatted logs to stderr.
    pub log_to_stderr: bool,
    /// Whether to export traces via the sink.
    pub export_traces: bool,
    /// Whether to export logs via the sink.
    pub export_logs: bool,
    /// Service name for OTLP resource attributes.
    pub service_name: String,
    /// Service version for OTLP resource attributes.
    pub service_version: String,
    /// Deployment environment for OTLP resource attributes.
    pub environment: String,
    /// Custom resource attributes. The last value for a key wins;
    /// custom values can override generated resource attributes.
    pub resource_attributes: Vec<(String, String)>,
    /// Probabilistic trace sampling rate (0.0–1.0). Defaults to 1.0.
    /// Does not affect OTLP log export.
    pub sampling_rate: f64,
    /// Instrumentation scope name in exported OTLP data.
    pub scope_name: String,
    /// Instrumentation scope version.
    pub scope_version: String,
}

impl LayerConfig {
    /// Effective `(service.name, service.version, deployment.environment.name)`
    /// used by the OTLP layer. The last custom value for a canonical key overrides
    /// its corresponding field. The legacy `deployment.environment` key is an
    /// independent custom attribute, not an alias in programmatic configuration.
    pub fn resource_identity(&self) -> (&str, &str, &str) {
        let [name, version, environment] = crate::resource::identity(
            [&self.service_name, &self.service_version, &self.environment],
            &self.resource_attributes,
        );
        (name, version, environment)
    }
}

impl Default for LayerConfig {
    fn default() -> Self {
        Self {
            log_to_stderr: false,
            export_traces: true,
            export_logs: true,
            service_name: constants::defaults::SERVICE_NAME.to_string(),
            service_version: constants::defaults::SERVICE_VERSION.to_string(),
            environment: constants::defaults::ENVIRONMENT.to_string(),
            resource_attributes: Vec::new(),
            sampling_rate: 1.0,
            scope_name: constants::scope::DEFAULT_NAME.to_string(),
            scope_version: constants::scope::DEFAULT_VERSION.to_string(),
        }
    }
}
