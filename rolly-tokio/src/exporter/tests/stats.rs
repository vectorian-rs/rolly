use super::support::{child_stderr, test_config};
use crate::exporter::*;
use crate::ExporterLimits;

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
