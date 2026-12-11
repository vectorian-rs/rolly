//! Run a batch of instrumented async jobs using rolly's Tokio transport.

use std::{env, sync::Arc, time::Duration};

use rolly::metrics::global_registry;
use rolly_example_support::{config, metrics_config, Jobs, Result};
use rolly_tokio::{
    build_layer, init, spawn_metrics_loop, spool::SpoolConfig, ExporterConfig, ExporterStats,
    LayerConfig, TelemetryConfig, TokioExporter,
};
use tracing::Instrument;
use tracing_subscriber::prelude::*;

#[tokio::main]
async fn main() -> Result {
    let composed = match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--composed" => true,
        [arg] if arg == "--help" => {
            println!("usage: rolly-example-tokio [--composed]");
            return Ok(());
        }
        _ => return Err("usage: rolly-example-tokio [--composed]".into()),
    };
    let count = env::var("ROLLY_DEMO_JOBS")
        .map_or(Ok(6), |value| value.parse::<u32>())
        .map_err(|_| "ROLLY_DEMO_JOBS must be a positive integer")?;
    if count == 0 {
        return Err("ROLLY_DEMO_JOBS must be a positive integer".into());
    }

    let mut config = config("rolly-demo-tokio", env!("CARGO_PKG_VERSION"))?;
    if config.otlp_traces_endpoint.is_none()
        && config.otlp_logs_endpoint.is_none()
        && config.otlp_metrics_endpoint.is_none()
    {
        return Err("set OTEL_EXPORTER_OTLP_ENDPOINT (or a full per-signal endpoint)".into());
    }
    config.metrics_flush_interval = Some(Duration::from_secs(2));
    config.use_metrics_interval = Some(Duration::from_secs(1));
    config.limits.export_timeout = Duration::from_secs(3);
    if let Some(dir) = env::var_os("ROLLY_DEMO_SPOOL") {
        config.limits.disk = Some(SpoolConfig::new(dir));
    }

    if composed {
        run_composed(config, count).await?;
    } else {
        let guard = init(config).await?;
        run_jobs(count, || guard.exporter_stats()).await;
        guard.shutdown().await;
    }
    println!(
        "Shutdown complete. Process-wide exporter drops: {}",
        rolly_tokio::telemetry_dropped_total()
    );
    Ok(())
}

async fn run_jobs(count: u32, stats: impl Fn() -> Option<ExporterStats>) {
    let jobs = Jobs::new(global_registry());
    for id in 0..count {
        async {
            let started = tokio::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(100)).await;
            jobs.finish(id, started.elapsed(), count - id - 1);
        }
        // Instrument enters the span on each poll, not across unrelated async work.
        .instrument(Jobs::span(id))
        .await;
        if id % 5 == 4 || id + 1 == count {
            if let Some(stats) = stats() {
                println!("Live exporter stats: {stats:?}");
            }
        }
        if id + 1 < count {
            tokio::time::sleep(Duration::from_millis(900)).await;
        }
    }
}

// Use this path when the application owns its subscriber and exporter lifecycle.
async fn run_composed(config: TelemetryConfig, count: u32) -> Result {
    let mut transport = ExporterConfig::default();
    transport.traces_url = config
        .otlp_traces_endpoint
        .as_ref()
        .map(|ep| ep.resolve("/v1/traces"));
    transport.logs_url = config
        .otlp_logs_endpoint
        .as_ref()
        .map(|ep| ep.resolve("/v1/logs"));
    transport.metrics_url = config
        .otlp_metrics_endpoint
        .as_ref()
        .map(|ep| ep.resolve("/v1/metrics"));
    let export_metrics = transport.metrics_url.is_some();
    transport.headers = config.otlp_headers.clone();
    transport.compression = config.otlp_compression;
    let exporter = TokioExporter::start_with_limits(transport, config.limits.clone()).await?;
    let sink = Arc::new(exporter.clone());

    let mut layer = LayerConfig::default();
    layer.log_to_stderr = config.log_to_stderr;
    layer.export_traces = config.otlp_traces_endpoint.is_some();
    layer.export_logs = config.otlp_logs_endpoint.is_some();
    layer.service_name = config.service_name.clone();
    layer.service_version = config.service_version.clone();
    layer.environment = config.environment.clone();
    layer.resource_attributes = config.resource_attributes.clone();
    layer.sampling_rate = config.sampling_rate.unwrap_or(1.0);
    layer.otlp_log_level = config.otlp_log_level;
    layer.max_attribute_value_bytes = config.max_attribute_value_bytes;
    tracing_subscriber::registry()
        .with(build_layer(&layer, sink.clone()))
        .try_init()?;

    let encoding = metrics_config(&config);
    let periodic =
        export_metrics.then(|| spawn_metrics_loop(encoding.clone(), sink, Duration::from_secs(2)));
    run_jobs(count, || Some(exporter.stats())).await;
    if let Some(periodic) = periodic {
        periodic.abort();
        let _ = periodic.await;
        if let Some(bytes) = rolly_tokio::collect_and_encode_metrics(&encoding) {
            exporter.send_metrics(bytes);
        }
    }
    exporter.flush().await;
    println!("Flushed exporter stats: {:?}", exporter.stats());
    exporter.shutdown().await;
    Ok(())
}
