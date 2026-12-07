pub mod constants;
pub mod metrics;
pub(crate) mod otlp_layer;
pub(crate) mod otlp_log;
pub(crate) mod otlp_metrics;
pub(crate) mod otlp_trace;
pub(crate) mod proto;
/// On-disk spool that keeps telemetry while the OTLP collector is unreachable.
///
/// A low-level building block for the runtime crates (`rolly-tokio`,
/// `rolly-monoio`); applications do not use it directly.
pub mod spool;
pub mod trace_id;
pub(crate) mod use_metrics;

pub use metrics::{counter, gauge, histogram, Counter, Gauge, Histogram, MetricsRegistry};
pub use use_metrics::UseMetricsState;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use otlp_layer::OtlpLayer;
use tracing_subscriber::{fmt, EnvFilter, Layer};

// ── Drop counter ────────────────────────────────────────────────────────

/// Global counter for telemetry messages dropped by exporter admission limits.
///
/// Shared across all exporter implementations (tokio, monoio, etc.).
static DROPPED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Increment the global telemetry drop counter.
///
/// Called by exporter implementations when a message is dropped
/// due to backpressure.
pub fn increment_dropped_total() {
    add_dropped_total(1);
}

/// Add `count` to the global telemetry drop counter.
pub fn add_dropped_total(count: u64) {
    DROPPED_TOTAL.fetch_add(count, Ordering::Relaxed);
}

/// Return the total number of telemetry messages dropped by exporter admission limits:
/// the memory budget, and a disk spool's limits (data it deletes when full or expired,
/// and batches larger than its `max_bytes`). Batches held back from an unavailable
/// endpoint that cannot be written to disk count too.
/// Does not count coalesced cumulative snapshots or failed HTTP delivery, including a
/// batch whose upload failed and whose disk write then failed.
pub fn telemetry_dropped_total() -> u64 {
    DROPPED_TOTAL.load(Ordering::Relaxed)
}

// ── BackpressureStrategy ────────────────────────────────────────────────

/// Configures behavior when the telemetry channel is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum BackpressureStrategy {
    /// Drop the message and increment `telemetry_dropped_total()`. Non-blocking.
    #[default]
    Drop,
}

// ── TelemetrySink ───────────────────────────────────────────────────────

/// Sink for encoded OTLP protobuf payloads.
///
/// This is the single transport boundary for all three OTLP signals.
/// `OtlpLayer` calls `send_traces()` / `send_logs()` from tracing layer
/// callbacks on the application's hot path. The runtime-owned metrics
/// aggregation loop calls `send_metrics()`.
///
/// Implementations must be non-blocking. If the underlying channel is
/// full, the payload should be dropped silently.
pub trait TelemetrySink: Send + Sync + 'static {
    /// Send encoded `ExportTraceServiceRequest` protobuf bytes.
    fn send_traces(&self, data: Vec<u8>);
    /// Send encoded `ExportLogsServiceRequest` protobuf bytes.
    fn send_logs(&self, data: Vec<u8>);
    /// Send encoded `ExportMetricsServiceRequest` protobuf bytes.
    fn send_metrics(&self, data: Vec<u8>);
}

/// No-op sink that discards all telemetry data.
///
/// Useful for stderr-only setups, CLI tools, or tests where no OTLP
/// export is needed.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSink;

impl TelemetrySink for NullSink {
    fn send_traces(&self, _data: Vec<u8>) {}
    fn send_logs(&self, _data: Vec<u8>) {}
    fn send_metrics(&self, _data: Vec<u8>) {}
}

// ── Configuration ───────────────────────────────────────────────────────

/// Configuration for the telemetry stack.
///
/// Construct with struct literal + `..Default::default()` to be forward-compatible
/// when new fields are added:
///
/// ```ignore
/// let config = TelemetryConfig {
///     service_name: "my-service".into(),
///     service_version: "0.1.0".into(),
///     otlp_traces_endpoint: Some("http://collector:4318".into()),
///     ..Default::default()
/// };
/// ```
#[derive(Debug, Clone)]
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

/// Build telemetry layers without installing a global subscriber.
///
/// Returns a composed tracing layer that the caller adds to their own
/// subscriber registry. The caller owns `.init()` / `.try_init()`.
///
/// This does NOT install a global subscriber, spawn any tasks, or touch
/// global state. Use this when you need to compose rolly's layers with
/// your own.
pub fn build_layer(
    config: &LayerConfig,
    sink: Arc<dyn TelemetrySink>,
) -> impl tracing_subscriber::Layer<tracing_subscriber::Registry> {
    // EnvFilter scoped to fmt_layer only — does not affect OTLP export.
    // OTLP filtering is controlled by sampling_rate, not RUST_LOG.
    let filtered_fmt = if config.log_to_stderr {
        let env_filter =
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        let fmt_layer = fmt::layer()
            .json()
            .with_target(true)
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(std::io::stderr)
            .with_filter(env_filter);
        Some(fmt_layer)
    } else {
        None
    };

    let sampling_rate = config.sampling_rate.clamp(0.0, 1.0);
    // Always install OtlpLayer so on_new_span populates SpanFields,
    // which exemplar capture needs even in metrics-only setups.
    // on_close/on_event check export_traces/export_logs and return early.
    let otlp_layer = Some(OtlpLayer::new(otlp_layer::OtlpLayerConfig {
        sink,
        service_name: &config.service_name,
        service_version: &config.service_version,
        environment: &config.environment,
        resource_attributes: &config.resource_attributes,
        export_traces: config.export_traces,
        export_logs: config.export_logs,
        sampling_rate,
        scope_name: &config.scope_name,
        scope_version: &config.scope_version,
    }));

    Layer::and_then(filtered_fmt, otlp_layer)
}

