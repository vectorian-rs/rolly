use super::*;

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
