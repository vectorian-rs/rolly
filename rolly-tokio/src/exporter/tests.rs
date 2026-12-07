use rolly::spool::SIGNALS;

use super::*;

#[test]
fn drop_counter_is_callable() {
    let _count = rolly::telemetry_dropped_total();
}

#[tokio::test]
async fn drop_counter_increments_on_channel_full() {
    let before = rolly::telemetry_dropped_total();
    // Capacity 2: fill channel, then the 3rd send should drop
    let (exporter, _rx) = Exporter::start_test_with_capacity(2, BackpressureStrategy::Drop);
    exporter.send_traces(vec![0x0A]);
    exporter.send_traces(vec![0x0A]);
    // Channel is full now
    exporter.send_traces(vec![0x0A]);
    let delta = rolly::telemetry_dropped_total() - before;
    assert!(delta >= 1, "expected at least 1 drop, got {}", delta);
}

#[tokio::test]
async fn drop_counter_increments_for_logs_and_traces() {
    let before = rolly::telemetry_dropped_total();
    let (exporter, _rx) = Exporter::start_test_with_capacity(1, BackpressureStrategy::Drop);
    exporter.send_traces(vec![0x0A]); // fills the channel
    exporter.send_traces(vec![0x0A]); // dropped
    exporter.send_logs(vec![0x0A]); // dropped
    let delta = rolly::telemetry_dropped_total() - before;
    assert!(delta >= 2, "expected at least 2 drops, got {}", delta);
}

fn test_config(traces_url: Option<String>, logs_url: Option<String>) -> ExporterConfig {
    ExporterConfig {
        traces_url,
        logs_url,
        metrics_url: None,
        batch_size: 512,
        flush_interval: Duration::from_secs(60),
        max_concurrent_exports: 4,
        backpressure_strategy: BackpressureStrategy::Drop,
    }
}

#[tokio::test]
async fn exporter_queues_and_flushes_without_panic() {
    let config = test_config(
        Some("http://127.0.0.1:1/v1/traces".to_string()),
        Some("http://127.0.0.1:1/v1/logs".to_string()),
    );
    let exporter = Exporter::start(config).unwrap();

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
    let exporter = Exporter::start(config).unwrap();

    tokio::time::timeout(Duration::from_secs(5), exporter.flush())
        .await
        .expect("flush should complete within timeout");

    exporter.shutdown().await;
}

