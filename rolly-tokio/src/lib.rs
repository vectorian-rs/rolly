//! Tokio-based transport for the rolly observability crate.
//!
//! Provides [`TokioExporter`] for batching and shipping OTLP telemetry
//! over HTTP, plus convenience functions for one-liner telemetry setup.

mod ack;
mod buffer;
mod delivery;
mod exporter;
mod guard;
mod init;
mod metrics_export;
mod spooler;
#[cfg(test)]
mod test_http;

// Re-export the public API from the exporter module
pub use exporter::ExportMessage;
pub use exporter::Exporter as TokioExporter;
pub use exporter::{ExporterConfig, ExporterLimits};
pub use exporter::{HttpClientError, StartError};
pub use guard::TelemetryGuard;
pub use init::{init_global_once, try_init_global, try_init_global_with_limits, InitError};
pub use metrics_export::{spawn_metrics_loop, start_metrics, MetricsConfig};

// Re-export everything from rolly core
pub use rolly::*;

#[cfg(feature = "_bench")]
#[doc(hidden)]
pub mod bench {
    pub use crate::exporter::{ExportMessage, Exporter, ExporterConfig};
    pub use rolly::bench::*;
}