// ── Metrics export ──────────────────────────────────────────────────────

/// Configuration for metrics export encoding.
///
/// Typically constructed by the runtime crates, not by end users.
#[derive(Debug, Clone)]
pub struct MetricsExportConfig {
    /// Service name, version, environment, plus any custom attributes.
    /// Converted to OTel KeyValue internally.
    pub service_name: String,
    pub service_version: String,
    pub environment: String,
    pub resource_attributes: Vec<(String, String)>,
    /// Instrumentation scope name.
    pub scope_name: String,
    /// Instrumentation scope version.
    pub scope_version: String,
}

/// Collect current metric snapshots and encode as OTLP protobuf.
///
/// Returns the encoded `ExportMetricsServiceRequest` bytes, ready to
/// pass to `TelemetrySink::send_metrics()`. Returns `None` if the global
/// registry contains no recorded series. Values are cumulative from the
/// registry's creation.
pub fn collect_and_encode_metrics(config: &MetricsExportConfig) -> Option<Vec<u8>> {
    collect_and_encode_registry(metrics::global_registry(), config)
}

/// Collect and OTLP-encode a full cumulative snapshot of an app-owned registry.
pub fn collect_and_encode_registry(
    registry: &MetricsRegistry,
    config: &MetricsExportConfig,
) -> Option<Vec<u8>> {
    use otlp_trace::{AnyValue, KeyValue};

    let snapshots = registry.collect();
    if snapshots.is_empty() {
        return None;
    }

    let mut resource_attrs = vec![
        KeyValue {
            key: "service.name".to_string(),
            value: AnyValue::String(config.service_name.clone()),
        },
        KeyValue {
            key: "service.version".to_string(),
            value: AnyValue::String(config.service_version.clone()),
        },
        KeyValue {
            key: "deployment.environment".to_string(),
            value: AnyValue::String(config.environment.clone()),
        },
    ];
    for (k, v) in &config.resource_attributes {
        resource_attrs.push(KeyValue {
            key: k.clone(),
            value: AnyValue::String(v.clone()),
        });
    }

    Some(otlp_metrics::encode_export_metrics_request(
        &resource_attrs,
        &config.scope_name,
        &config.scope_version,
        &snapshots,
        registry.start_time_unix_nano(),
        otlp_layer::now_nanos(),
    ))
}

/// Poll USE metrics once.
///
/// Reads `/proc/self/stat` and `/proc/self/statm` synchronously, updates
/// `state`, and emits metric-shaped `tracing::info!` events. The caller
/// owns scheduling. Only meaningful on Linux; returns immediately on
/// other platforms.
pub fn collect_use_metrics(state: &mut UseMetricsState) {
    use_metrics::poll_once(state);
}

// ── Bench internals ─────────────────────────────────────────────────────

#[cfg(feature = "_bench")]
#[doc(hidden)]
pub mod bench {
    pub use crate::metrics::{
        counter, gauge, global_registry, histogram, Attrs, Counter, CounterDataPoint, Exemplar,
        ExemplarValue, Gauge, GaugeDataPoint, Histogram, HistogramDataPoint, MetricSnapshot,
        MetricsRegistry,
    };
    pub fn should_sample(trace_id: [u8; 16], sampling_rate: f64) -> bool {
        crate::otlp_layer::should_sample(trace_id, sampling_rate)
    }
    pub use crate::otlp_layer::{OtlpLayer, OtlpLayerConfig};
    pub use crate::otlp_log::{encode_export_logs_request, LogData, SeverityNumber};
    pub use crate::otlp_metrics::encode_export_metrics_request;
    pub use crate::otlp_trace::{
        encode_export_trace_request, encode_key_value, encode_resource, AnyValue, KeyValue,
        SpanData, SpanKind, SpanStatus, StatusCode,
    };
    pub use crate::proto::{encode_message_field, encode_message_field_in_place};
    pub use crate::trace_id::{generate_span_id, generate_trace_id, hex_encode};
    pub use crate::BackpressureStrategy;

    #[allow(clippy::result_unit_err)]
    pub fn hex_to_bytes_16(s: &str) -> Result<[u8; 16], ()> {
        crate::otlp_layer::hex_to_bytes_16(s)
    }

    // Thin wrappers for pub(crate) proto functions
    pub fn encode_varint_field(buf: &mut Vec<u8>, field: u32, val: u64) {
        crate::proto::encode_varint_field(buf, field, val);
    }
    pub fn encode_string_field(buf: &mut Vec<u8>, field: u32, s: &str) {
        crate::proto::encode_string_field(buf, field, s);
    }
    pub fn encode_bytes_field(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
        crate::proto::encode_bytes_field(buf, field, data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_with_none_endpoint_does_not_panic() {
        let _config = TelemetryConfig {
            service_name: "test-service".into(),
            service_version: "0.0.1".into(),
            log_to_stderr: false,
            ..Default::default()
        };
    }

    #[test]
    fn telemetry_dropped_total_is_callable() {
        let _count = telemetry_dropped_total();
    }

    #[test]
    fn null_sink_accepts_data() {
        let sink: Box<dyn TelemetrySink> = Box::new(NullSink);
        sink.send_traces(vec![1, 2, 3]);
        sink.send_logs(vec![4, 5, 6]);
        sink.send_metrics(vec![7, 8, 9]);
    }
}
