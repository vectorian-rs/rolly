//! Compose the tracing layers without installing a subscriber.

use std::sync::Arc;

use tracing_subscriber::{fmt, EnvFilter, Layer};

use crate::otlp_layer::{OtlpLayer, OtlpLayerConfig};
use crate::{LayerConfig, TelemetrySink};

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
    let otlp_layer = Some(OtlpLayer::new(OtlpLayerConfig {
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
