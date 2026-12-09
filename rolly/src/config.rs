//! Public configuration for the telemetry stack and tracing layers.

mod endpoint;

pub use endpoint::{InvalidOtlpEndpoint, OtlpEndpoint};

use std::time::Duration;

use crate::spool::SpoolConfig;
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

/// Severity threshold for OTLP log records (`INFO` by default in Rolly configs).
/// Use `OFF` to disable log records without disabling spans or stderr output.
pub use tracing::level_filters::LevelFilter as LogLevel;

/// Default for `max_attribute_value_bytes`.
const DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES: usize = 32 * 1024;

/// Configuration for the telemetry stack.
///
/// Start from [`Self::default`], then assign any fields you want to
/// override. rolly never reads environment variables or config files, except
/// that `RUST_LOG` filters the JSON output on stderr (`log_to_stderr`): load
/// settings from wherever your application keeps them and assign them here.
/// The README shows how to read the standard `OTEL_*` variables.
///
/// ```
/// use rolly::{OtlpEndpoint, TelemetryConfig};
///
/// let mut config = TelemetryConfig::default();
/// config.service_name = "my-service".into();
/// config.service_version = "0.1.0".into();
/// config.otlp_traces_endpoint = Some(OtlpEndpoint::base("http://collector:4318"));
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
    /// Minimum severity for OTLP log records. Defaults to [`LogLevel::INFO`].
    /// Does not affect stderr, traces, or events attached to spans.
    pub otlp_log_level: LogLevel,
    /// Longest string value exported from application fields, in bytes:
    /// attribute values, log bodies, span event names and status messages.
    /// Longer values are cut at a character boundary. Defaults to 32 KiB.
    pub max_attribute_value_bytes: usize,
    /// Startup checks, memory budgets, export deadline and the opt-in disk
    /// spool.
    pub limits: ExporterLimits,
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
            otlp_log_level: LogLevel::INFO,
            max_attribute_value_bytes: DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES,
            limits: ExporterLimits::default(),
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
    /// Minimum severity for OTLP log records. Defaults to [`LogLevel::INFO`].
    /// Does not affect stderr, traces, or events attached to spans.
    pub otlp_log_level: LogLevel,
    /// Longest string value exported from application fields, in bytes:
    /// attribute values, log bodies, span event names and status messages.
    /// Longer values are cut at a character boundary. Defaults to 32 KiB.
    pub max_attribute_value_bytes: usize,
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
            otlp_log_level: LogLevel::INFO,
            max_attribute_value_bytes: DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES,
            scope_name: constants::scope::DEFAULT_NAME.to_string(),
            scope_version: constants::scope::DEFAULT_VERSION.to_string(),
        }
    }
}

/// Startup checks, memory budgets and delivery deadline for the exporter.
///
/// Start from [`Self::default`] and assign the limits you want to override.
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let limits = rolly::ExporterLimits { disk: None, ..rolly::ExporterLimits::default() };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExporterLimits {
    /// Longest time starting the exporter waits for every configured
    /// endpoint to pass its checks (a connection, TLS for `https`, and an
    /// empty OTLP export answered with HTTP 200), retrying transient
    /// failures. Defaults to 10
    /// seconds.
    pub startup_timeout: Duration,
    /// Memory for traces, logs and caller-supplied metrics, covering queued
    /// payloads and uploads in flight. Each payload is charged its size plus
    /// 64 bytes. When full, the oldest queued payloads are dropped; uploads in
    /// flight use at most half. Batch assembly may briefly use one extra copy
    /// of a batch. Replays from the disk spool are not covered: each signal
    /// replays one request at a time, of up to 1 MiB or one spooled batch.
    pub max_buffered_bytes: usize,
    /// Maximum size of each full cumulative snapshot. At most one is pending
    /// and one is in flight, with a separate budget from ordinary payloads.
    pub max_metrics_snapshot_bytes: usize,
    /// Largest request body sent to a collector, before compression.
    /// Batches and disk replays are cut to fit, except that a single batch
    /// spooled under a larger limit is replayed whole; a single payload or
    /// snapshot larger than this is dropped and counted, with one warning. Defaults
    /// to 4 MiB, the default gRPC limit of the OpenTelemetry Collector; set
    /// it to your collector's or vendor's limit. Must be nonzero.
    pub max_request_bytes: usize,
    /// Maximum time spent on one export, including compression, all attempts
    /// and delays. Must be nonzero and at most one hour.
    pub export_timeout: Duration,
    /// Total time for shutdown, including queued and in-flight work. Defaults
    /// to 5 seconds. Must be nonzero and at most one hour.
    pub shutdown_timeout: Duration,
    /// Opt-in disk spool. Batches that fail because the collector looks
    /// unavailable or does not answer are kept on disk, within a size and age
    /// limit that drops the oldest data first, and are replayed once the
    /// collector answers. Cumulative metric snapshots are never spooled, and
    /// the standalone metrics exporter ignores this.
    pub disk: Option<SpoolConfig>,
}

impl Default for ExporterLimits {
    fn default() -> Self {
        Self {
            startup_timeout: Duration::from_secs(10),
            max_buffered_bytes: 8 * 1024 * 1024,
            max_metrics_snapshot_bytes: 4 * 1024 * 1024,
            max_request_bytes: 4 * 1024 * 1024,
            export_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(5),
            disk: None,
        }
    }
}
