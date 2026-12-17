use crate::exporter::*;
use crate::test_http::{read_request, OK};
use crate::ExporterLimits;

#[tokio::test]
async fn exporter_batches_traces_up_to_batch_size() {
    use tokio::io::AsyncWriteExt;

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
                let (_, body) = read_request(&mut stream).await;
                let _ = body_tx.send(body).await;
                let _ = stream.write_all(OK).await;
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
    use tokio::io::AsyncWriteExt;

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
                read_request(&mut stream).await;
                let _ = stream.write_all(OK).await;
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
    use tokio::io::AsyncWriteExt;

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
                let (path, _) = read_request(&mut stream).await;
                let _ = path_tx.send(path).await;
                let _ = stream.write_all(OK).await;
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
