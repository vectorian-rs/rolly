//! Standalone metrics with an app-owned registry. Builds without the frontend.

use std::{sync::Arc, time::Duration};

use rolly_example_support::{config, Jobs, Result};
use rolly_tokio::{start_metrics, MetricsConfig, MetricsRegistry};

#[tokio::main]
async fn main() -> Result {
    let config = config("rolly-demo-metrics", env!("CARGO_PKG_VERSION"))?;
    let endpoint = config
        .otlp_metrics_endpoint
        .ok_or("set an OTLP metrics endpoint")?;
    let registry = Arc::new(MetricsRegistry::new());
    let jobs = Jobs::new(&registry);

    let mut metrics = MetricsConfig::default();
    metrics.service_name = config.service_name;
    metrics.service_version = config.service_version;
    metrics.environment = config.environment;
    metrics.resource_attributes = config.resource_attributes;
    metrics.headers = config.otlp_headers;
    metrics.compression = config.otlp_compression;
    metrics.interval = Duration::from_secs(1);
    let guard = start_metrics(endpoint.resolve("/v1/metrics"), registry, metrics).await?;

    jobs.finish(0, Duration::from_millis(50), 1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    jobs.finish(1, Duration::from_millis(20), 0);
    println!("Live metrics exporter stats: {:?}", guard.exporter_stats());
    guard.shutdown().await; // exports the second observation in the final snapshot
    Ok(())
}
