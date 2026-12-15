//! Runtime-independent telemetry core: OTLP encoding, metrics, and the
//! disk spool. Independent of any logging or tracing library: `rolly-tracing`
//! captures spans and events from `tracing`, and `rolly-tokio` exports.

#![warn(missing_docs)]

mod ack;
mod config;
pub mod constants;
mod envelope;
mod headers;
pub mod metrics;
mod metrics_export;
mod otlp_common;
pub(crate) mod otlp_log;
pub(crate) mod otlp_metrics;
pub(crate) mod otlp_trace;
pub(crate) mod proto;
mod resource;
/// On-disk spool that keeps telemetry while the OTLP collector is unreachable.
///
/// `rolly-tokio` uses this low-level storage API; applications normally configure
/// it through [`ExporterLimits::disk`].
pub mod spool;
mod trace_context;
mod trace_id;
pub(crate) mod use_metrics;

pub use config::{
    Compression, ExporterLimits, InvalidOtlpEndpoint, LogLevel, OtlpEndpoint, TelemetryConfig,
};
pub use headers::{InvalidOtlpHeaders, OtlpHeaders};
pub use metrics::{
    counter, gauge, histogram, Counter, Gauge, Histogram, InstrumentOptions, MetricsRegistry,
};
pub use metrics_export::{
    collect_and_encode_metrics, collect_and_encode_registry, MetricsExportConfig,
};

pub use trace_context::TraceContext;
pub use use_metrics::{collect_use_metrics, UseMetricsState};

use std::sync::atomic::{AtomicU64, Ordering};

// ── Drop counter ────────────────────────────────────────────────────────

/// Global counter for telemetry messages dropped by exporter admission limits.
///
/// Shared by producers and exporters in this process.
static DROPPED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Return the total number of telemetry messages dropped by exporter admission limits:
/// the memory budget, and a disk spool's limits (data it deletes when full or expired,
/// and batches larger than its `max_bytes`). Batches held back from an unavailable
/// endpoint that cannot be written to disk count too.
/// Does not count coalesced cumulative snapshots or failed HTTP delivery, including a
/// batch whose upload failed and whose disk write then failed.
pub fn telemetry_dropped_total() -> u64 {
    DROPPED_TOTAL.load(Ordering::Relaxed)
}

// ── TelemetrySink ───────────────────────────────────────────────────────

/// Sink for encoded OTLP protobuf payloads.
///
/// This is the single transport boundary for all three OTLP signals.
/// Instrumentation such as `rolly-tracing`'s layer calls `send_traces()` /
/// `send_logs()` on the application's hot path. The runtime-owned metrics
/// aggregation loop calls `send_metrics_snapshot()`.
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

    /// Send a full cumulative metrics request that supersedes the previous
    /// snapshot on this sink. Use [`Self::send_metrics`] for deltas, partial
    /// requests or independent streams. By default snapshots are forwarded
    /// unchanged to [`Self::send_metrics`].
    fn send_metrics_snapshot(&self, data: Vec<u8>) {
        self.send_metrics(data);
    }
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

// ── Internals shared by the rolly crates ────────────────────────────────

/// Not public API and not covered by semver. The rolly crates pin each
/// other's exact versions and use these to build OTLP data.
#[doc(hidden)]
pub mod __private {
    use super::{Ordering, DROPPED_TOTAL};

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

    pub use crate::ack::{parse as parse_ack, Ack, MAX_RESPONSE_BYTES};
    pub use crate::config::DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES;
    pub use crate::envelope::{merge_requests, Envelope};
    pub use crate::otlp_common::{AnyValue, KeyValue};
    pub use crate::otlp_log::{LogData, SeverityNumber};
    pub use crate::otlp_trace::{SpanData, SpanEvent, SpanKind, SpanStatus, StatusCode};
    pub use crate::resource::{identity, resource_attributes};
    pub use crate::trace_context::{into_tracestate, local_context};
    pub use crate::trace_id::{
        hex_to_bytes_16, now_nanos, random_bytes, random_span_id, random_trace_id, should_sample,
    };
}

// ── Bench internals ─────────────────────────────────────────────────────

#[cfg(feature = "_bench")]
#[doc(hidden)]
pub mod bench {
    pub use crate::metrics::snapshot::{
        Attrs, CounterDataPoint, Exemplar, ExemplarValue, GaugeDataPoint, HistogramDataPoint,
        MetricSnapshot,
    };
    pub use crate::metrics::{
        counter, gauge, global_registry, histogram, Counter, Gauge, Histogram, MetricsRegistry,
    };

    /// Collect raw snapshots for benchmarks and wire-format tests.
    pub fn collect_metrics(registry: &MetricsRegistry) -> Vec<MetricSnapshot> {
        registry.collect()
    }

    pub fn should_sample(trace_id: [u8; 16], sampling_rate: f64) -> bool {
        crate::trace_id::should_sample(trace_id, sampling_rate)
    }
    pub use crate::otlp_common::{encode_key_value, encode_resource, AnyValue, KeyValue};
    pub use crate::otlp_log::{encode_export_logs_request, LogData, SeverityNumber};
    pub use crate::otlp_metrics::encode_export_metrics_request;
    pub use crate::otlp_trace::{
        encode_export_trace_request, SpanData, SpanKind, SpanStatus, StatusCode,
    };
    pub use crate::proto::{encode_message_field, encode_message_field_in_place};
    pub use crate::trace_id::{generate_span_id, generate_trace_id, hex_encode};

    pub use crate::trace_id::hex_to_bytes_16;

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
mod tests;
