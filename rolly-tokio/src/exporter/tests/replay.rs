use rolly::spool::{Signal, SpoolConfig};
use std::sync::atomic::Ordering;

use super::support::in_child_process;
use crate::exporter::*;
use crate::ExporterLimits;

fn spooling_exporter(base: &str, dir: &std::path::Path) -> (ExporterConfig, ExporterLimits) {
    (
        ExporterConfig {
            traces_url: Some(format!("{base}/v1/traces")),
            batch_size: 1,
            flush_interval: Duration::from_secs(60),
            ..ExporterConfig::default()
        },
        {
            let mut limits = ExporterLimits::default();
            limits.export_timeout = Duration::from_millis(300);
            limits.disk = Some(SpoolConfig::new(dir.to_path_buf()));
            limits
        },
    )
}

fn spool_is_empty(dir: &std::path::Path) -> bool {
    let spool = rolly::spool::Spool::open(SpoolConfig::new(dir.to_path_buf())).unwrap();
    !SIGNALS.into_iter().any(|signal| spool.has_data(signal))
}

#[tokio::test]
async fn an_unavailable_collector_spools_then_replays_in_order() {
    use crate::test_http::{collector, TempDir};
    use tokio::time::timeout;

    let dir = TempDir::new("replay");
    let mut collector = collector("503 Service Unavailable").await;
    let (config, limits) = spooling_exporter(&collector.base, &dir.0);
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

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
async fn shutdown_expiry_preserves_unacknowledged_spool_data() {
    use crate::test_http::TempDir;
    use rolly::spool::Spool;
    use tokio::{net::TcpListener, time::timeout};

    let dir = TempDir::new("shutdown-replay");
    let spool_config = SpoolConfig::new(dir.0.clone());
    let body = [0x0a, 0x00];
    {
        let mut spool = Spool::open(spool_config.clone()).unwrap();
        spool.append(Signal::Traces, &body, 1).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (config, mut limits) = spooling_exporter(
        &format!("http://{}", listener.local_addr().unwrap()),
        &dir.0,
    );
    limits.export_timeout = Duration::from_secs(2);
    limits.shutdown_timeout = Duration::from_millis(100);
    let exporter = Exporter::start_unchecked(config, limits).unwrap();
    let (_stalled, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    exporter.shutdown().await;
    let reopened = timeout(Duration::from_secs(2), async {
        loop {
            match Spool::open(spool_config.clone()) {
                Ok(spool) => break spool,
                Err(error) if error.kind() == std::io::ErrorKind::ResourceBusy => {
                    tokio::task::yield_now().await
                }
                Err(error) => panic!("spool did not reopen: {error}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(reopened.has_data(Signal::Traces));
}

#[tokio::test]
async fn replayed_batches_carry_headers_and_are_gzipped_from_uncompressed_spool() {
    use crate::test_http::{collector, gunzip, header, TempDir};
    use tokio::time::timeout;

    let dir = TempDir::new("replay-headers-gzip");
    let mut collector = collector("503 Service Unavailable").await;
    let (mut config, limits) = spooling_exporter(&collector.base, &dir.0);
    config.headers = [("x-api-key", "secret-token")].into();
    config.compression = Compression::Gzip;
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

    // The first batch fails and is spooled; the second goes to disk untried.
    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    exporter.send_traces(vec![2; 4]);
    exporter.flush().await;
    collector.up.store(true, Ordering::SeqCst);
    let (path, body) = timeout(Duration::from_secs(10), collector.delivered.recv())
        .await
        .unwrap()
        .unwrap();
    exporter.shutdown().await;

    // One merged replay. Had the spool kept compressed batches, this would
    // be two gzip streams wrapped in a third, not the raw batches.
    assert_eq!(path, "/v1/traces");
    assert_eq!(gunzip(&body), [[1; 4], [2; 4]].concat());
    assert!(spool_is_empty(&dir.0));
    // Every attempt: the failed upload, any failed probes, and the replay.
    let mut attempts = 0;
    while let Ok((_, headers)) = collector.headers.try_recv() {
        attempts += 1;
        assert_eq!(header(&headers, "x-api-key"), Some("secret-token"));
        assert_eq!(header(&headers, "content-encoding"), Some("gzip"));
    }
    assert!(attempts >= 2, "{attempts} requests");
}

#[tokio::test]
async fn oversized_degraded_batches_count_each_payload_once() {
    use crate::test_http::{collector_asking_to_wait, TempDir};

    if !in_child_process(
        module_path!(),
        "oversized_degraded_batches_count_each_payload_once",
    ) {
        return;
    }

    let dir = TempDir::new("oversized-degraded");
    // No probe within the test: the collector asks to wait a minute.
    let collector = collector_asking_to_wait("503 Service Unavailable", 60).await;
    let (mut config, mut limits) = spooling_exporter(&collector.base, &dir.0);
    config.batch_size = 2;
    limits.disk.as_mut().unwrap().max_bytes = 32;
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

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

    if !in_child_process(
        module_path!(),
        "failed_disk_writes_count_as_drops_only_for_batches_never_sent",
    ) {
        return;
    }

    let dir = TempDir::new("failed-write");
    let collector = collector_asking_to_wait("503 Service Unavailable", 60).await;
    let (config, mut limits) = spooling_exporter(&collector.base, &dir.0);
    limits.disk.as_mut().unwrap().max_bytes = 40;
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

    // An outage: this batch is spooled, and later ones go straight to disk.
    exporter.send_traces(vec![1; 4]);
    exporter.flush().await;
    let attempts = collector.attempts.load(Ordering::SeqCst);
    assert!(attempts > 0);

    // The next write must delete that batch's segment to make room. Put a
    // file where its directory was, so that fails.
    let traces = dir.0.join(Signal::Traces.directory_name());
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
    use tokio::time::timeout;

    let dir = TempDir::new("restart");
    let mut collector = collector("503 Service Unavailable").await;
    let (config, limits) = spooling_exporter(&collector.base, &dir.0);
    let exporter = Exporter::start_unchecked(config.clone(), limits.clone()).unwrap();
    exporter.send_traces(vec![7; 4]);
    exporter.shutdown().await;
    assert!(!spool_is_empty(&dir.0));

    collector.up.store(true, Ordering::SeqCst);
    let exporter = Exporter::start_unchecked(config, limits).unwrap();
    let request = timeout(Duration::from_secs(5), collector.delivered.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request, ("/v1/traces".into(), vec![7; 4]));
    exporter.shutdown().await;
    assert!(spool_is_empty(&dir.0));
}

#[tokio::test]
async fn composed_loop_skips_disk_but_ordinary_metrics_spool() {
    use crate::test_http::{collector, TempDir};

    let dir = TempDir::new("composed-metrics");
    let mut unavailable = collector("503 Service Unavailable").await;
    let (mut config, limits) = spooling_exporter(&unavailable.base, &dir.0);
    config.metrics_url = Some(format!("{}/v1/metrics", unavailable.base));
    let exporter = Exporter::start_unchecked(config, limits).unwrap();
    rolly::counter("composed_loop_test", "").add(1, &[]);
    let periodic = crate::spawn_metrics_loop(
        rolly::MetricsExportConfig::new("test"),
        Arc::new(exporter.clone()),
        Duration::from_millis(20),
    );
    let (path, _) = tokio::time::timeout(Duration::from_secs(5), unavailable.headers.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(path, "/v1/metrics");
    periodic.abort();
    let _ = periodic.await;
    exporter.flush().await;

    // The failed periodic upload must not have joined the ordinary queue.
    let ordinary = vec![1; 4];
    exporter.send_metrics(ordinary.clone());
    exporter.shutdown().await;
    let mut spool = rolly::spool::Spool::open(SpoolConfig::new(dir.0.clone())).unwrap();
    let (chunk, _) = spool.read(Signal::Metrics, usize::MAX).unwrap();
    let chunk = chunk.unwrap();
    assert_eq!(chunk.body, ordinary);
    spool.consume(&chunk).unwrap();
    assert!(!spool.has_data(Signal::Metrics));
}

#[tokio::test]
async fn rejected_batches_and_snapshots_are_never_spooled() {
    use crate::test_http::{collector, TempDir};

    let dir = TempDir::new("rejected");
    let rejecting = collector("400 Bad Request").await;
    let unavailable = collector("503 Service Unavailable").await;
    let (mut config, limits) = spooling_exporter(&rejecting.base, &dir.0);
    config.metrics_url = Some(format!("{}/v1/metrics", unavailable.base));
    let exporter = Exporter::start_unchecked(config, limits).unwrap();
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

    let dir = TempDir::new("kept");
    let unavailable = collector("503 Service Unavailable").await;
    let (config, limits) = spooling_exporter(&unavailable.base, &dir.0);
    let exporter = Exporter::start_unchecked(config, limits).unwrap();
    exporter.send_traces(vec![1; 4]);
    exporter.shutdown().await;
    assert!(!spool_is_empty(&dir.0));

    // Authentication failures say nothing about the data: keep it.
    let unauthorized = collector("401 Unauthorized").await;
    let (config, limits) = spooling_exporter(&unauthorized.base, &dir.0);
    let exporter = Exporter::start_unchecked(config, limits).unwrap();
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
            spool.append(Signal::Traces, &[id; 4], 1).unwrap();
        }
        drop(spool);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (config, limits) = spooling_exporter(&base, &dir.0);
        let exporter = Exporter::start_unchecked(config, limits).unwrap();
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
        spool.append(Signal::Traces, &[id; 4], 1).unwrap();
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
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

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
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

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

    let dir = TempDir::new("per_signal");
    let traces = collector("503 Service Unavailable").await;
    let mut logs = collector("503 Service Unavailable").await;
    logs.up.store(true, Ordering::SeqCst);
    let (mut config, limits) = spooling_exporter(&traces.base, &dir.0);
    config.logs_url = Some(format!("{}/v1/logs", logs.base));
    let exporter = Exporter::start_unchecked(config, limits).unwrap();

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
