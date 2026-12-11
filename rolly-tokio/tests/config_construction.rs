//! Compile the supported config construction patterns outside both library crates.

use std::time::Duration;

use rolly_tokio::{
    spool::SpoolConfig, ExporterConfig, ExporterLimits, LayerConfig, MetricsConfig,
    MetricsExportConfig, OtlpEndpoint, TelemetryConfig,
};

#[test]
fn downstream_can_customize_each_config() {
    let mut telemetry = TelemetryConfig::default();
    telemetry.otlp_traces_endpoint = Some(OtlpEndpoint::base("http://localhost:4318"));

    let mut layer = LayerConfig::default();
    layer.export_logs = false;

    let mut metrics = MetricsConfig::default();
    metrics.interval = Duration::from_secs(30);

    let mut encoding = MetricsExportConfig::new("example");
    assert_eq!(encoding.service_name, "example");
    assert_eq!(encoding.scope_name, rolly::constants::scope::DEFAULT_NAME);
    encoding.scope_name = "custom-scope".into();

    let mut exporter = ExporterConfig::default();
    exporter.traces_url = Some("http://localhost:4318/v1/traces".into());

    let mut spool = SpoolConfig::new("telemetry-spool");
    spool.max_age = Duration::from_secs(60);
    let mut limits = ExporterLimits::default();
    limits.disk = Some(spool);

    assert!(telemetry.otlp_traces_endpoint.is_some());
    assert!(!layer.export_logs);
    assert_eq!(metrics.interval, Duration::from_secs(30));
    assert_eq!(encoding.scope_name, "custom-scope");
    assert!(exporter.traces_url.is_some());
    assert_eq!(limits.disk.unwrap().max_age, Duration::from_secs(60));
}

#[tokio::test]
async fn malformed_endpoints_fail_at_start_without_exposing_credentials() {
    use rolly_tokio::{init, start_metrics, InitError, MetricsRegistry, StartError, TokioExporter};

    for url in [
        "not a url",
        "ftp://host",
        "http://",
        "http:///path",
        "http://host:0",
        "http://user:SECRET@host:99999/?token=SECRET",
    ] {
        let mut traces = ExporterConfig::default();
        traces.traces_url = Some(url.into());
        let mut logs = ExporterConfig::default();
        logs.logs_url = Some(url.into());
        let mut metrics = ExporterConfig::default();
        metrics.metrics_url = Some(url.into());
        for (signal, config) in [("traces", traces), ("logs", logs), ("metrics", metrics)] {
            match TokioExporter::start(config).await {
                Err(StartError::InvalidConfig(message)) => {
                    assert!(message.contains(signal));
                    assert!(!message.contains("SECRET"));
                }
                _ => panic!("expected a redacted {signal} endpoint error"),
            }
        }
        let mut global = TelemetryConfig::default();
        global.otlp_logs_endpoint = Some(url.into());
        assert!(
            matches!(init(global).await, Err(InitError::Exporter(StartError::InvalidConfig(message))) if message.contains("logs") && !message.contains("SECRET"))
        );
        assert!(
            matches!(start_metrics(url, std::sync::Arc::new(MetricsRegistry::new()), MetricsConfig::default()).await, Err(StartError::InvalidConfig(message)) if message.contains("metrics") && !message.contains("SECRET"))
        );
    }
}

#[tokio::test]
async fn excessive_export_timeout_is_rejected_before_startup() {
    let mut limits = ExporterLimits::default();
    limits.export_timeout = Duration::MAX;
    assert!(matches!(
        rolly_tokio::TokioExporter::start_with_limits(ExporterConfig::default(), limits).await,
        Err(rolly_tokio::StartError::InvalidConfig(message)) if message.contains("export_timeout")
    ));
}

#[tokio::test]
async fn a_zero_request_limit_is_rejected_before_startup() {
    let mut limits = ExporterLimits::default();
    limits.max_request_bytes = 0;
    assert!(matches!(
        rolly_tokio::TokioExporter::start_with_limits(ExporterConfig::default(), limits).await,
        Err(rolly_tokio::StartError::InvalidConfig(message)) if message.contains("max_request_bytes")
    ));
}
