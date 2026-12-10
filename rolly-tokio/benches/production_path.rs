//! The cost an instrumented request pays on the application thread, through
//! the same path production uses: `build_layer` with its filters, the real
//! Tokio exporter, and HTTP delivery to a local collector.
//!
//! Each iteration is one request: a server span with three child spans,
//! four events (three DEBUG, one INFO), and a counter and a histogram
//! recorded inside the server span with exemplars on. Metric export
//! runs off the request path and is not measured. Scenarios:
//!
//! - `no_rolly`: a bare `tracing` registry, the floor.
//! - `metrics_only`: rolly's layer with trace and log export off, so spans
//!   only carry the trace context metric exemplars read.
//! - `sampled_1pct`: 1% of traces exported; events below WARN are not logs.
//! - `full`: every trace and every INFO event exported.
//!
//! Run with `cargo bench -p rolly-tokio --bench production_path`.

use std::sync::Arc;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use rolly_tokio::{
    build_layer, Counter, ExporterConfig, ExporterLimits, Histogram, LayerConfig, LogLevel,
    MetricsRegistry, TokioExporter,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tracing_subscriber::layer::SubscriberExt;

#[path = "../tests/common/mod.rs"]
#[allow(dead_code)]
mod common;

/// Answer every request with 200 on a kept-alive connection, discarding
/// the body.
async fn collector() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(serve(stream));
        }
    });
    base
}

/// Answer each request on a kept-alive connection; the client sends the
/// next request only after this answer.
async fn serve(mut stream: TcpStream) {
    while common::read_http_request(&mut stream).await.is_some() {
        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        if stream.write_all(reply).await.is_err() {
            return;
        }
    }
}

struct Scenario {
    name: &'static str,
    /// `None` for no rolly layer at all.
    layer: Option<LayerConfig>,
}

fn scenarios() -> Vec<Scenario> {
    let base = || {
        let mut config = LayerConfig::default();
        config.service_name = "bench".into();
        config
    };
    let mut metrics_only = base();
    metrics_only.export_traces = false;
    metrics_only.export_logs = false;
    let mut sampled = base();
    sampled.sampling_rate = 0.01;
    sampled.otlp_log_level = LogLevel::Warn;
    let full = base();
    vec![
        Scenario {
            name: "no_rolly",
            layer: None,
        },
        Scenario {
            name: "metrics_only",
            layer: Some(metrics_only),
        },
        Scenario {
            name: "sampled_1pct",
            layer: Some(sampled),
        },
        Scenario {
            name: "full",
            layer: Some(full),
        },
    ]
}

/// One instrumented request.
fn request(requests: &Counter, latency: &Histogram) {
    let server = tracing::info_span!(
        "GET /api/items",
        otel.kind = "server",
        http.request.method = "GET",
        url.path = "/api/items",
        user.id = 42_u64,
        http.response.status_code = tracing::field::Empty,
    );
    let _server = server.enter();
    for step in ["authorize", "load_items", "render"] {
        let child = tracing::info_span!("step", name = step, rows = 25_u64, cached = false);
        let _child = child.enter();
        tracing::debug!(step, "step detail");
    }
    tracing::info!(items = 25_u64, "request handled");
    server.record("http.response.status_code", 200_u64);
    requests.add(1, &[("route", "/api/items"), ("status", "200")]);
    latency.observe(3.0, &[("route", "/api/items")]);
}

fn production_path(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let base = runtime.block_on(collector());
    let registry = MetricsRegistry::with_exemplars();
    let requests = registry.counter("requests", "requests handled");
    let latency = registry.histogram("latency", "request latency", &[1.0, 5.0, 25.0, 100.0]);

    let mut group = c.benchmark_group("production_path");
    group.throughput(Throughput::Elements(1));
    for scenario in scenarios() {
        let (dispatch, exporter) = match scenario.layer {
            None => (tracing::Dispatch::new(tracing_subscriber::registry()), None),
            Some(config) => {
                let mut exporter_config = ExporterConfig::default();
                exporter_config.traces_url = Some(format!("{base}/v1/traces"));
                exporter_config.logs_url = Some(format!("{base}/v1/logs"));
                let exporter = runtime
                    .block_on(TokioExporter::start_with_limits(
                        exporter_config,
                        ExporterLimits::default(),
                    ))
                    .unwrap();
                let layer = build_layer(&config, Arc::new(exporter.clone()));
                (
                    tracing::Dispatch::new(tracing_subscriber::registry().with(layer)),
                    Some(exporter),
                )
            }
        };
        let dropped_before = rolly_tokio::telemetry_dropped_total();
        let _default = tracing::dispatcher::set_default(&dispatch);
        group.bench_function(scenario.name, |b| {
            b.iter(|| {
                request(&requests, &latency);
            })
        });
        drop(_default);
        if let Some(exporter) = exporter {
            // Drops would mean the scenario measured eviction, not the
            // steady state.
            let dropped = rolly_tokio::telemetry_dropped_total() - dropped_before;
            if dropped > 0 {
                eprintln!("{}: {dropped} payloads dropped", scenario.name);
            }
            runtime.block_on(exporter.shutdown());
        }
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(4));
    targets = production_path
}
criterion_main!(benches);
