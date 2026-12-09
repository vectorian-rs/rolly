use super::*;
use crate::test_http::{accept_request, OK};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::metric::Data;
use prost::Message;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn restarting_only_the_exporter_keeps_cumulative_counts_and_start_time() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let registry = Arc::new(MetricsRegistry::new());
    registry
        .histogram("request.duration", "", &[1.0])
        .observe(0.5, &[]);
    let config = MetricsConfig {
        resource_attributes: vec![("service.instance.id".into(), "instance-1".into())],
        ..MetricsConfig::default()
    };

    let mut points = Vec::new();
    for _ in 0..2 {
        // The 60 s interval never fires, so each run uploads only the
        // final collection made on shutdown. Nothing is recorded between.
        let guard =
            start_metrics_unchecked(url.as_str(), registry.clone(), config.clone()).unwrap();
        let ((), body) = tokio::join!(guard.shutdown(), async {
            let (mut stream, (_, body)) = accept_request(&listener).await;
            stream.write_all(OK).await.unwrap();
            body
        });
        let request = ExportMetricsServiceRequest::decode(body.as_slice()).unwrap();
        let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
        let Some(Data::Histogram(histogram)) = &metric.data else {
            panic!("expected a histogram");
        };
        let point = &histogram.data_points[0];
        assert!(point.start_time_unix_nano > 0);
        assert!(point.start_time_unix_nano <= point.time_unix_nano);
        points.push((point.count, point.start_time_unix_nano));
    }
    assert_eq!(points[0].0, 1);
    assert_eq!(
        points[1], points[0],
        "exporter restart reset the cumulative series"
    );
}

#[tokio::test]
async fn huge_intervals_and_poisoned_locks_do_not_panic() {
    let registry = Arc::new(MetricsRegistry::new());
    registry.counter("requests", "").add(1, &[]);
    let guard = start_metrics_unchecked(
        "http://127.0.0.1:1/v1/metrics",
        registry,
        MetricsConfig {
            interval: Duration::MAX,
            limits: {
                let mut limits = ExporterLimits::default();
                limits.export_timeout = Duration::from_millis(100);
                limits
            },
            ..MetricsConfig::default()
        },
    )
    .unwrap();
    let state = guard.metrics_flush().unwrap().clone();
    let poisoner = state.clone();
    let poisoned = std::thread::spawn(move || {
        let _stopped = poisoner.stopped.lock().unwrap();
        panic!("poison the metrics lock");
    })
    .join();
    assert!(poisoned.is_err() && state.stopped.is_poisoned());
    // The final collection still runs; the unreachable collector just fails.
    tokio::time::timeout(Duration::from_secs(5), guard.shutdown())
        .await
        .unwrap();
}

#[tokio::test]
async fn standalone_metrics_leaves_the_disk_spool_alone() {
    use crate::test_http::TempDir;

    let dir = TempDir::new("metrics-spool");
    let guard = start_metrics_unchecked(
        "http://127.0.0.1:1/v1/metrics",
        Arc::new(MetricsRegistry::new()),
        MetricsConfig {
            limits: {
                let mut limits = ExporterLimits::default();
                limits.export_timeout = Duration::from_millis(100);
                limits.disk = Some(rolly::spool::SpoolConfig::new(dir.0.clone()));
                limits
            },
            ..MetricsConfig::default()
        },
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), guard.shutdown())
        .await
        .unwrap();
    assert!(!dir.0.exists());
}

#[tokio::test]
async fn standalone_metrics_send_configured_headers_with_gzip_bodies() {
    use crate::test_http::{gunzip, header, read_request_with_headers};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
    let registry = Arc::new(MetricsRegistry::new());
    registry.counter("requests", "").add(3, &[]);
    let config = MetricsConfig {
        headers: [("x-api-key", "secret-token")].into(),
        compression: Compression::Gzip,
        ..MetricsConfig::default()
    };
    assert!(!format!("{config:?}").contains("secret-token"));

    let guard = start_metrics_unchecked(url, registry, config).unwrap();
    let ((), (headers, body)) = tokio::join!(guard.shutdown(), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (_, headers, body) = read_request_with_headers(&mut stream).await;
        stream.write_all(OK).await.unwrap();
        (headers, body)
    });
    assert_eq!(header(&headers, "x-api-key"), Some("secret-token"));
    assert_eq!(header(&headers, "content-encoding"), Some("gzip"));
    let request = ExportMetricsServiceRequest::decode(gunzip(&body).as_slice()).unwrap();
    let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    assert_eq!(metric.name, "requests");
}
