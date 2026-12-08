//! Public configuration for the telemetry stack and tracing layers.

mod env;

use std::fmt;
use std::time::Duration;

use crate::{constants, BackpressureStrategy};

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
/// Construct with struct literal + `..Default::default()` to be forward-compatible
/// when new fields are added:
///
/// ```
/// use rolly::TelemetryConfig;
///
/// let config = TelemetryConfig {
///     service_name: "my-service".into(),
///     service_version: "0.1.0".into(),
///     otlp_traces_endpoint: Some("http://collector:4318".into()),
///     ..Default::default()
/// };
/// ```
///
/// The `Debug` output shows header names but not their values.
#[derive(Clone)]
pub struct TelemetryConfig {
    pub service_name: String,
    pub service_version: String,
    pub environment: String,
    /// OTLP HTTP endpoint for traces (e.g. "http://jaeger:4318").
    /// If None, trace export is disabled.
    pub otlp_traces_endpoint: Option<String>,
    /// OTLP HTTP endpoint for logs (e.g. "http://vector:4318").
    /// If None, log export is disabled. Can differ from traces endpoint.
    pub otlp_logs_endpoint: Option<String>,
    /// OTLP HTTP endpoint for metrics (e.g. "http://vector:4318").
    /// If None, metrics export is disabled.
    pub otlp_metrics_endpoint: Option<String>,
    /// Whether to emit JSON-formatted logs to stderr.
    pub log_to_stderr: bool,
    /// Polling interval for USE metrics (cpu, memory) from `/proc/self/stat`.
    /// If None, USE metrics collection is disabled.
    /// Only active on Linux; no-op on other platforms.
    pub use_metrics_interval: Option<Duration>,
    /// How often to flush aggregated metrics to the OTLP endpoint.
    /// Defaults to 10 seconds if None.
    pub metrics_flush_interval: Option<Duration>,
    /// Probabilistic trace sampling rate: 1.0 = export all traces, 0.01 = export 1%.
    /// Sampling is deterministic based on trace_id, so the same trace always gets the
    /// same decision across services. Metrics are never sampled.
    /// Defaults to 1.0 (no sampling) if None.
    pub sampling_rate: Option<f64>,
    /// What to do when the export channel is full.
    /// Defaults to `BackpressureStrategy::Drop`.
    pub backpressure_strategy: BackpressureStrategy,
    /// Custom OTel resource attributes appended after the standard three
    /// (service.name, service.version, deployment.environment).
    pub resource_attributes: Vec<(String, String)>,
    /// HTTP headers sent with every OTLP request, for all three signals, such
    /// as an API key for a hosted backend. Header values are never logged.
    pub otlp_headers: Vec<(String, String)>,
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
    /// | `OTEL_EXPORTER_OTLP_ENDPOINT` | the endpoint of all three signals |
    /// | `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `_LOGS_`, `_METRICS_` | the endpoint of one signal; must end in `/v1/traces`, `/v1/logs` or `/v1/metrics` |
    /// | `OTEL_EXPORTER_OTLP_HEADERS` | `otlp_headers` |
    /// | `OTEL_EXPORTER_OTLP_COMPRESSION` | `otlp_compression`: `gzip` or `none` |
    ///
    /// Endpoints must be `http://` or `https://` URLs with a host, an
    /// optional port and path, and no query or fragment: rolly appends the
    /// signal path to them.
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
    /// Settings in code take precedence when written after it:
    ///
    /// ```
    /// use rolly::TelemetryConfig;
    ///
    /// let config = TelemetryConfig {
    ///     service_version: "1.2.3".into(),
    ///     ..TelemetryConfig::from_env()
    /// };
    /// ```
    pub fn from_env() -> Self {
        let (config, warnings) = env::read(|name| std::env::var(name).ok());
        for warning in warnings {
            eprintln!("rolly: {warning}");
        }
        config
    }
}

impl fmt::Debug for TelemetryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryConfig")
            .field("service_name", &self.service_name)
            .field("service_version", &self.service_version)
            .field("environment", &self.environment)
            .field("otlp_traces_endpoint", &self.otlp_traces_endpoint)
            .field("otlp_logs_endpoint", &self.otlp_logs_endpoint)
            .field("otlp_metrics_endpoint", &self.otlp_metrics_endpoint)
            .field("log_to_stderr", &self.log_to_stderr)
            .field("use_metrics_interval", &self.use_metrics_interval)
            .field("metrics_flush_interval", &self.metrics_flush_interval)
            .field("sampling_rate", &self.sampling_rate)
            .field("backpressure_strategy", &self.backpressure_strategy)
            .field("resource_attributes", &self.resource_attributes)
            .field("otlp_headers", &RedactedHeaders(&self.otlp_headers))
            .field("otlp_compression", &self.otlp_compression)
            .finish()
    }
}

/// Formats headers as `{name: "<redacted>"}`: values often hold credentials.
struct RedactedHeaders<'a>(&'a [(String, String)]);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(name, _)| (name, "<redacted>")))
            .finish()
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
            otlp_headers: Vec::new(),
            otlp_compression: Compression::None,
        }
    }
}

/// Configuration for building telemetry layers.
#[derive(Debug, Clone)]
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
    /// Custom resource attributes.
    pub resource_attributes: Vec<(String, String)>,
    /// Probabilistic trace sampling rate (0.0–1.0). Defaults to 1.0.
    pub sampling_rate: f64,
    /// Instrumentation scope name in exported OTLP data.
    pub scope_name: String,
    /// Instrumentation scope version.
    pub scope_version: String,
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

#[cfg(test)]
mod tests;
