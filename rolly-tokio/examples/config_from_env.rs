//! Build rolly's config from the standard OpenTelemetry environment
//! variables. rolly never reads the environment itself: the application
//! reads whatever it wants and assigns the values.
//!
//! Run with, for example:
//!
//! ```sh
//! OTEL_SERVICE_NAME=checkout \
//! OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 \
//! OTEL_EXPORTER_OTLP_HEADERS="x-api-key=secret" \
//! OTEL_EXPORTER_OTLP_COMPRESSION=gzip \
//! cargo run -p rolly-tokio --example config_from_env
//! ```

use std::env;

use rolly_tokio::{Compression, OtlpEndpoint, TelemetryConfig};

/// Start from the defaults and apply the `OTEL_*` variables that are set.
fn config_from_env() -> TelemetryConfig {
    // Treat an empty variable as unset.
    let var = |name: &str| env::var(name).ok().filter(|value| !value.trim().is_empty());
    let mut config = TelemetryConfig::default();

    // `key=value` pairs separated by commas. The OpenTelemetry spec
    // percent-encodes values; decode them here if yours use it.
    if let Some(list) = var("OTEL_RESOURCE_ATTRIBUTES") {
        for (key, value) in pairs(&list) {
            match key {
                "service.name" => config.service_name = value.into(),
                "service.version" => config.service_version = value.into(),
                "deployment.environment.name" => config.environment = value.into(),
                _ => config.resource_attributes.push((key.into(), value.into())),
            }
        }
    }
    // OTEL_SERVICE_NAME wins over service.name in OTEL_RESOURCE_ATTRIBUTES.
    if let Some(name) = var("OTEL_SERVICE_NAME") {
        config.service_name = name;
    }

    // A base URL: rolly appends /v1/traces, /v1/logs and /v1/metrics.
    if let Some(url) = var("OTEL_EXPORTER_OTLP_ENDPOINT") {
        let endpoint = OtlpEndpoint::base(url);
        config.otlp_traces_endpoint = Some(endpoint.clone());
        config.otlp_logs_endpoint = Some(endpoint.clone());
        config.otlp_metrics_endpoint = Some(endpoint);
    }
    // Complete per-signal URLs, used as-is. Each overrides the base URL for
    // its signal. A signal with no endpoint is not exported.
    for (name, endpoint) in [
        (
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            &mut config.otlp_traces_endpoint,
        ),
        (
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            &mut config.otlp_logs_endpoint,
        ),
        (
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
            &mut config.otlp_metrics_endpoint,
        ),
    ] {
        if let Some(url) = var(name) {
            *endpoint = Some(OtlpEndpoint::full(url));
        }
    }

    // Sent with every request. The exporter checks them when it starts.
    if let Some(list) = var("OTEL_EXPORTER_OTLP_HEADERS") {
        config.otlp_headers = pairs(&list).collect();
    }
    if var("OTEL_EXPORTER_OTLP_COMPRESSION").is_some_and(|value| value.trim() == "gzip") {
        config.otlp_compression = Compression::Gzip;
    }
    config
}

/// Split `key1=value1,key2=value2`, skipping entries without `=`.
fn pairs(list: &str) -> impl Iterator<Item = (&str, &str)> {
    list.split(',')
        .filter_map(|entry| entry.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
}

fn main() {
    let mut config = config_from_env();
    // Settings with no OTEL_* variable, or that you want to pin, are plain
    // assignments after loading.
    config.service_version = env!("CARGO_PKG_VERSION").into();
    // `Debug` hides header values and endpoint URLs.
    println!("{config:#?}");
    // In a service, pass it on inside the Tokio runtime:
    // let guard = rolly_tokio::init(config).await?;
    // ... run ...
    // guard.shutdown().await;
}
