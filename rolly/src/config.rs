//! Public configuration for the telemetry stack.

mod endpoint;

pub use endpoint::{InvalidOtlpEndpoint, OtlpEndpoint};

use std::time::Duration;

use crate::spool::SpoolConfig;
use crate::{constants, OtlpHeaders};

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

/// Minimum severity for OTLP log records, independent of the logging frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LogLevel {
    /// Disable OTLP log records.
    Off,
    /// Export only errors.
    Error,
    /// Export warnings and errors.
    Warn,
    /// Export informational records, warnings and errors.
    #[default]
    Info,
    /// Export debug records and above.
    Debug,
    /// Export all severities.
    Trace,
}

/// Default for `max_attribute_value_bytes`.
pub const DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES: usize = 32 * 1024;

/// Configuration shared by the telemetry frontend and exporter.
///
/// This type lives in core so applications can build one configuration without
/// depending on a particular subscriber. Core stores the capture settings as
/// data; the tracing frontend implements stderr filtering, trace sampling and
/// field truncation. Core itself installs no subscriber and reads no `RUST_LOG`.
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
    /// Service name exported as `service.name`.
    pub service_name: String,
    /// Service version exported as `service.version`.
    pub service_version: String,
    /// Deployment reported as `deployment.environment.name`.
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
    /// Deterministic sampling rate for local roots. Explicitly accepted remote
    /// parents supply the sampling decision even at rate zero. Log and metric
    /// export are independent of this setting.
    /// Defaults to 1.0 (no sampling) if None.
    pub sampling_rate: Option<f64>,
    /// Custom OTel resource attributes. The last value for a key wins;
    /// custom values can override generated resource attributes.
    pub resource_attributes: Vec<(String, String)>,
    /// HTTP headers sent with every OTLP request, for all three signals, such
    /// as an API key for a hosted backend. Header values are never logged.
    pub otlp_headers: OtlpHeaders,
    /// Compression for OTLP request bodies. Defaults to none.
    pub otlp_compression: Compression,
    /// Minimum severity for OTLP log records. Defaults to [`LogLevel::Info`].
    /// Does not change stderr output or span sampling.
    pub otlp_log_level: LogLevel,
    /// Minimum severity for events attached to sampled spans, independent of
    /// log export. By default capture all levels, except at local sampling rate
    /// zero where only events enabled for OTLP logs are considered. Set to
    /// `Some(LogLevel::Trace)` for all remote span events even at zero rate;
    /// this enables field evaluation even outside sampled spans.
    pub span_event_level: Option<LogLevel>,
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
            resource_attributes: Vec::new(),
            otlp_headers: OtlpHeaders::new(),
            otlp_compression: Compression::None,
            otlp_log_level: LogLevel::Info,
            span_event_level: None,
            max_attribute_value_bytes: DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES,
            limits: ExporterLimits::default(),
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
