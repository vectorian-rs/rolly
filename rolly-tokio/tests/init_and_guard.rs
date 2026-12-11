//! Tests for TokioExporter, ExporterConfig, init,
//! TelemetryGuard, spawn_metrics_loop, and build_layer composability.

mod common;

use std::sync::Arc;
use std::time::Duration;

use rolly_tokio::{
    ExporterConfig, LayerConfig, MetricsExportConfig, NullSink, TelemetrySink, TokioExporter,
};
use tokio::net::TcpListener;
use tracing_subscriber::layer::SubscriberExt;

// ─── TokioExporter + TelemetrySink ───

#[tokio::test]
async fn tokio_exporter_implements_telemetry_sink() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    common::spawn_http_server(listener, "200 OK", bodies);

    let mut config = ExporterConfig::default();
    config.traces_url = Some(format!("http://{}/v1/traces", addr));
    config.flush_interval = Duration::from_millis(10);
    let exporter = TokioExporter::start(config).await.unwrap();

    let sink: Arc<dyn TelemetrySink> = Arc::new(exporter.clone());
    sink.send_traces(vec![1, 2, 3]);
    sink.send_logs(vec![4, 5, 6]);
    sink.send_metrics(vec![7, 8, 9]);

    exporter.flush().await;
    let stats = exporter.stats();
    assert!(stats.traces.configured);
    assert_eq!(stats.traces.exports_accepted, 1);
    assert_eq!(stats.traces.exports_failed, 0);
    assert_eq!(stats.traces.queued_bytes, 0);
    assert_eq!(stats.in_flight_bytes, 0);
    assert!(!stats.logs.configured);
    assert!(!stats.metrics.configured);
    let guard = rolly_tokio::TelemetryGuard::from(exporter);
    assert_eq!(guard.exporter_stats().unwrap().traces, stats.traces);
    guard.shutdown().await;
}

// ─── ExporterConfig::default ───

#[test]
fn exporter_config_default_has_correct_values() {
    let config = ExporterConfig::default();
    assert!(config.traces_url.is_none());
    assert!(config.logs_url.is_none());
    assert!(config.metrics_url.is_none());
    assert_eq!(config.batch_size, 512);
    assert_eq!(config.flush_interval, Duration::from_secs(1));
    assert_eq!(config.max_concurrent_exports, 4);
    let limits = rolly_tokio::ExporterLimits::default();
    assert_eq!(limits.max_buffered_bytes, 8 * 1024 * 1024);
    assert_eq!(limits.max_metrics_snapshot_bytes, 4 * 1024 * 1024);
    assert_eq!(limits.export_timeout, Duration::from_secs(10));
}

// ─── Exporter flush delivers spans ───

#[tokio::test]
async fn exporter_flush_delivers_spans() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    common::spawn_http_server(listener, "200 OK", bodies.clone());

    let (layer, exporter) = common::make_layer_and_exporter(addr).await;
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    {
        let span = tracing::info_span!("flush-span");
        let _enter = span.enter();
    }

    exporter.flush().await;
    exporter.shutdown().await;

    let received = bodies.lock().await;
    let all_bytes: Vec<u8> = received.iter().flatten().copied().collect();
    assert!(
        all_bytes.windows(10).any(|w| w == b"flush-span"),
        "flush should have delivered the span to the HTTP server"
    );
}

// ─── init error cases ───

#[tokio::test]
async fn init_fails_naming_the_signal_when_its_collector_is_down() {
    use rolly_tokio::{init, EndpointCheck, InitError, OtlpEndpoint, StartError, TelemetryConfig};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut config = TelemetryConfig::default();
    config.log_to_stderr = false;
    config.otlp_logs_endpoint = Some(OtlpEndpoint::base(format!("http://{addr}")));
    config.limits.startup_timeout = Duration::from_millis(300);
    let Err(InitError::Exporter(StartError::Unreachable(error))) = init(config).await else {
        panic!("expected the logs endpoint check to fail");
    };
    assert_eq!(error.signal(), "logs");
    assert_eq!(error.check(), EndpointCheck::Connect);
    assert_eq!(error.to_string(), "logs endpoint: connection failed");
}

#[tokio::test]
async fn global_init_rejects_zero_intervals_as_invalid_config() {
    use rolly_tokio::{init, InitError, TelemetryConfig};

    for (use_metrics_interval, metrics_flush_interval, expected) in [
        (
            Some(Duration::ZERO),
            None,
            "use_metrics_interval must be > 0",
        ),
        (
            None,
            Some(Duration::ZERO),
            "metrics_flush_interval must be > 0",
        ),
    ] {
        let mut config = TelemetryConfig::default();
        config.use_metrics_interval = use_metrics_interval;
        config.metrics_flush_interval = metrics_flush_interval;
        let Err(InitError::InvalidConfig(message)) = init(config).await else {
            panic!("expected a global configuration error");
        };
        assert_eq!(message, expected);
    }
}

// ─── spawn_metrics_loop ───

#[tokio::test]
async fn spawn_metrics_loop_sends_metrics_through_sink() {
    struct CollectingSink {
        tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    }

    impl TelemetrySink for CollectingSink {
        fn send_traces(&self, _: Vec<u8>) {}
        fn send_logs(&self, _: Vec<u8>) {}
        fn send_metrics(&self, data: Vec<u8>) {
            let _ = self.tx.send(data);
        }
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sink: Arc<dyn TelemetrySink> = Arc::new(CollectingSink { tx });

    // Record a metric so there's something to collect
    let counter = rolly::counter("test_loop_counter", "test");
    counter.add(1, &[]);

    let mut config = MetricsExportConfig::new("test");
    config.service_version = "0.0.1".into();
    config.environment = "test".into();
    config.scope_version = "0.0.1".into();

    let handle = rolly_tokio::spawn_metrics_loop(config, sink, Duration::from_millis(50));

    // Wait for the first payload with a generous timeout
    let first = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    handle.abort();

    let payload = first
        .expect("should receive metrics within 5s")
        .expect("channel should not be closed");
    assert!(
        payload.len() > 10,
        "metrics payload should contain encoded protobuf (got {} bytes)",
        payload.len()
    );
}

// ─── build_layer composability ───

#[test]
fn build_layer_composes_after_an_application_layer() {
    let mut config = LayerConfig::default();
    config.export_traces = false;
    config.export_logs = false;
    config.service_name = "null-test".into();
    config.service_version = "0.0.1".into();
    config.environment = "test".into();
    config.scope_version = "test".to_string();
    let layer = rolly_tokio::build_layer(&config, Arc::new(NullSink));
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink))
        .with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    tracing::info!("hello from null sink");
    {
        let span = tracing::info_span!("null-span");
        let _enter = span.enter();
    }
}
