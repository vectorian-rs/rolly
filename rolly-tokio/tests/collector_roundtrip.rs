//! Real OTLP/HTTP round trip through the Collector's file exporter.
//!
//! From the workspace root, start the collector as in `.github/workflows/ci.yml`,
//! then run `cargo test -p rolly-tokio --test collector_roundtrip -- --ignored`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use opentelemetry_proto::tonic::metrics::v1::AggregationTemporality;
use rolly_tokio::{start_metrics, Compression, MetricsConfig, MetricsRegistry};
use serde_json::{json, Value};

#[tokio::test]
#[ignore = "requires the real OTLP Collector configured in CI"]
async fn histogram_arrives_at_collector_with_unit_buckets_counts_and_instance_id() {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if client
                .get("http://127.0.0.1:13133/")
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Collector did not become healthy");

    // Standalone metrics must work even when the app has its own global subscriber.
    tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
    let registry = Arc::new(MetricsRegistry::new());
    let duration =
        registry.histogram_with_unit("request.duration", "Request duration", "s", &[0.125, 0.5]);
    // Use a unique instance ID so stale file output can never satisfy the test.
    let instance_id = format!(
        "roundtrip-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
    );
    let config = MetricsConfig::default();
    assert_eq!(config.interval, Duration::from_secs(60));
    let guard = start_metrics(
        "http://127.0.0.1:14318/v1/metrics",
        registry,
        MetricsConfig {
            service_name: "roundtrip-test".into(),
            resource_attributes: vec![("service.instance.id".into(), instance_id.clone())],
            interval: Duration::from_millis(100),
            // The Collector must accept gzip bodies and ignore extra headers.
            compression: Compression::Gzip,
            headers: vec![("x-rolly-test".into(), "roundtrip".into())],
            ..config
        },
    )
    .unwrap();
    for value in [0.0625, 0.125, 0.25, 1.0] {
        duration.observe(value, &[]);
    }
    // Assert periodic delivery before shutdown can send the final snapshot.
    let file =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/collector-output/metrics.json");
    let metric = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let contents = std::fs::read_to_string(&file).unwrap_or_default();
            if let Some(metric) = find_metric(&contents, &instance_id) {
                break metric;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "no request.duration for {instance_id} in {}",
            file.display()
        )
    });

    assert_eq!(metric["unit"], "s");
    let histogram = &metric["histogram"];
    assert!(
        histogram["aggregationTemporality"] == "AGGREGATION_TEMPORALITY_CUMULATIVE"
            || histogram["aggregationTemporality"]
                == json!(AggregationTemporality::Cumulative as i32)
    );
    let points = histogram["dataPoints"].as_array().unwrap();
    assert_eq!(points.len(), 1);
    let point = &points[0];
    assert_eq!(point["explicitBounds"], json!([0.125, 0.5]));
    assert_eq!(as_u64(&point["count"]), 4);
    assert_eq!(
        point["bucketCounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(as_u64)
            .collect::<Vec<_>>(),
        [2, 1, 1]
    );
    assert_eq!(point["sum"], 1.4375);
    guard.shutdown().await;
}

fn find_metric(contents: &str, instance_id: &str) -> Option<Value> {
    for line in contents.lines() {
        let Ok(payload) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        for resource in payload["resourceMetrics"].as_array().into_iter().flatten() {
            let has_instance = resource["resource"]["attributes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|attr| {
                    attr["key"] == "service.instance.id"
                        && attr["value"]["stringValue"] == instance_id
                });
            if has_instance {
                for scope in resource["scopeMetrics"].as_array().into_iter().flatten() {
                    if let Some(metric) = scope["metrics"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|metric| metric["name"] == "request.duration")
                    {
                        return Some(metric.clone());
                    }
                }
            }
        }
    }
    None
}

fn as_u64(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .expect("OTLP uint64")
}
