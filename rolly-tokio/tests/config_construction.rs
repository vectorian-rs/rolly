//! Compile the supported config construction patterns outside both library crates.

use std::time::Duration;

use rolly_tokio::{
    spool::SpoolConfig, ExporterConfig, ExporterLimits, LayerConfig, MetricsConfig,
    MetricsExportConfig, TelemetryConfig,
};

#[test]
fn downstream_can_customize_each_config() {
    let mut telemetry = TelemetryConfig::default();
    telemetry.otlp_traces_endpoint = Some("http://localhost:4318".into());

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
