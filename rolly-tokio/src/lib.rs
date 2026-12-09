//! Tokio-based transport for the rolly observability crate.
//!
//! Set up telemetry with [`init`]: build a [`TelemetryConfig`], then
//! `init(config).await` checks every configured endpoint, starts the
//! exporter and installs the global tracing subscriber. [`TokioExporter`]
//! and [`start_metrics`] are lower-level entry points for applications that
//! manage their own subscriber or export only metrics.

mod ack;
mod buffer;
mod delivery;
mod exporter;
mod guard;
mod init;
mod metrics_export;
mod probe;
mod spooler;
#[cfg(test)]
mod test_http;

// Kept out of Rolly's OTLP layer, which skips this target.
pub(crate) const DIAGNOSTICS: &str = rolly::constants::EXPORTER_DIAGNOSTICS_TARGET;

// Re-export the public API from the exporter module
pub use exporter::Exporter as TokioExporter;
pub use exporter::ExporterConfig;
pub use exporter::{EndpointStats, ExporterStats, HttpClientError, StartError};
pub use guard::TelemetryGuard;
pub use init::{init, InitError};
pub use metrics_export::{spawn_metrics_loop, start_metrics, MetricsConfig};
pub use probe::{EndpointCheck, EndpointError};

// Re-export everything from rolly core
pub use rolly::*;

#[cfg(feature = "_bench")]
#[doc(hidden)]
pub mod bench {
    pub use crate::exporter::{ExportMessage, Exporter, ExporterConfig};
    pub use rolly::bench::*;
}
