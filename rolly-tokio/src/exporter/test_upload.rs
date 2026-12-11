use super::test_support::{child_stderr, test_config};
use super::*;

#[test]
fn http_client_start_error_preserves_the_transport_cause() {
    use std::error::Error;

    let cause = reqwest::Client::builder()
        .user_agent("\n")
        .build()
        .unwrap_err();
    let error = StartError::HttpClient(HttpClientError(cause));
    let wrapper = error
        .source()
        .unwrap()
        .downcast_ref::<HttpClientError>()
        .unwrap();
    assert!(wrapper.source().unwrap().is::<reqwest::Error>());

    // Each layer adds its own text; no message repeats another.
    let mut chain = vec![error.to_string()];
    let mut next = error.source();
    while let Some(layer) = next {
        chain.push(layer.to_string());
        next = layer.source();
    }
    assert_eq!(
        chain[..2],
        [
            "failed to build HTTP client",
            "HTTP transport initialization failed"
        ]
    );
    let distinct: std::collections::BTreeSet<_> = chain.iter().collect();
    assert_eq!(distinct.len(), chain.len(), "{chain:?}");
}

#[tokio::test]
async fn exporter_sends_to_correct_url_paths() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (path_tx, mut path_rx) = mpsc::channel::<String>(16);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let path_tx = path_tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let _ = path_tx.send(path).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let config = test_config(
        Some(format!("http://{}/v1/traces", addr)),
        Some(format!("http://{}/v1/logs", addr)),
    );
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    exporter.send_traces(vec![0x0A, 0x00]);
    exporter.send_logs(vec![0x0A, 0x00]);
    exporter.flush().await;

    let mut paths = Vec::new();
    while let Ok(Some(path)) = tokio::time::timeout(Duration::from_secs(5), path_rx.recv()).await {
        paths.push(path);
        if paths.len() >= 2 {
            break;
        }
    }

    assert!(
        paths.contains(&"/v1/traces".to_string()),
        "missing /v1/traces, got {:?}",
        paths
    );
    assert!(
        paths.contains(&"/v1/logs".to_string()),
        "missing /v1/logs, got {:?}",
        paths
    );

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_skips_logs_when_no_logs_url() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (path_tx, mut path_rx) = mpsc::channel::<String>(16);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let path_tx = path_tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let _ = path_tx.send(path).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    // Only traces_url set, logs_url is None
    let config = test_config(Some(format!("http://{}/v1/traces", addr)), None);
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    exporter.send_traces(vec![0x0A, 0x00]);
    exporter.send_logs(vec![0x0A, 0x00]); // should be silently dropped
    exporter.flush().await;

    let mut paths = Vec::new();
    while let Ok(Some(path)) =
        tokio::time::timeout(Duration::from_millis(500), path_rx.recv()).await
    {
        paths.push(path);
    }

    assert!(
        paths.contains(&"/v1/traces".to_string()),
        "expected /v1/traces, got {:?}",
        paths
    );
    assert!(
        !paths.contains(&"/v1/logs".to_string()),
        "should NOT have received /v1/logs, got {:?}",
        paths
    );

    exporter.shutdown().await;
}

