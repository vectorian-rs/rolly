//! Compose the tracing layers without installing a subscriber.

use std::sync::Arc;

use tracing_subscriber::filter::{filter_fn, FilterExt};
use tracing_subscriber::{fmt, EnvFilter, Layer};

use crate::otlp_layer::{OtlpLayer, OtlpLayerConfig};
use rolly::TelemetrySink;

use crate::LayerConfig;

/// Build telemetry layers without installing a global subscriber.
///
/// Returns a composed tracing layer that the caller adds to their own
/// subscriber registry. The caller owns `.init()` / `.try_init()`. The
/// returned layer composes with the `tracing-subscriber` 0.3 API.
///
/// This does NOT install a global subscriber, spawn any tasks, or touch
/// global state. Use this when you need to compose rolly's layers with
/// your own.
pub fn build_layer(
    config: &LayerConfig,
    sink: Arc<dyn TelemetrySink>,
) -> impl tracing_subscriber::Layer<tracing_subscriber::Registry> {
    // RUST_LOG filters stderr output only. OTLP export is filtered by
    // `otlp_filter`, and traces are also sampled by `sampling_rate`.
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
    // Spans the filter rejects get no SpanFields; their children and events
    // attach to the nearest exported ancestor.
    let otlp_layer = OtlpLayer::new(OtlpLayerConfig {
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
    })
    .with_filter(otlp_filter(&config.otlp_filter));

    Layer::and_then(filtered_fmt, otlp_layer)
}

/// Crates that rolly's exporters send with. Their spans and events happen
/// while an export runs, so exporting them would start further exports
/// without end, and would carry the collector's address.
const EXPORTER_CRATES: [&str; 8] = [
    "h2",
    "hyper",
    "hyper_rustls",
    "hyper_util",
    "reqwest",
    "rustls",
    "tokio_rustls",
    "want",
];

/// Whether `target` belongs to one of [`EXPORTER_CRATES`]: the crate itself
/// or one of its modules, so `hyper` does not match `hyperion`.
pub(crate) fn from_exporter_crate(target: &str) -> bool {
    EXPORTER_CRATES.iter().any(|name| {
        target
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    })
}

/// What the OTLP layer exports: `directives`, never the exporter's own
/// crates. Invalid directives are skipped here; `rolly_tokio::init` rejects
/// them with an error first.
fn otlp_filter<S>(directives: &str) -> impl tracing_subscriber::layer::Filter<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    let directives = EnvFilter::builder().parse_lossy(directives);
    directives.and(filter_fn(|metadata| {
        !from_exporter_crate(metadata.target())
    }))
}

/// Check `directives` the way [`build_layer`] reads
/// [`LayerConfig::otlp_filter`].
pub fn validate_otlp_filter(directives: &str) -> Result<(), &'static str> {
    EnvFilter::builder()
        .parse(directives)
        .map(drop)
        .map_err(|_| "otlp_filter: invalid filter directive")
}
