use super::test_support::test_config;
use super::*;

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
