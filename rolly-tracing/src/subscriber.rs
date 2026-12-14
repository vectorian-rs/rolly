//! Compose the tracing layers without installing a subscriber.

use std::sync::Arc;

use tracing_subscriber::filter::{filter_fn, LevelFilter, Targets};
use tracing_subscriber::Layer;

use crate::otlp_layer::{OtlpLayer, OtlpLayerConfig};
use rolly::TelemetrySink;

use crate::LayerConfig;

fn log_filter(level: rolly::LogLevel) -> LevelFilter {
    use rolly::LogLevel;
    match level {
        LogLevel::Off => LevelFilter::OFF,
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
        _ => LevelFilter::OFF,
    }
}

fn info_only() -> Targets {
    Targets::new().with_default(LevelFilter::INFO)
}

/// Parse `RUST_LOG` for stderr output. Unset or empty means `info`; an
/// unsupported spec is rejected without carrying its contents into diagnostics.
///
/// Like `EnvFilter`, each directive is trimmed and empty directives are
/// skipped; `Targets::from_str` would read `"info,"` as `info` then `error`.
fn stderr_filter(spec: Option<&str>) -> Result<Targets, ()> {
    let spec = spec
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    if spec.is_empty() {
        return Ok(info_only());
    }
    // Targets can interpret bracketed span selectors as literal target names.
    // Reject them rather than silently accepting a rule that will never match.
    if spec.contains(['[', ']']) {
        return Err(());
    }
    spec.parse().map_err(|_| ())
}

/// Build telemetry layers without installing a global subscriber.
///
/// Returns a composed tracing layer that the caller adds to their own
/// subscriber registry. The caller owns `.init()` / `.try_init()`. The
/// returned layer composes with the `tracing-subscriber` 0.3 API.
///
/// This does not install a global subscriber or spawn any tasks. Use this when you need to compose rolly's layers with
/// your own.
pub fn build_layer<S>(config: &LayerConfig, sink: Arc<dyn TelemetrySink>) -> impl Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a> + 'static,
{
    let sampling_rate = config.sampling_rate.clamp(0.0, 1.0);
    // Always install OtlpLayer so on_new_span populates SpanFields,
    // which exemplar capture needs even in metrics-only setups.
    // on_close/on_event check export_traces/export_logs and return early.
    // Spans the filter rejects get no SpanFields; their children and events
    // attach to the nearest exported ancestor.
    let log_level = if config.export_logs {
        log_filter(config.otlp_log_level)
    } else {
        LevelFilter::OFF
    };
    // Interest is cached before tracing knows the event's parent. Preserve
    // the zero-rate fast path unless the application requests extra events
    // for sampled remote spans. Never suppress another layer's interest.
    let event_level = match config.span_event_level {
        _ if !config.export_traces => LevelFilter::OFF,
        Some(level) => log_filter(level),
        None if sampling_rate == 0.0 => log_level,
        None => LevelFilter::TRACE,
    };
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
    .with_log_level(log_level)
    .with_event_level(event_level)
    .with_max_value_bytes(config.max_attribute_value_bytes)
    // `log` records bridged by `LogTracer` share one callsite per level, but
    // `LogTracer` asks `enabled` with the record's own target before each
    // dispatch, so this also keeps bridged records out.
    .with_filter(filter_fn(move |metadata| {
        // Spans still carry exemplar context. Only decline events this OTLP
        // layer cannot use; stderr and other layers keep their own interest.
        !excluded_otlp_target(metadata.target())
            && (metadata.is_span() || *metadata.level() <= log_level.max(event_level))
    }));

    // Without stderr output, install no stderr layer at all. An unfiltered
    // Option::None would make unused events evaluate their fields, and a
    // reject-everything filter would add a registry lookup to every span
    // callback and stop span callsites from being cached as always enabled.
    if !config.log_to_stderr {
        return otlp_layer.boxed();
    }
    // RUST_LOG filters stderr only; OTLP log severity is configured independently.
    let targets = stderr_filter(std::env::var("RUST_LOG").ok().as_deref()).unwrap_or_else(|()| {
        eprintln!("rolly: unsupported RUST_LOG for stderr output; using info");
        info_only()
    });
    Layer::and_then(crate::stderr::layer().with_filter(targets), otlp_layer).boxed()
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

#[cfg(test)]
mod tests;
