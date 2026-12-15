//! Run a batch of instrumented async jobs using rolly's Tokio transport.

use std::{env, sync::Arc, time::Duration};

use rolly::metrics::global_registry;
use rolly_example_support::{
    config, has_endpoint, loop_work, metrics_config, parse_loops, report_run, report_sample, Jobs,
    Result, LOOP_JOBS, LOOP_PERIOD, LOOP_SPACING,
};
use rolly_tokio::{
    build_layer, init, spawn_metrics_loop, spool::SpoolConfig, ExporterConfig, ExporterStats,
    LayerConfig, TelemetryConfig, TokioExporter,
};
use tokio::time::Instant;
use tracing::Instrument;
use tracing_subscriber::prelude::*;

#[tokio::main]
async fn main() -> Result {
    let usage = "usage: rolly-example-tokio [--composed] [--loop N]";
    let mut args = env::args_os().skip(1);
    let mut composed = false;
    let mut loops = None;
    while let Some(arg) = args.next() {
        if arg == "--composed" && !composed {
            composed = true;
        } else if arg == "--loop" && loops.is_none() {
            loops = Some(parse_loops(args.next().as_deref())?);
        } else if arg == "--help" {
            println!("{usage}");
            return Ok(());
        } else {
            return Err(usage.into());
        }
    }
    let count = if let Some(loops) = loops {
        loops * LOOP_JOBS
    } else {
        env::var("ROLLY_DEMO_JOBS")
            .map_or(Ok(6), |value| value.parse::<u32>())
            .ok()
            .filter(|&value| value != 0)
            .ok_or("ROLLY_DEMO_JOBS must be a positive integer")?
    };

    let paced = loops.is_some();
    let mut config = config("rolly-demo-tokio", env!("CARGO_PKG_VERSION"))?;
    if !has_endpoint(&config) {
        return Err("set OTEL_EXPORTER_OTLP_ENDPOINT (or a full per-signal endpoint)".into());
    }
    config.metrics_flush_interval = Some(if paced {
        LOOP_PERIOD
    } else {
        Duration::from_secs(2)
    });
    config.use_metrics_interval = Some(Duration::from_secs(1));
    config.limits.export_timeout = Duration::from_secs(3);
    if let Some(dir) = env::var_os("ROLLY_DEMO_SPOOL") {
        config.limits.disk = Some(SpoolConfig::new(dir));
    }

    if composed {
        run_composed(config, count, paced).await?;
    } else {
        let guard = init(config).await?;
        run_jobs(count, paced, || guard.exporter_stats()).await;
        guard.shutdown().await;
    }
    println!(
        "Shutdown complete. Process-wide exporter drops: {}",
        rolly_tokio::telemetry_dropped_total()
    );
    Ok(())
}

async fn run_jobs(count: u32, paced: bool, stats: impl Fn() -> Option<ExporterStats>) {
    let jobs = Jobs::new(global_registry());
    let run_started = Instant::now();
    let mut at = run_started;
    let mut latencies = Vec::with_capacity(LOOP_JOBS as usize);
    for id in 0..count {
        let elapsed = async {
            let started = Instant::now();
            tokio::time::sleep(loop_work(id)).await;
            let elapsed = started.elapsed();
            let remaining = if paced {
                LOOP_JOBS - id % LOOP_JOBS - 1
            } else {
                count - id - 1
            };
            jobs.finish(id, elapsed, remaining);
            elapsed
        }
        // Instrument enters the span on each poll, not across unrelated async work.
        .instrument(Jobs::span(id))
        .await;
        let mut report_stats = id % 5 == 4 || id + 1 == count;
        if paced {
            latencies.push(elapsed);
            let offset = id % LOOP_JOBS + 1;
            tokio::time::sleep_until(at + LOOP_SPACING * offset).await;
            report_stats = offset == LOOP_JOBS;
            if report_stats {
                report_sample(id / LOOP_JOBS + 1, at.elapsed(), &mut latencies);
                latencies.clear();
                at = Instant::now();
            }
        }
        if report_stats {
            if let Some(stats) = stats() {
                println!("Live exporter stats: {stats:?}");
            }
        }
        if !paced && id + 1 < count {
            tokio::time::sleep(Duration::from_millis(900)).await;
        }
    }
    if paced {
        report_run(count, run_started.elapsed());
    }
}

// Use this path when the application owns its subscriber and exporter lifecycle.
async fn run_composed(config: TelemetryConfig, count: u32, paced: bool) -> Result {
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
    layer.span_event_level = config.span_event_level;
    layer.max_attribute_value_bytes = config.max_attribute_value_bytes;
    tracing_subscriber::registry()
        .with(build_layer(&layer, sink.clone()))
        .try_init()?;

    let encoding = metrics_config(&config);
    let interval = config
        .metrics_flush_interval
        .unwrap_or(Duration::from_secs(2));
    let periodic = config
        .otlp_metrics_endpoint
        .is_some()
        .then(|| spawn_metrics_loop(encoding.clone(), sink, interval));
    run_jobs(count, paced, || Some(exporter.stats())).await;
    if let Some(periodic) = periodic {
        periodic.abort();
        let _ = periodic.await;
        if let Some(bytes) = rolly_tokio::collect_and_encode_metrics(&encoding) {
            exporter.send_metrics_snapshot(bytes);
        }
    }
    exporter.flush().await;
    println!("Flushed exporter stats: {:?}", exporter.stats());
    exporter.shutdown().await;
    Ok(())
}
