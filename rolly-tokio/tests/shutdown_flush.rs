//! Shutdown and flush reliability tests.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tracing_subscriber::layer::SubscriberExt;

#[tokio::test(flavor = "multi_thread")]
async fn all_spans_arrive_after_flush_and_shutdown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    common::spawn_http_server(listener, "200 OK", bodies.clone());

    let (layer, exporter) = common::make_layer_and_exporter(addr).await;
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    for _ in 0..50 {
        let span = tracing::info_span!("flush-span");
        let _enter = span.enter();
    }

    exporter.flush().await;
    exporter.shutdown().await;

    let received = bodies.lock().await;
    let all_bytes: Vec<u8> = received.iter().flatten().copied().collect();
    let count = all_bytes
        .windows(10)
        .filter(|w| *w == b"flush-span")
        .count();
    assert!(
        count >= 50,
        "expected at least 50 'flush-span' in HTTP bodies, got {}",
        count
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_completes_when_endpoint_is_failing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    common::spawn_http_server(listener, "500 Internal Server Error", bodies);

    let (layer, exporter) = common::make_layer_and_exporter(addr).await;
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let span = tracing::info_span!("fail-span");
        let _enter = span.enter();
    }

    let result = tokio::time::timeout(Duration::from_secs(30), async {
        exporter.flush().await;
        exporter.shutdown().await;
    })
    .await;
    assert!(
        result.is_ok(),
        "shutdown should complete even when endpoint returns 500"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn flush_waits_for_in_flight_exports() {
    static SLOW_REQUESTS: AtomicUsize = AtomicUsize::new(0);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                // Read the request; the startup check is not an export.
                let body = common::read_http_body(&mut stream).await;
                // Simulate slow backend
                tokio::time::sleep(Duration::from_millis(100)).await;
                if body.is_some_and(|body| !body.is_empty()) {
                    SLOW_REQUESTS.fetch_add(1, Ordering::Relaxed);
                }
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (layer, exporter) = common::make_layer_and_exporter(addr).await;
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    for _ in 0..5 {
        let span = tracing::info_span!("slow-span");
        let _enter = span.enter();
    }

    exporter.flush().await;
    exporter.shutdown().await;

    assert!(
        SLOW_REQUESTS.load(Ordering::Relaxed) > 0,
        "flush should have waited for at least one slow request to complete"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn telemetry_guard_shutdown_drains_on_current_thread_runtime() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    common::spawn_http_server(listener, "200 OK", bodies.clone());

    let (layer, exporter) = common::make_layer_and_exporter(addr).await;
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    for _ in 0..10 {
        let span = tracing::info_span!("guard-shutdown-span");
        let _enter = span.enter();
    }

    rolly_tokio::TelemetryGuard::from(exporter).shutdown().await;

    let received = bodies.lock().await;
    let all_bytes: Vec<u8> = received.iter().flatten().copied().collect();
    let count = all_bytes
        .windows(19)
        .filter(|w| *w == b"guard-shutdown-span")
        .count();
    assert!(
        count >= 10,
        "expected at least 10 'guard-shutdown-span' entries, got {}",
        count
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_guard_inside_a_local_set_schedules_the_drain() {
    local_set_guard(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicitly_shutting_down_a_guard_inside_a_local_set_waits_for_the_drain() {
    local_set_guard(true).await;
}

/// An exporter whose small batch is sent only by a drain, never by the
/// periodic flush.
async fn drain_only_exporter(addr: std::net::SocketAddr) -> rolly_tokio::TokioExporter {
    let mut config = rolly_tokio::ExporterConfig::default();
    config.traces_url = Some(format!("http://{addr}/v1/traces"));
    config.batch_size = 64;
    config.flush_interval = Duration::from_secs(3_600);
    rolly_tokio::TokioExporter::start(config).await.unwrap()
}

async fn local_set_guard(explicit: bool) {
    use rolly_tokio::TelemetryGuard;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (sent, mut received) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, (_, _, body)) = common::accept_export(&listener).await;
        sent.send(body).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::task::LocalSet::new()
            .run_until(async {
                let exporter = drain_only_exporter(addr).await;
                exporter.send_traces(b"local-set-drain".to_vec());
                let guard = TelemetryGuard::from(exporter);
                if explicit {
                    guard.shutdown().await;
                } else {
                    // Must not panic, though the LocalSet forbids block_in_place.
                    drop(guard);
                }
            })
            .await;
    })
    .await
    .expect("guard did not finish draining");
    let body = if explicit {
        received
            .try_recv()
            .expect("shutdown returned before upload")
    } else {
        tokio::time::timeout(Duration::from_secs(2), received)
            .await
            .expect("drop did not schedule an upload")
            .unwrap()
    };
    assert_eq!(body, b"local-set-drain");
}

/// The README pattern: drain explicitly before the runtime stops.
#[test]
fn shutdown_before_tokio_main_returns_delivers_the_final_batch() {
    use rolly_tokio::TelemetryGuard;
    use std::io::{Read, Write};

    // A collector on a plain thread, independent of the app's runtime.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (arrived, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || loop {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        // The startup check is an empty export; answer it and keep going.
        // Complete headers with no body (no Content-Length, or 0).
        let is_check = |request: &[u8]| {
            let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                return false;
            };
            let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            head.lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .is_none_or(|len| len.trim() == "0")
        };
        while !request.windows(9).any(|w| w == b"main-exit") && !is_check(&request) {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "connection closed before the batch arrived");
            request.extend_from_slice(&chunk[..n]);
        }
        let _ =
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        if !is_check(&request) {
            let _ = arrived.send(());
            break;
        }
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let exporter = drain_only_exporter(addr).await;
        exporter.send_traces(b"main-exit".to_vec());
        TelemetryGuard::from(exporter).shutdown().await;
    });
    drop(runtime);
    // Never connected means never drained: fail instead of waiting forever.
    received
        .recv_timeout(Duration::from_secs(10))
        .expect("the final batch never arrived");
}

