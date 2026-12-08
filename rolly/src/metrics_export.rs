//! Collect registry snapshots and encode them for OTLP export.

use crate::otlp_trace::{AnyValue, KeyValue};
use crate::{constants, metrics, otlp_layer, otlp_metrics, MetricsRegistry};

/// Configuration for metrics export encoding.
///
/// Custom transports can start from [`Self::new`] and override the resource
/// and scope metadata before calling [`collect_and_encode_registry`].
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let config = rolly::MetricsExportConfig { scope_name: "x".into(), ..rolly::MetricsExportConfig::new("svc") };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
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

impl MetricsExportConfig {
    /// Configure encoding for `service_name`, using the crate's default
    /// service version, environment, and instrumentation scope.
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            service_version: constants::defaults::SERVICE_VERSION.into(),
            environment: constants::defaults::ENVIRONMENT.into(),
            resource_attributes: Vec::new(),
            scope_name: constants::scope::DEFAULT_NAME.into(),
            scope_version: constants::scope::DEFAULT_VERSION.into(),
        }
    }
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
