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
//! - `logs_only`: trace export off. Each iteration is not a request but two
//!   INFO events outside any span, one message-less and one formatted.
//! - `sampled_1pct`: 1% of traces exported; events below WARN are not logs.
//! - `full`: every trace and every INFO event exported.
//! - `full_global`: `full`, installed as the global default subscriber the
//!   way applications install it. The other scenarios use a scoped default,
//!   which puts every tracing call on `tracing`'s per-thread lookup, so only
//!   this one shows costs that depend on that lookup.
//!
//! After each scenario's timing, a fixed run of requests reports the heap
//! allocations made on the application thread and the request bytes the
//! collector received, per request.
//!
//! Run with `cargo bench -p rolly-tokio --bench production_path`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// Counts allocations per thread, so exporter threads do not show up in
/// the application thread's count and threads do not contend.
struct CountingAllocator;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

/// Request body bytes the collector has received.
static RECEIVED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Requests in the fixed run after each scenario's timing.
const COUNTED_REQUESTS: u64 = 10_000;

/// Answer every request with 200 on a kept-alive connection, counting the
/// body bytes.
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
    while let Some((_, _, body)) = common::read_http_request(&mut stream).await {
        RECEIVED_BYTES.fetch_add(body.len() as u64, Ordering::Relaxed);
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
    /// Install as the global default instead of a scoped one.
    global: bool,
    /// One iteration of the measured workload.
    workload: fn(&Counter, &Histogram),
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
    let mut logs_only = base();
    logs_only.export_traces = false;
    let mut sampled = base();
    sampled.sampling_rate = 0.01;
    sampled.otlp_log_level = LogLevel::Warn;
    let scenario = |name, layer, global| Scenario {
        name,
        layer,
        global,
        workload: request,
    };
    vec![
        scenario("no_rolly", None, false),
        scenario("metrics_only", Some(metrics_only), false),
        Scenario {
            workload: two_logs,
            ..scenario("logs_only", Some(logs_only), false)
        },
        scenario("sampled_1pct", Some(sampled), false),
        scenario("full", Some(base()), false),
        // Last: a global default can be set once per process.
        scenario("full_global", Some(base()), true),
    ]
}

/// Two INFO events outside any span: one message-less, one formatted.
fn two_logs(_: &Counter, _: &Histogram) {
    tracing::info!(items = 25_u64, cached = true);
    tracing::info!(items = 25_u64, "handled {} items", std::hint::black_box(25));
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
        let _default = if scenario.global {
            tracing::dispatcher::set_global_default(dispatch).unwrap();
            None
        } else {
            Some(tracing::dispatcher::set_default(&dispatch))
        };
        let flush = || {
            if let Some(exporter) = &exporter {
                runtime.block_on(exporter.flush());
            }
        };
        let workload = || (scenario.workload)(&requests, &latency);
        group.bench_function(scenario.name, |b| b.iter(&workload));

        // The fixed run: allocations on this thread, and bytes delivered.
        flush();
        let bytes_before = RECEIVED_BYTES.load(Ordering::Relaxed);
        let allocations_before = allocations();
        for _ in 0..COUNTED_REQUESTS {
            workload();
        }
        let allocated = allocations() - allocations_before;
        flush();
        let bytes = RECEIVED_BYTES.load(Ordering::Relaxed) - bytes_before;
        println!(
            "{}: {:.1} allocations and {:.0} request bytes per request",
            scenario.name,
            allocated as f64 / COUNTED_REQUESTS as f64,
            bytes as f64 / COUNTED_REQUESTS as f64,
        );

        drop(_default);
        if let Some(exporter) = exporter {
            // Drops would mean the scenario measured eviction, not the
            // steady state.
            let dropped = rolly_tokio::telemetry_dropped_total() - dropped_before;
            if dropped > 0 {
                println!("{}: {dropped} payloads dropped", scenario.name);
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