/// Outside Tokio, with the exporter's own runtime not running, Drop gives up
/// after its wait instead of blocking forever.
#[test]
fn dropping_a_guard_outside_tokio_is_bounded_when_the_exporter_cannot_run() {
    use rolly_tokio::{ExporterConfig, ExporterLimits, TelemetryGuard, TokioExporter};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let guard = runtime.block_on(async {
        // The collector runs on `runtime` too, so it answers the startup
        // check and then stops with everything else.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        common::spawn_http_server(listener, "200 OK", Default::default());
        let mut config = ExporterConfig::default();
        config.traces_url = Some(format!("http://{addr}/v1/traces"));
        let mut limits = ExporterLimits::default();
        limits.shutdown_timeout = Duration::from_millis(200);
        TelemetryGuard::from(
            TokioExporter::start_with_limits(config, limits)
                .await
                .unwrap(),
        )
    });
    // `runtime` is idle from here on, so the exporter never answers.
    let start = std::time::Instant::now();
    drop(guard);
    let waited = start.elapsed();
    assert!(waited < Duration::from_secs(5), "Drop waited {waited:?}");
    drop(runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn dropping_guard_does_not_block_the_only_worker() {
    use rolly_tokio::{ExporterConfig, TelemetryGuard, TokioExporter};
    tokio::spawn(async {
        let exporter = TokioExporter::start(ExporterConfig::default())
            .await
            .unwrap();
        let started = std::time::Instant::now();
        drop(TelemetryGuard::from(exporter));
        assert!(started.elapsed() < Duration::from_millis(100));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_deadline_covers_multiple_stalled_waves() {
    use rolly_tokio::{ExporterConfig, ExporterLimits, TokioExporter};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = ExporterConfig::default();
    config.logs_url = Some(format!("http://{}/logs", listener.local_addr().unwrap()));
    config.batch_size = 1;
    config.max_concurrent_exports = 1;
    let mut limits = ExporterLimits::default();
    limits.export_timeout = Duration::from_millis(150);
    limits.shutdown_timeout = Duration::from_millis(350);
    let server = tokio::spawn(async move {
        let mut stalled = Vec::new();
        loop {
            stalled.push(common::accept_export(&listener).await.0);
        }
    });
    let exporter = TokioExporter::start_with_limits(config, limits)
        .await
        .unwrap();
    for _ in 0..6 {
        exporter.send_logs(vec![0x0a, 0x00]);
    }
    let before = rolly_tokio::telemetry_dropped_total();
    tokio::time::timeout(Duration::from_millis(650), exporter.shutdown())
        .await
        .expect("six upload deadlines must not extend shutdown");
    tokio::time::timeout(Duration::from_secs(1), async {
        while rolly_tokio::telemetry_dropped_total() < before + 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unfinished live payloads should be counted");
    server.abort();
}
