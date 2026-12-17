use super::support::{in_child_process, test_config};
use crate::buffer::PAYLOAD_OVERHEAD;
use crate::exporter::*;
use crate::ExporterLimits;

/// Pause the production worker by doing all sends on a current-thread runtime
/// without yielding. The byte budget, not an mpsc slot count, limits admission.
#[tokio::test]
async fn concurrent_producers_evict_exactly_the_excess_bytes() {
    if !in_child_process(
        module_path!(),
        "concurrent_producers_evict_exactly_the_excess_bytes",
    ) {
        return;
    }
    const COST: usize = 8 + PAYLOAD_OVERHEAD;
    let mut limits = ExporterLimits::default();
    limits.max_buffered_bytes = 4 * COST;
    let exporter = Exporter::start_unchecked(
        test_config(Some("http://127.0.0.1:1/v1/traces".into()), None),
        limits,
    )
    .unwrap();
    let before = rolly::telemetry_dropped_total();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..16 {
                    exporter.send_traces(vec![1; 8]);
                }
            });
        }
    });
    assert_eq!(exporter.stats().traces.queued_bytes, 4 * COST);
    assert_eq!(rolly::telemetry_dropped_total() - before, 64 - 4);
}

#[tokio::test]
async fn stalled_collector_keeps_the_newest_payloads_within_budget() {
    use crate::test_http::{accept_request, OK};
    use tokio::io::AsyncWriteExt;
    use tokio::time::timeout;

    const COST: usize = 4 + PAYLOAD_OVERHEAD;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let exporter = Exporter::start_unchecked(
        ExporterConfig {
            metrics_url: Some(format!("{base}/v1/metrics")),
            traces_url: Some(format!("{base}/v1/traces")),
            logs_url: Some(format!("{base}/v1/logs")),
            batch_size: 1,
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: 2,
            ..ExporterConfig::default()
        },
        {
            let mut limits = ExporterLimits::default();
            limits.max_buffered_bytes = 6 * COST;
            limits.max_metrics_snapshot_bytes = 4;
            limits.export_timeout = Duration::from_secs(10);
            limits.disk = None;
            limits
        },
    )
    .unwrap();
    let Transport::Http(_, shared) = &exporter.transport else {
        unreachable!()
    };

    // Occupy both upload slots with a stalled snapshot and trace upload.
    exporter.send_metrics_snapshot(vec![1; 4]);
    let (mut metrics, request) = accept_request(&listener).await;
    assert_eq!(request, ("/v1/metrics".into(), vec![1; 4]));
    exporter.send_traces(vec![11; 4]);
    let (mut traces, request) = accept_request(&listener).await;
    assert_eq!(request, ("/v1/traces".into(), vec![11; 4]));

    // Five logs fit beside the trace upload; the oldest four are dropped.
    let before = rolly::telemetry_dropped_total();
    for n in 12..=20 {
        exporter.send_logs(vec![n; 4]);
        exporter.send_metrics_snapshot(vec![n; 4]);
    }
    exporter.send_metrics_snapshot(vec![21; 5]); // cannot displace the valid snapshot
    assert_eq!(shared.buffer.usage(), (5 * COST, COST));
    assert!(rolly::telemetry_dropped_total() - before >= 5);

    // Once the trace upload ends, the newest logs follow in order.
    traces.write_all(OK).await.unwrap();
    for n in 16..=20 {
        let (mut log, request) = accept_request(&listener).await;
        assert_eq!(request, ("/v1/logs".into(), vec![n; 4]));
        log.write_all(OK).await.unwrap();
    }
    // Metrics never start a second upload while the first is stalled.
    metrics.write_all(OK).await.unwrap();
    let (mut newest, request) = accept_request(&listener).await;
    assert_eq!(request, ("/v1/metrics".into(), vec![20; 4]));
    newest.write_all(OK).await.unwrap();
    timeout(Duration::from_secs(2), exporter.shutdown())
        .await
        .unwrap();
    assert_eq!(shared.buffer.usage(), (0, 0));
}

/// libtest captures test output, so only a child process reaches the real
/// stderr, whose lock this test holds.
#[test]
fn a_full_buffer_never_blocks_producers_on_stderr() {
    if !in_child_process(
        module_path!(),
        "a_full_buffer_never_blocks_producers_on_stderr",
    ) {
        return;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _context = runtime.enter();
    let exporter = Exporter::start_unchecked(
        test_config(Some("http://127.0.0.1:1/v1/traces".to_string()), None),
        {
            let mut limits = ExporterLimits::default();
            limits.max_buffered_bytes = 2 * (4 + PAYLOAD_OVERHEAD);
            limits
        },
    )
    .unwrap();
    // Nothing polls the runtime, so the worker never runs here.
    let stderr = std::io::stderr().lock();
    let producer = std::thread::spawn(move || {
        for n in 0..3 {
            exporter.send_traces(vec![n; 4]); // the third one overflows
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !producer.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let finished = producer.is_finished();
    drop(stderr);
    assert!(finished, "a producer blocked on stderr");
}

#[tokio::test]
async fn requests_stay_within_the_request_limit() {
    use crate::test_http::{accept_request, OK};
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/traces", listener.local_addr().unwrap());
    let mut config = test_config(Some(url), None);
    config.batch_size = 3;
    let mut limits = ExporterLimits::default();
    limits.max_request_bytes = 8;
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

    let before = rolly::telemetry_dropped_total();
    exporter.send_traces(vec![9; 9]); // larger than any request may be
    assert!(
        rolly::telemetry_dropped_total() > before,
        "counted as dropped"
    );
    for byte in 1..=3 {
        exporter.send_traces(vec![byte; 4]);
    }
    // A full batch of three would be 12 bytes: two go together, one waits.
    let mut bodies = Vec::new();
    let flush = tokio::spawn({
        let exporter = exporter.clone();
        async move { exporter.flush().await }
    });
    for _ in 0..2 {
        let (mut stream, (_, body)) = accept_request(&listener).await;
        stream.write_all(OK).await.unwrap();
        bodies.push(body);
    }
    flush.await.unwrap();
    bodies.sort();
    assert_eq!(bodies, [[[1; 4], [2; 4]].concat(), vec![3; 4]]);
    exporter.shutdown().await;
}