#[test]
fn exporter_config_with_batch_settings() {
    let config = ExporterConfig {
        traces_url: None,
        logs_url: None,
        metrics_url: None,
        batch_size: 100,
        flush_interval: Duration::from_millis(500),
        max_concurrent_exports: 2,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    assert_eq!(config.batch_size, 100);
    assert_eq!(config.flush_interval, Duration::from_millis(500));
    assert_eq!(config.max_concurrent_exports, 2);
}

#[tokio::test]
async fn exporter_batches_traces_up_to_batch_size() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (body_tx, mut body_rx) = mpsc::channel::<Vec<u8>>(16);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body_tx = body_tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                buf.truncate(n);
                // Extract body after \r\n\r\n
                let request = &buf[..n];
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let body = request[pos + 4..].to_vec();
                    let _ = body_tx.send(body).await;
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let config = ExporterConfig {
        traces_url: Some(format!("http://{}/v1/traces", addr)),
        logs_url: None,
        metrics_url: None,
        batch_size: 3,
        flush_interval: Duration::from_secs(60),
        max_concurrent_exports: 4,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    // Send exactly batch_size items
    // Not a request rolly encodes, so the batch copies it as is instead of
    // merging resource entries.
    let payload = vec![0x08, 0x01];
    exporter.send_traces(payload.clone());
    exporter.send_traces(payload.clone());
    exporter.send_traces(payload.clone());
    exporter.flush().await;

    // Should receive exactly 1 HTTP POST containing all 3 concatenated
    let body = tokio::time::timeout(Duration::from_secs(5), body_rx.recv())
        .await
        .expect("timeout waiting for POST")
        .expect("channel closed");

    // 3 * 2 bytes = 6 bytes total (concatenated payloads)
    assert_eq!(body.len(), 6);

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_flushes_on_interval() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let done_tx = done_tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 65536];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = done_tx.send(()).await;
            });
        }
    });

    let config = ExporterConfig {
        traces_url: Some(format!("http://{}/v1/traces", addr)),
        logs_url: None,
        metrics_url: None,
        batch_size: 100, // large batch size — won't trigger batch flush
        flush_interval: Duration::from_millis(200), // short interval
        max_concurrent_exports: 4,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    // Send 1 item — won't reach batch_size, must flush on interval
    exporter.send_traces(vec![0x0A, 0x00]);

    // Should arrive within ~500ms (interval + processing)
    let result = tokio::time::timeout(Duration::from_millis(1000), done_rx.recv()).await;
    assert!(result.is_ok(), "data should arrive via interval flush");

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_batches_traces_and_logs_independently() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (path_tx, mut path_rx) = mpsc::channel::<String>(16);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let path_tx = path_tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let _ = path_tx.send(path).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let config = ExporterConfig {
        traces_url: Some(format!("http://{}/v1/traces", addr)),
        logs_url: Some(format!("http://{}/v1/logs", addr)),
        metrics_url: None,
        batch_size: 2,
        flush_interval: Duration::from_secs(60),
        max_concurrent_exports: 4,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    // Fill trace batch (batch_size = 2)
    exporter.send_traces(vec![0x0A, 0x00]);
    exporter.send_traces(vec![0x0A, 0x00]);
    // Fill log batch (batch_size = 2)
    exporter.send_logs(vec![0x0A, 0x00]);
    exporter.send_logs(vec![0x0A, 0x00]);
    exporter.flush().await;

    let mut paths = Vec::new();
    while let Ok(Some(path)) = tokio::time::timeout(Duration::from_secs(5), path_rx.recv()).await {
        paths.push(path);
        if paths.len() >= 2 {
            break;
        }
    }

    assert!(
        paths.contains(&"/v1/traces".to_string()),
        "missing /v1/traces, got {:?}",
        paths
    );
    assert!(
        paths.contains(&"/v1/logs".to_string()),
        "missing /v1/logs, got {:?}",
        paths
    );

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_sends_concurrently_not_sequentially() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let concurrent = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));

    let concurrent_c = concurrent.clone();
    let max_concurrent_c = max_concurrent.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let conc = concurrent_c.clone();
            let max_conc = max_concurrent_c.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 65536];
                let _ = stream.read(&mut buf).await;
                let current = conc.fetch_add(1, AtomOrd::SeqCst) + 1;
                max_conc.fetch_max(current, AtomOrd::SeqCst);
                // Hold the connection open for a bit to allow overlap
                tokio::time::sleep(Duration::from_millis(100)).await;
                conc.fetch_sub(1, AtomOrd::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let config = ExporterConfig {
        traces_url: Some(format!("http://{}/v1/traces", addr)),
        logs_url: None,
        metrics_url: None,
        batch_size: 1, // flush on every message — creates many concurrent posts
        flush_interval: Duration::from_secs(60),
        max_concurrent_exports: 8,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    // Send many items rapidly to trigger concurrent exports
    for _ in 0..8 {
        exporter.send_traces(vec![0x0A, 0x00]);
    }
    exporter.flush().await;

    assert!(
        max_concurrent.load(AtomOrd::SeqCst) > 1,
        "expected concurrent exports > 1, got {}",
        max_concurrent.load(AtomOrd::SeqCst)
    );

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_limits_concurrent_exports() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let concurrent = Arc::new(AtomicUsize::new(0));

    let concurrent_c = concurrent.clone();
    let max_concurrent_c = max_concurrent.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let conc = concurrent_c.clone();
            let max_conc = max_concurrent_c.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 65536];
                let _ = stream.read(&mut buf).await;
                let current = conc.fetch_add(1, AtomOrd::SeqCst) + 1;
                max_conc.fetch_max(current, AtomOrd::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                conc.fetch_sub(1, AtomOrd::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let max_exports = 2;
    let config = ExporterConfig {
        traces_url: Some(format!("http://{}/v1/traces", addr)),
        logs_url: None,
        metrics_url: None,
        batch_size: 1,
        flush_interval: Duration::from_secs(60),
        max_concurrent_exports: max_exports,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    for _ in 0..8 {
        exporter.send_traces(vec![0x0A, 0x00]);
    }
    exporter.flush().await;

    assert!(
        max_concurrent.load(AtomOrd::SeqCst) <= max_exports,
        "expected max concurrent <= {}, got {}",
        max_exports,
        max_concurrent.load(AtomOrd::SeqCst)
    );

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_sends_configured_headers_with_gzip_bodies_for_every_signal() {
    use crate::test_http::{collector, gunzip, header};
    use std::sync::atomic::Ordering;

    let mut collector = collector("503 Service Unavailable").await;
    collector.up.store(true, Ordering::SeqCst);
    let base = &collector.base;
    let exporter = Exporter::start_unchecked(
        ExporterConfig {
            metrics_url: Some(format!("{base}/v1/metrics")),
            headers: [("x-honeycomb-team", "secret-token")].into(),
            compression: Compression::Gzip,
            ..test_config(
                Some(format!("{base}/v1/traces")),
                Some(format!("{base}/v1/logs")),
            )
        },
        ExporterLimits::default(),
    )
    .unwrap();

    exporter.send_traces(vec![1; 8]);
    exporter.send_logs(vec![2; 8]);
    exporter.send_metrics(vec![3; 8]);
    exporter.flush().await;
    exporter.shutdown().await;

    let mut bodies = std::collections::BTreeMap::new();
    while let Ok((path, body)) = collector.delivered.try_recv() {
        bodies.insert(path, gunzip(&body));
    }
    assert_eq!(
        bodies,
        [
            ("/v1/logs".to_string(), vec![2; 8]),
            ("/v1/metrics".to_string(), vec![3; 8]),
            ("/v1/traces".to_string(), vec![1; 8]),
        ]
        .into()
    );
    let mut requests = 0;
    while let Ok((path, headers)) = collector.headers.try_recv() {
        requests += 1;
        assert_eq!(
            header(&headers, "x-honeycomb-team"),
            Some("secret-token"),
            "{path}"
        );
        assert_eq!(header(&headers, "content-encoding"), Some("gzip"), "{path}");
    }
    assert_eq!(requests, 3);
}

#[tokio::test]
async fn invalid_headers_fail_start_without_echoing_values() {
    let result = Exporter::start_unchecked(
        ExporterConfig {
            headers: [("x-api-key", "secret\ntoken")].into(),
            ..test_config(Some("http://127.0.0.1:1/v1/traces".into()), None)
        },
        ExporterLimits::default(),
    );
    let Err(error @ StartError::InvalidConfig(_)) = result else {
        panic!("expected InvalidConfig");
    };
    assert!(!error.to_string().contains("secret"), "{error}");
}

/// Without a disk spool too, the first export that finds an endpoint down
/// and the first one it accepts afterwards each print one line.
#[tokio::test]
async fn endpoint_outages_are_reported_when_they_start_and_end() {
    if let Some(stderr) = child_stderr(
        module_path!(),
        "endpoint_outages_are_reported_when_they_start_and_end",
    ) {
        let down = "Collector endpoint is down";
        let back = "Collector endpoint is back";
        assert_eq!(stderr.matches(down).count(), 1, "{stderr}");
        assert_eq!(stderr.matches(back).count(), 1, "{stderr}");
        assert!(stderr.find(down) < stderr.find(back), "{stderr}");
        return;
    }

    use crate::test_http::collector;
    use std::sync::atomic::Ordering;

    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let collector = collector("503 Service Unavailable").await;
    let mut config = test_config(Some(format!("{}/v1/traces", collector.base)), None);
    config.batch_size = 1;
    let mut limits = ExporterLimits::default();
    limits.export_timeout = Duration::from_millis(300);
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

    // Two failed exports: one outage, reported once.
    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    exporter.send_traces(vec![2; 4]);
    exporter.flush().await;
    // Two accepted exports: one recovery, reported once.
    collector.up.store(true, Ordering::SeqCst);
    exporter.send_traces(vec![3; 4]);
    exporter.flush().await;
    exporter.send_traces(vec![4; 4]);
    exporter.flush().await;
    exporter.shutdown().await;
}

#[tokio::test]
async fn unconfirmed_ack_is_counted_as_failed_without_retrying_or_spooling() {
    use crate::test_http::{read_request_with_headers, reply, TempDir};
    use rolly::spool::{Spool, SpoolConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = attempts.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = read_request_with_headers(&mut stream).await;
            seen.fetch_add(1, Ordering::SeqCst);
            // An HTTP success with a truncated OTLP acknowledgment.
            let _ = stream.write_all(&reply("200 OK", "", &[0x0a])).await;
        }
    });
    let dir = TempDir::new("unconfirmed-ack-stats");
    let spool_config = SpoolConfig::new(dir.0.clone());
    let mut limits = ExporterLimits::default();
    limits.disk = Some(spool_config.clone());
    let exporter = Exporter::start_unchecked(
        test_config(Some(format!("http://{base}/v1/traces")), None),
        limits,
    )
    .unwrap();
    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;

    let traces = exporter.stats().traces;
    assert_eq!((traces.exports_accepted, traces.exports_failed), (0, 1));
    assert_eq!(traces.down_for, None, "the endpoint did answer");
    exporter.shutdown().await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(!Spool::open(spool_config)
        .unwrap()
        .has_data(rolly::spool::Signal::Traces));
    server.abort();
}

#[tokio::test]
async fn stats_follow_an_outage_and_its_recovery() {
    use crate::test_http::collector;
    use std::sync::atomic::Ordering;

    let collector = collector("503 Service Unavailable").await;
    let mut config = test_config(Some(format!("{}/v1/traces", collector.base)), None);
    config.batch_size = 1;
    let mut limits = ExporterLimits::default();
    limits.export_timeout = Duration::from_millis(300);
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

    let stats = exporter.stats();
    assert!(stats.traces.configured && !stats.logs.configured && !stats.metrics.configured);
    assert_eq!(
        stats.traces,
        EndpointStats {
            configured: true,
            ..Default::default()
        }
    );

    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    let traces = exporter.stats().traces;
    assert_eq!((traces.exports_accepted, traces.exports_failed), (0, 1));
    assert!(traces.down_for.is_some(), "{traces:?}");

    collector.up.store(true, Ordering::SeqCst);
    exporter.send_traces(vec![2; 4]);
    exporter.flush().await;
    let stats = exporter.stats();
    assert_eq!(
        (stats.traces.exports_accepted, stats.traces.exports_failed),
        (1, 1)
    );
    assert_eq!(stats.traces.down_for, None);
    assert_eq!((stats.traces.queued_bytes, stats.in_flight_bytes), (0, 0));
    exporter.shutdown().await;
}
