//! The cost an instrumented request pays on the application thread, through
//! the same path production uses: `build_layer` with its filters, the real
//! Tokio exporter, and HTTP delivery to a local collector.
//!
//! Each iteration is one request: a server span with three child spans,
//! two events, a counter and a histogram. Scenarios:
//!
//! - `no_rolly`: a bare `tracing` registry, the floor.
//! - `metrics_only`: rolly's layer with trace and log export off.
//! - `sampled_1pct`: 1% of traces exported; events below WARN are not logs.
//! - `full`: every trace and every INFO event exported.
//!
//! Run with `cargo bench -p rolly-tokio --bench production_path`.

use std::sync::Arc;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use rolly_tokio::{
    build_layer, Counter, ExporterConfig, ExporterLimits, LayerConfig, LogLevel, MetricsRegistry,
    TokioExporter,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing_subscriber::layer::SubscriberExt;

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

async fn serve(mut stream: TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        // Read until the headers end, then the body by Content-Length.
        let header_end = loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + length {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        buf.drain(..header_end + length);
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
    sampled.otlp_log_level = LogLevel::WARN;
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
fn request(requests: &Counter) {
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
}

fn production_path(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let base = runtime.block_on(collector());
    let registry = MetricsRegistry::new();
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
        let _default = tracing::dispatcher::set_default(&dispatch);
        group.bench_function(scenario.name, |b| {
            b.iter(|| {
                request(&requests);
                latency.observe(3.0, &[("route", "/api/items")]);
            })
        });
        drop(_default);
        if let Some(exporter) = exporter {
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
