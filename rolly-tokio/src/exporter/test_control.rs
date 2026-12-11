use super::test_support::test_config;
use super::*;

#[tokio::test]
async fn exporter_queues_and_flushes_without_panic() {
    let config = test_config(
        Some("http://127.0.0.1:1/v1/traces".to_string()),
        Some("http://127.0.0.1:1/v1/logs".to_string()),
    );
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    exporter.send_traces(vec![0x0A, 0x00]);
    exporter.send_logs(vec![0x0A, 0x00]);

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_flush_completes() {
    let config = test_config(
        Some("http://127.0.0.1:1/v1/traces".to_string()),
        Some("http://127.0.0.1:1/v1/logs".to_string()),
    );
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    tokio::time::timeout(Duration::from_secs(5), exporter.flush())
        .await
        .expect("flush should complete within timeout");

    exporter.shutdown().await;
}

#[tokio::test]
async fn an_earlier_shutdown_deadline_shortens_an_existing_drain() {
    use tokio::{net::TcpListener, time::timeout};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    let exporter =
        Exporter::start_unchecked(test_config(Some(url), None), ExporterLimits::default()).unwrap();
    let Transport::Http(_, shared) = &exporter.transport else {
        unreachable!()
    };
    exporter.send_traces(vec![0x0a, 0x00]);
    shared.request_shutdown(Instant::now() + Duration::from_secs(2));
    // The first drain must be in progress before we tighten its deadline.
    let (_stalled, _) = timeout(Duration::from_secs(1), listener.accept())
        .await
        .unwrap()
        .unwrap();
    shared.request_shutdown(Instant::now() + Duration::from_millis(50));
    let mut stopped = shared.stopped.clone();
    assert!(timeout(Duration::from_millis(400), stopped.changed())
        .await
        .unwrap()
        .is_err());
}

#[test]
fn sends_after_the_worker_is_gone_are_refused_and_counted() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let exporter = runtime.block_on(async {
        Exporter::start_unchecked(
            test_config(Some("http://127.0.0.1:1/v1/traces".to_string()), None),
            ExporterLimits::default(),
        )
        .unwrap()
    });
    let Transport::Http(_, shared) = &exporter.transport else {
        unreachable!()
    };
    exporter.send_traces(vec![1; 4]);
    exporter.send_traces(vec![2; 4]);
    let before = rolly::telemetry_dropped_total();
    // The worker ends with its runtime, without a shutdown.
    drop(runtime);
    exporter.send_traces(vec![3; 4]);
    assert_eq!(shared.buffer.usage(), (0, 0));
    assert!(rolly::telemetry_dropped_total() - before >= 3);
}

#[tokio::test]
async fn flushes_whose_callers_gave_up_are_skipped() {
    use crate::test_http::{accept_request, OK};
    use tokio::io::AsyncWriteExt;
    use tokio::time::timeout;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    let exporter =
        Exporter::start_unchecked(test_config(Some(url), None), ExporterLimits::default()).unwrap();

    // A flush gives up while its upload stalls.
    exporter.send_traces(vec![1; 4]);
    assert!(timeout(Duration::from_millis(100), exporter.flush())
        .await
        .is_err());
    let (mut stalled, request) = accept_request(&listener).await;
    assert_eq!(request, ("/v1/traces".into(), vec![1; 4]));

    // Start more flushes than the queue can hold while the worker is
    // stalled. Poll each once and cancel it, as a timeout would.
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };
    exporter.send_traces(vec![2; 4]);
    let Transport::Http(tx, _) = &exporter.transport else {
        unreachable!()
    };
    for n in 1..=CONTROL_CAPACITY + 4 {
        {
            let mut flush = std::pin::pin!(exporter.flush());
            poll_fn(|cx| {
                assert!(flush.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        assert_eq!(tx.capacity(), CONTROL_CAPACITY.saturating_sub(n));
    }
    // Draining for any of the abandoned commands would send the new payload.
    stalled.write_all(OK).await.unwrap();
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "a flush nobody waits for started a drain"
    );

    // A flush that waits still gets its drain.
    let flush = tokio::spawn({
        let exporter = exporter.clone();
        async move { exporter.flush().await }
    });
    let (mut upload, request) = accept_request(&listener).await;
    assert_eq!(request, ("/v1/traces".into(), vec![2; 4]));
    upload.write_all(OK).await.unwrap();
    timeout(Duration::from_secs(2), flush)
        .await
        .unwrap()
        .unwrap();
    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_explicit_flush_drains_batch() {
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
        batch_size: 100, // large — won't trigger automatically
        flush_interval: Duration::from_secs(60), // long — won't trigger on time
        max_concurrent_exports: 4,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    exporter.send_traces(vec![0x0A, 0x00]);
    exporter.flush().await;

    // Should have been sent by now
    let result = tokio::time::timeout(Duration::from_millis(500), done_rx.recv()).await;
    assert!(result.is_ok(), "flush should drain pending batch");

    exporter.shutdown().await;
}

#[tokio::test]
async fn exporter_shutdown_drains_remaining_batch() {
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
        batch_size: 100,
        flush_interval: Duration::from_secs(60),
        max_concurrent_exports: 4,
        backpressure_strategy: BackpressureStrategy::Drop,
        ..ExporterConfig::default()
    };
    let exporter = Exporter::start_unchecked(config, ExporterLimits::default()).unwrap();

    exporter.send_traces(vec![0x0A, 0x00]);
    exporter.shutdown().await;

    // Shutdown should have drained the batch
    let result = tokio::time::timeout(Duration::from_millis(500), done_rx.recv()).await;
    assert!(result.is_ok(), "shutdown should drain remaining batch");
}
