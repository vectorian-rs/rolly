//! Collect registry snapshots and encode them for OTLP export.

use crate::otlp_trace::{AnyValue, KeyValue};
use crate::{metrics, otlp_layer, otlp_metrics, MetricsRegistry};

/// Configuration for metrics export encoding.
///
/// Typically constructed by the runtime crates, not by end users.
#[derive(Debug, Clone)]
pub struct MetricsExportConfig {
    /// Service name, version, environment, plus any custom attributes.
    /// Converted to OTel KeyValue internally.
    pub service_name: String,
    pub service_version: String,
    pub environment: String,
    pub resource_attributes: Vec<(String, String)>,
    /// Instrumentation scope name.
    pub scope_name: String,
    /// Instrumentation scope version.
    pub scope_version: String,
}

/// Collect current metric snapshots and encode as OTLP protobuf.
///
/// Returns the encoded `ExportMetricsServiceRequest` bytes, ready to
/// pass to `TelemetrySink::send_metrics()`. Returns `None` if the global
/// registry contains no recorded series. Values are cumulative from the
/// registry's creation.
pub fn collect_and_encode_metrics(config: &MetricsExportConfig) -> Option<Vec<u8>> {
    collect_and_encode_registry(metrics::global_registry(), config)
}

/// Collect and OTLP-encode a full cumulative snapshot of an app-owned registry.
pub fn collect_and_encode_registry(
    registry: &MetricsRegistry,
    config: &MetricsExportConfig,
) -> Option<Vec<u8>> {
    let snapshots = registry.collect();
    if snapshots.is_empty() {
        return None;
    }

    let mut resource_attrs = vec![
        KeyValue {
            key: "service.name".to_string(),
            value: AnyValue::String(config.service_name.clone()),
        },
        KeyValue {
            key: "service.version".to_string(),
            value: AnyValue::String(config.service_version.clone()),
        },
        KeyValue {
            key: "deployment.environment".to_string(),
            value: AnyValue::String(config.environment.clone()),
        },
    ];
    for (k, v) in &config.resource_attributes {
        resource_attrs.push(KeyValue {
            key: k.clone(),
            value: AnyValue::String(v.clone()),
        });
    }

    Some(otlp_metrics::encode_export_metrics_request(
        &resource_attrs,
        &config.scope_name,
        &config.scope_version,
        &snapshots,
        registry.start_time_unix_nano(),
        otlp_layer::now_nanos(),
    ))
}