#[tokio::test]
async fn stalled_collector_keeps_the_newest_payloads_within_budget() {
    use crate::test_http::{accept_request, OK};
    use tokio::io::AsyncWriteExt;
    use tokio::time::timeout;

    const COST: usize = 4 + PAYLOAD_OVERHEAD;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let exporter = Exporter::start_with_limits(
        ExporterConfig {
            metrics_url: Some(format!("{base}/v1/metrics")),
            traces_url: Some(format!("{base}/v1/traces")),
            logs_url: Some(format!("{base}/v1/logs")),
            batch_size: 1,
            flush_interval: Duration::from_secs(60),
            max_concurrent_exports: 2,
            ..ExporterConfig::default()
        },
        ExporterLimits {
            max_buffered_bytes: 6 * COST,
            max_metrics_snapshot_bytes: 4,
            export_timeout: Duration::from_secs(10),
            disk: None,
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
    assert_eq!(
        lock(&shared.snapshots.state).pending.as_deref(),
        Some(&[20; 4][..])
    );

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

#[tokio::test]
async fn a_panicking_snapshot_upload_releases_the_slot() {
    let shared = Arc::new(Shared {
        enabled: [true; 3],
        buffer: Arc::new(Buffer::new(1024, 1)),
        snapshots: SnapshotSlot {
            limit: 16,
            state: Mutex::default(),
            warned_oversized: AtomicBool::new(false),
        },
        wake: Notify::new(),
        full: AtomicBool::new(false),
    });
    shared.snapshots.replace(vec![1], &shared.wake);
    let (_, hold) = shared.take_snapshot().unwrap();
    shared.snapshots.replace(vec![2], &shared.wake);
    assert!(
        shared.take_snapshot().is_none(),
        "one snapshot upload at a time"
    );
    let result = tokio::spawn(async move {
        let _hold = hold;
        panic!("upload panicked");
    })
    .await;
    assert!(result.is_err());
    let (body, _) = shared.take_snapshot().unwrap();
    assert_eq!(body, Bytes::from_static(&[2]));
}

/// Run `test` again in a child process, alone and with `--nocapture`, and
/// assert that it passes there. Returns `true` inside the child, which runs
/// the test body: it has the real stderr and the global drop counter to
/// itself.
fn in_child_process(test: &str) -> bool {
    const CHILD: &str = "ROLLY_TOKIO_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("exporter::tests::{test}"),
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // `--exact` with a stale name runs nothing and still succeeds.
    assert!(stdout.contains("1 passed"), "no test named {test} ran");
    false
}

/// libtest captures test output, so only a child process reaches the real
/// stderr, whose lock this test holds.
#[test]
fn a_full_buffer_never_blocks_producers_on_stderr() {
    if !in_child_process("a_full_buffer_never_blocks_producers_on_stderr") {
        return;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _context = runtime.enter();
    let exporter = Exporter::start_with_limits(
        test_config(Some("http://127.0.0.1:1/v1/traces".to_string()), None),
        ExporterLimits {
            max_buffered_bytes: 2 * (4 + PAYLOAD_OVERHEAD),
            ..ExporterLimits::default()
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

#[test]
fn sends_after_the_worker_is_gone_are_refused_and_counted() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let exporter = runtime.block_on(async {
        Exporter::start(test_config(
            Some("http://127.0.0.1:1/v1/traces".to_string()),
            None,
        ))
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
    let exporter = Exporter::start(test_config(Some(url), None)).unwrap();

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

fn spooling_exporter(base: &str, dir: &std::path::Path) -> (ExporterConfig, ExporterLimits) {
    (
        ExporterConfig {
            traces_url: Some(format!("{base}/v1/traces")),
            batch_size: 1,
            flush_interval: Duration::from_secs(60),
            ..ExporterConfig::default()
        },
        ExporterLimits {
            export_timeout: Duration::from_millis(300),
            disk: Some(SpoolConfig::new(dir.to_path_buf())),
            ..ExporterLimits::default()
        },
    )
}

fn spool_is_empty(dir: &std::path::Path) -> bool {
    let spool = rolly::spool::Spool::open(SpoolConfig::new(dir.to_path_buf())).unwrap();
    !(0..SIGNALS.len()).any(|signal| spool.has_data(signal))
}

#[tokio::test]
async fn an_unavailable_collector_spools_then_replays_in_order() {
    use crate::test_http::{collector, TempDir};
    use std::sync::atomic::Ordering;
    use tokio::time::timeout;

    let dir = TempDir::new("replay");
    let mut collector = collector("503 Service Unavailable").await;
    let (config, limits) = spooling_exporter(&collector.base, &dir.0);
    let exporter = Exporter::start_with_limits(config, limits).unwrap();

    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    let attempts = collector.attempts.load(Ordering::SeqCst);
    assert!(attempts >= 1);
    // The collector looks down: the next batch goes to disk untried.
    exporter.send_traces(vec![2; 4]);
    exporter.flush().await;
    assert_eq!(collector.attempts.load(Ordering::SeqCst), attempts);

    // A probe about a second later fails and keeps the data...
    timeout(Duration::from_secs(5), async {
        while collector.attempts.load(Ordering::SeqCst) == attempts {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // ...and the next one replays both batches, oldest first, as one request.
    collector.up.store(true, Ordering::SeqCst);
    let request = timeout(Duration::from_secs(10), collector.delivered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request, ("/v1/traces".into(), [[1; 4], [2; 4]].concat()));
    exporter.shutdown().await;
    assert!(spool_is_empty(&dir.0));
}

#[tokio::test]
async fn oversized_degraded_batches_count_each_payload_once() {
    use crate::test_http::{collector_asking_to_wait, TempDir};

    if !in_child_process("oversized_degraded_batches_count_each_payload_once") {
        return;
    }

    let dir = TempDir::new("oversized-degraded");
    // No probe within the test: the collector asks to wait a minute.
    let collector = collector_asking_to_wait("503 Service Unavailable", 60).await;
    let (mut config, mut limits) = spooling_exporter(&collector.base, &dir.0);
    config.batch_size = 2;
    limits.disk.as_mut().unwrap().max_bytes = 32;
    let exporter = Exporter::start_with_limits(config, limits).unwrap();

    // Establish an outage with a small batch that fits on disk.
    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    let attempts = collector.attempts.load(Ordering::SeqCst);
    assert!(attempts > 0);
    let before = rolly::telemetry_dropped_total();

    // These form one batch too large to spool and are not sent over HTTP.
    exporter.send_traces(vec![2; 32]);
    exporter.send_traces(vec![3; 32]);
    exporter.flush().await;
    assert_eq!(collector.attempts.load(Ordering::SeqCst), attempts);
    assert_eq!(rolly::telemetry_dropped_total() - before, 2);
    exporter.shutdown().await;
}

// Breaks a disk write by replacing a directory the spool has a file open in.
#[cfg(unix)]
#[tokio::test]
async fn failed_disk_writes_count_as_drops_only_for_batches_never_sent() {
    use crate::test_http::{collector_asking_to_wait, TempDir};

    if !in_child_process("failed_disk_writes_count_as_drops_only_for_batches_never_sent") {
        return;
    }

    let dir = TempDir::new("failed-write");
    let collector = collector_asking_to_wait("503 Service Unavailable", 60).await;
    let (config, mut limits) = spooling_exporter(&collector.base, &dir.0);
    limits.disk.as_mut().unwrap().max_bytes = 40;
    let exporter = Exporter::start_with_limits(config, limits).unwrap();

    // An outage: this batch is spooled, and later ones go straight to disk.
    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    let attempts = collector.attempts.load(Ordering::SeqCst);
    assert!(attempts > 0);

    // The next write must delete that batch's segment to make room. Put a
    // file where its directory was, so that fails.
    let traces = dir.0.join(SIGNALS[TRACES]);
    std::fs::rename(&traces, dir.0.join("moved")).unwrap();
    std::fs::write(&traces, b"").unwrap();

    // Never sent and not stored: a drop.
    let before = rolly::telemetry_dropped_total();
    exporter.send_traces(vec![2; 20]);
    exporter.flush().await;
    assert_eq!(collector.attempts.load(Ordering::SeqCst), attempts);
    assert_eq!(rolly::telemetry_dropped_total() - before, 1);

    // The spool is off now. A failed upload is a failed delivery, not a drop.
    exporter.send_traces(vec![3; 4]);
    exporter.flush().await;
    assert!(collector.attempts.load(Ordering::SeqCst) > attempts);
    assert_eq!(rolly::telemetry_dropped_total() - before, 1);
    exporter.shutdown().await;
}

#[tokio::test]
async fn spooled_batches_survive_an_exporter_restart() {
    use crate::test_http::{collector, TempDir};
    use std::sync::atomic::Ordering;
    use tokio::time::timeout;

    let dir = TempDir::new("restart");
    let mut collector = collector("503 Service Unavailable").await;
    let (config, limits) = spooling_exporter(&collector.base, &dir.0);
    let exporter = Exporter::start_with_limits(config.clone(), limits.clone()).unwrap();
    exporter.send_traces(vec![7; 4]);
    exporter.shutdown().await;
    assert!(!spool_is_empty(&dir.0));

    collector.up.store(true, Ordering::SeqCst);
    let exporter = Exporter::start_with_limits(config, limits).unwrap();
    let request = timeout(Duration::from_secs(5), collector.delivered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request, ("/v1/traces".into(), vec![7; 4]));
    exporter.shutdown().await;
    assert!(spool_is_empty(&dir.0));
}

#[tokio::test]
async fn rejected_batches_and_snapshots_are_never_spooled() {
    use crate::test_http::{collector, TempDir};
    use std::sync::atomic::Ordering;

    let dir = TempDir::new("rejected");
    let rejecting = collector("400 Bad Request").await;
    let unavailable = collector("503 Service Unavailable").await;
    let (mut config, limits) = spooling_exporter(&rejecting.base, &dir.0);
    config.metrics_url = Some(format!("{}/v1/metrics", unavailable.base));
    let exporter = Exporter::start_with_limits(config, limits).unwrap();
    exporter.send_traces(vec![1; 4]);
    exporter.send_metrics_snapshot(vec![2; 4]);
    exporter.shutdown().await;
    assert_eq!(rejecting.attempts.load(Ordering::SeqCst), 1);
    assert!(unavailable.attempts.load(Ordering::SeqCst) >= 1);
    assert!(spool_is_empty(&dir.0));
}

#[tokio::test]
async fn replay_keeps_spooled_data_the_collector_did_not_take() {
    use crate::test_http::{collector, TempDir};
    use std::sync::atomic::Ordering;

    let dir = TempDir::new("kept");
    let unavailable = collector("503 Service Unavailable").await;
    let (config, limits) = spooling_exporter(&unavailable.base, &dir.0);
    let exporter = Exporter::start_with_limits(config, limits).unwrap();
    exporter.send_traces(vec![1; 4]);
    exporter.shutdown().await;
    assert!(!spool_is_empty(&dir.0));

    // Authentication failures say nothing about the data: keep it.
    let unauthorized = collector("401 Unauthorized").await;
    let (config, limits) = spooling_exporter(&unauthorized.base, &dir.0);
    let exporter = Exporter::start_with_limits(config, limits).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while unauthorized.attempts.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    exporter.shutdown().await;
    assert_eq!(unauthorized.attempts.load(Ordering::SeqCst), 1);
    assert!(!spool_is_empty(&dir.0));
}

#[tokio::test]
async fn rejected_merged_replays_shrink_until_drained() {
    use crate::test_http::{accept_request, reply, TempDir, OK};
    use tokio::io::AsyncWriteExt;

    let too_large = reply("413 Payload Too Large", "", b"");
    let invalid = reply("400 Bad Request", "", b"");
    let unavailable = reply("503 Service Unavailable", "Retry-After: 1\r\n", b"");
    let batches = |ids: &[u8]| -> Vec<u8> { ids.iter().flat_map(|&id| [id; 4]).collect() };
    let scenarios: [&[(&[u8], &[u8])]; 2] = [
        // The collector takes at most two batches per request.
        &[(&[1, 2, 3, 4], &too_large), (&[1, 2], OK), (&[3, 4], OK)],
        // Batch 1 is invalid: only it is deleted.
        &[
            (&[1, 2, 3, 4], &invalid),
            (&[1, 2], &invalid),
            (&[1], &invalid),
            (&[2], OK),
            (&[3], OK),
            (&[4], OK),
        ],
    ];
    for steps in scenarios {
        let dir = TempDir::new("split-replay");
        let mut spool = rolly::spool::Spool::open(SpoolConfig::new(dir.0.clone())).unwrap();
        for id in 1..=4 {
            spool.append(TRACES, &[id; 4], 1).unwrap();
        }
        drop(spool);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (config, limits) = spooling_exporter(&base, &dir.0);
        let exporter = Exporter::start_with_limits(config, limits).unwrap();
        for &(ids, answer) in steps {
            let (mut socket, (path, body)) = accept_request(&listener).await;
            assert_eq!(path, "/v1/traces");
            assert_eq!(body, batches(ids));
            socket.write_all(answer).await.unwrap();
        }
        // Wait for the last replay to finish.
        exporter.flush().await;

        // The next outage spools two batches...
        exporter.send_traces(vec![5; 4]);
        let (mut socket, (_, body)) = accept_request(&listener).await;
        assert_eq!(body, batches(&[5]));
        socket.write_all(&unavailable).await.unwrap();
        exporter.flush().await;
        exporter.send_traces(vec![6; 4]);
        exporter.flush().await;
        // ...which replay merged again, at the full size.
        let (mut socket, (_, body)) = accept_request(&listener).await;
        assert_eq!(body, batches(&[5, 6]));
        socket.write_all(OK).await.unwrap();
        exporter.shutdown().await;
        assert!(spool_is_empty(&dir.0));
    }
}

/// Spool `batches` of four bytes each, one item per batch, for traces.
fn spool_traces(dir: &std::path::Path, batches: &[u8]) {
    let mut spool = rolly::spool::Spool::open(SpoolConfig::new(dir.to_path_buf())).unwrap();
    for &id in batches {
        spool.append(TRACES, &[id; 4], 1).unwrap();
    }
}

#[tokio::test]
async fn unanswered_merged_replays_shrink() {
    use crate::test_http::{accept_request, TempDir, OK};
    use tokio::io::AsyncWriteExt;

    let dir = TempDir::new("unanswered-replay");
    spool_traces(&dir.0, &[1, 2]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (config, limits) = spooling_exporter(&base, &dir.0);
    let exporter = Exporter::start_with_limits(config, limits).unwrap();

    // No answer within the 300 ms deadline...
    let (silent, (_, body)) = accept_request(&listener).await;
    assert_eq!(body, [[1; 4], [2; 4]].concat());
    // ...so after the probe delay, each batch goes on its own.
    for id in [1, 2] {
        let (mut socket, (_, body)) = accept_request(&listener).await;
        assert_eq!(body, [id; 4]);
        socket.write_all(OK).await.unwrap();
    }
    drop(silent);
    exporter.flush().await;
    exporter.shutdown().await;
    assert!(spool_is_empty(&dir.0));
}

#[tokio::test]
async fn a_failed_replay_does_not_hold_back_new_batches() {
    use crate::test_http::{accept_request, reply, TempDir, OK};
    use tokio::io::AsyncWriteExt;

    let dir = TempDir::new("failed-replay");
    spool_traces(&dir.0, &[1]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (config, limits) = spooling_exporter(&base, &dir.0);
    let exporter = Exporter::start_with_limits(config, limits).unwrap();

    // The collector fails the spooled batch, but it is up...
    let (mut socket, (_, body)) = accept_request(&listener).await;
    assert_eq!(body, [1; 4]);
    socket
        .write_all(&reply("500 Internal Server Error", "", b""))
        .await
        .unwrap();
    exporter.flush().await;
    // ...so new batches are still sent, while the spooled one waits.
    exporter.send_traces(vec![2; 4]);
    let (mut socket, (_, body)) = accept_request(&listener).await;
    assert_eq!(body, [2; 4]);
    socket.write_all(OK).await.unwrap();
    exporter.shutdown().await;
    assert!(!spool_is_empty(&dir.0));
}

#[tokio::test]
async fn an_unavailable_endpoint_does_not_hold_back_other_signals() {
    use crate::test_http::{collector, TempDir};
    use std::sync::atomic::Ordering;

    let dir = TempDir::new("per_signal");
    let traces = collector("503 Service Unavailable").await;
    let mut logs = collector("503 Service Unavailable").await;
    logs.up.store(true, Ordering::SeqCst);
    let (mut config, limits) = spooling_exporter(&traces.base, &dir.0);
    config.logs_url = Some(format!("{}/v1/logs", logs.base));
    let exporter = Exporter::start_with_limits(config, limits).unwrap();

    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    let trace_attempts = traces.attempts.load(Ordering::SeqCst);
    // Traces now go to disk untried; logs are still sent.
    exporter.send_traces(vec![2; 4]);
    exporter.send_logs(vec![3; 4]);
    exporter.flush().await;
    assert_eq!(traces.attempts.load(Ordering::SeqCst), trace_attempts);
    assert_eq!(
        logs.delivered.try_recv().unwrap(),
        ("/v1/logs".into(), vec![3; 4])
    );
    exporter.shutdown().await;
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
    let exporter = Exporter::start(config).unwrap();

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
    let exporter = Exporter::start(config).unwrap();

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
    };
    let exporter = Exporter::start(config).unwrap();

    // Send exactly batch_size items
    let payload = vec![0x0A, 0x00]; // minimal protobuf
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
    };
    let exporter = Exporter::start(config).unwrap();

    // Send 1 item — won't reach batch_size, must flush on interval
    exporter.send_traces(vec![0x0A, 0x00]);

    // Should arrive within ~500ms (interval + processing)
    let result = tokio::time::timeout(Duration::from_millis(1000), done_rx.recv()).await;
    assert!(result.is_ok(), "data should arrive via interval flush");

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
    };
    let exporter = Exporter::start(config).unwrap();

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
    };
    let exporter = Exporter::start(config).unwrap();

    exporter.send_traces(vec![0x0A, 0x00]);
    exporter.shutdown().await;

    // Shutdown should have drained the batch
    let result = tokio::time::timeout(Duration::from_millis(500), done_rx.recv()).await;
    assert!(result.is_ok(), "shutdown should drain remaining batch");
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
    };
    let exporter = Exporter::start(config).unwrap();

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
    };
    let exporter = Exporter::start(config).unwrap();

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
    };
    let exporter = Exporter::start(config).unwrap();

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
