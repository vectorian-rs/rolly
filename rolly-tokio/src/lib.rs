//! Tokio-based transport for the rolly observability crate.
//!
//! Set up telemetry with `init`: build a [`TelemetryConfig`], then
//! `init(config).await` checks every configured endpoint, starts the
//! exporter and installs the global tracing subscriber. [`TokioExporter`]
//! and [`start_metrics`] are lower-level entry points for applications that
//! manage their own subscriber or export only metrics.
//!
//! `init` and the re-exported `rolly-tracing` layer (`build_layer`,
//! `LayerConfig`) need the default `tracing` feature. Without it, the
//! exporter and metrics export do not install a subscriber or depend on the
//! tracing frontend. The transport still emits `tracing` diagnostics.

#![warn(missing_docs)]

mod buffer;
mod delivery;
mod exporter;
mod guard;
#[cfg(feature = "tracing")]
mod init;
mod loss;
mod metrics_export;
mod probe;
mod spooler;
mod sync;
#[cfg(test)]
mod test_http;

// Kept out of Rolly's OTLP layer, which skips this target.
pub(crate) const DIAGNOSTICS: &str = rolly::constants::EXPORTER_DIAGNOSTICS_TARGET;

// Re-export the public API from the exporter module
pub use exporter::Exporter as TokioExporter;
pub use exporter::ExporterConfig;
pub use exporter::{EndpointStats, ExporterStats, HttpClientError, StartError};
pub use guard::TelemetryGuard;
#[cfg(feature = "tracing")]
pub use init::{init, InitError};
pub use metrics_export::{spawn_metrics_loop, start_metrics, MetricsConfig};
pub use probe::{EndpointCheck, EndpointError};

// Application-facing core APIs. Keep crate-to-crate internals out of this facade.
pub use rolly::{
    collect_and_encode_metrics, collect_and_encode_registry, collect_use_metrics, counter, gauge,
    histogram, telemetry_dropped_total, Compression, Counter, ExporterLimits, Gauge, Histogram,
    InstrumentOptions, InvalidOtlpEndpoint, InvalidOtlpHeaders, LogLevel, MetricsExportConfig,
    MetricsRegistry, NullSink, OtlpEndpoint, OtlpHeaders, TelemetryConfig, TelemetrySink,
    TraceContext, UseMetricsState,
};

/// Disk spool settings for the Tokio exporter.
pub mod spool {
    pub use rolly::spool::SpoolConfig;
}

#[cfg(feature = "tracing")]
pub use rolly_tracing::{build_layer, current_trace_context, with_remote_parent, LayerConfig};

#[cfg(feature = "_bench")]
#[doc(hidden)]
pub mod bench {
    pub use crate::exporter::{ExportMessage, Exporter, ExporterConfig};
    pub use rolly::bench::*;
    #[cfg(feature = "tracing")]
    pub use rolly_tracing::bench::*;
}
