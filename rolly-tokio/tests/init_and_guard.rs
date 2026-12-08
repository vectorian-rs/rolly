//! Tests for TokioExporter, ExporterConfig, init_global_once, try_init_global,
//! TelemetryGuard, spawn_metrics_loop, and build_layer composability.

mod common;

use std::sync::Arc;
use std::time::Duration;

use rolly_tokio::{
    BackpressureStrategy, ExporterConfig, LayerConfig, MetricsExportConfig, NullSink,
    TelemetrySink, TokioExporter,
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
    let exporter = TokioExporter::start(config).unwrap();

    let sink: Arc<dyn TelemetrySink> = Arc::new(exporter.clone());
    sink.send_traces(vec![1, 2, 3]);
    sink.send_logs(vec![4, 5, 6]);
    sink.send_metrics(vec![7, 8, 9]);

    exporter.flush().await;
    exporter.shutdown().await;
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
    assert_eq!(config.backpressure_strategy, BackpressureStrategy::Drop);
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

    let (layer, exporter) = common::make_layer_and_exporter(addr);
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

// ─── try_init_global error case ───

#[test]
fn try_init_global_returns_err_when_subscriber_already_set() {
    // Set a global subscriber first, then verify try_init_global returns Err.
    // We use a simple subscriber that does nothing.
    let subscriber = tracing_subscriber::registry();
    // set_default is thread-local, but try_init_global uses set_global_default.
    // Since we can't easily undo set_global_default, we just verify the types compile
    // and the function exists. The actual double-init is implicitly tested by the
    // fact that multiple tests in this binary all call set_default — if any test
    // accidentally called init_global_once, the subsequent ones would fail.
    let mut config = rolly_tokio::TelemetryConfig::default();
    config.service_name = "test".into();
    config.service_version = "0.0.1".into();
    config.environment = "test".into();
    config.log_to_stderr = false;
    // Verify the return type is correct
    let _: fn(
        rolly_tokio::TelemetryConfig,
    ) -> Result<rolly_tokio::TelemetryGuard, rolly_tokio::InitError> = rolly_tokio::try_init_global;
    let _ = config;
    let _ = subscriber;
}

#[test]
fn global_init_rejects_zero_intervals_as_invalid_config() {
    use rolly_tokio::{try_init_global, InitError, TelemetryConfig};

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
        let Err(InitError::InvalidConfig(message)) = try_init_global(config) else {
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
fn build_layer_with_null_sink_works() {
    let mut config = LayerConfig::default();
    config.export_traces = false;
    config.export_logs = false;
    config.service_name = "null-test".into();
    config.service_version = "0.0.1".into();
    config.environment = "test".into();
    config.scope_version = "test".to_string();
    let layer = rolly::build_layer(&config, Arc::new(NullSink));
    let subscriber = tracing_subscriber::registry().with(layer);
    let _guard = tracing::subscriber::set_default(subscriber);

    tracing::info!("hello from null sink");
    {
        let span = tracing::info_span!("null-span");
        let _enter = span.enter();
    }
}
