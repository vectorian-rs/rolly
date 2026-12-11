//! Compose the tracing layers without installing a subscriber.

use std::sync::Arc;

use tracing_subscriber::filter::filter_fn;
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
    // RUST_LOG filters stderr only; OTLP log severity is configured independently.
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
    .with_log_level(config.otlp_log_level)
    .with_max_value_bytes(config.max_attribute_value_bytes)
    // `log` records bridged by `LogTracer` share one callsite per level, but
    // `LogTracer` asks `enabled` with the record's own target before each
    // dispatch, so this also keeps bridged records out.
    .with_filter(filter_fn(|metadata| {
        !excluded_otlp_target(metadata.target())
    }));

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

/// Exclude exporter diagnostics and transport crates, including their module
/// targets, but not unrelated targets such as `hyperion`.
fn excluded_otlp_target(target: &str) -> bool {
    target == rolly::constants::EXPORTER_DIAGNOSTICS_TARGET
        || EXPORTER_CRATES.iter().any(|name| {
            target
                .strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        })
}
