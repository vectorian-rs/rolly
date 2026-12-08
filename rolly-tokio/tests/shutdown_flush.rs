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

    let (layer, exporter) = common::make_layer_and_exporter(addr);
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

    let (layer, exporter) = common::make_layer_and_exporter(addr);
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
                // Read the request
                let _ = common::read_http_body(&mut stream).await;
                // Simulate slow backend
                tokio::time::sleep(Duration::from_millis(100)).await;
                SLOW_REQUESTS.fetch_add(1, Ordering::Relaxed);
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (layer, exporter) = common::make_layer_and_exporter(addr);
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

    let (layer, exporter) = common::make_layer_and_exporter(addr);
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
async fn dropping_a_guard_inside_a_local_set_starts_a_drain() {
    local_set_guard(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicitly_shutting_down_a_guard_inside_a_local_set_waits_for_the_drain() {
    local_set_guard(true).await;
}

async fn local_set_guard(explicit: bool) {
    use rolly_tokio::{ExporterConfig, TelemetryGuard, TokioExporter};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (sent, mut received) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let body = common::read_http_body(&mut stream).await.unwrap();
        sent.send(body).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });

    let body = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::task::LocalSet::new()
            .run_until(async {
                // The batch is too small to send before the timer ticks; it
                // should be sent by the guard, not by periodic flushing.
                let exporter = TokioExporter::start(ExporterConfig {
                    traces_url: Some(format!("http://{addr}/v1/traces")),
                    batch_size: 64,
                    flush_interval: Duration::from_secs(3_600),
                    ..ExporterConfig::default()
                })
                .unwrap();
                exporter.send_traces(b"local-set-drain".to_vec());
                let guard = TelemetryGuard::from(exporter);
                if explicit {
                    guard.shutdown().await;
                } else {
                    drop(guard);
                }
            })
            .await;

        if explicit {
            // Explicit shutdown must have finished the upload before returning.
            received
                .try_recv()
                .expect("shutdown returned before upload")
        } else {
            // Drop schedules the drain on the runtime, not on the LocalSet.
            received.await.unwrap()
        }
    })
    .await
    .expect("guard did not drain queued telemetry");
    assert_eq!(body, b"local-set-drain");
}
