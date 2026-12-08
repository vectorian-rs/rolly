mod common;

use rolly_tokio::{
    start_metrics, ExporterConfig, MetricsConfig, MetricsRegistry, OtlpEndpoint, TokioExporter,
};
use std::sync::Arc;
use tokio::net::TcpListener;

#[tokio::test]
async fn explicit_full_urls_preserve_root_and_standalone_metrics_path() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let mut requests = common::spawn_request_server(listener, [common::OK, common::OK]);

    let mut exporter = ExporterConfig::default();
    let full = OtlpEndpoint::try_full(host.clone()).unwrap();
    assert!(full.is_full());
    assert_eq!(full.url(), host);
    exporter.logs_url = Some(full.resolve("/v1/logs"));
    let exporter = TokioExporter::start(exporter).await.unwrap();
    exporter.send_logs(vec![0x0a, 0x00]);
    exporter.shutdown().await;
    assert_eq!(requests.try_recv().unwrap().0, "/");

    let registry = Arc::new(MetricsRegistry::new());
    let config = MetricsConfig::default();
    let guard = start_metrics(
        format!("{host}/v1/metrics?tenant=a"),
        registry.clone(),
        config,
    )
    .await
    .unwrap();
    registry.counter("requests", "").add(1, &[]);
    guard.shutdown().await;
    assert_eq!(requests.try_recv().unwrap().0, "/v1/metrics?tenant=a");
}
