/// Target of the exporter's own diagnostics. The OTLP layer never exports
/// it, so a diagnostic about an export cannot start another export.
#[doc(hidden)]
pub const EXPORTER_DIAGNOSTICS_TARGET: &str = "rolly_tokio::diagnostics";

/// Span field name constants.
///
/// Use these when creating spans that OtlpLayer should capture.
/// In particular, a span field named `TRACE_ID` with a 32-char hex value
/// will be parsed by OtlpLayer's FieldCollector as the W3C trace ID.
pub mod fields {
    pub const TRACE_ID: &str = "trace_id";
    pub const SPAN_ID: &str = "span_id";
    pub const HTTP_METHOD: &str = "http.method";
    pub const HTTP_URI: &str = "http.uri";
    pub const HTTP_STATUS_CODE: &str = "http.status_code";
    /// HTTP request method (OpenTelemetry semantic conventions).
    pub const HTTP_REQUEST_METHOD: &str = "http.request.method";
    /// HTTP response status code (OpenTelemetry semantic conventions).
    pub const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
    /// Path component of a URL, without its query or fragment.
    pub const URL_PATH: &str = "url.path";
    /// Full URL. Remove credentials and redact sensitive query values before recording it.
    pub const URL_FULL: &str = "url.full";
    pub const HTTP_LATENCY_MS: &str = "http.latency_ms";
    pub const CF_REQUEST_ID: &str = "cf.request_id";
    pub const OTEL_KIND: &str = "otel.kind";
    pub const OTEL_STATUS_CODE: &str = "otel.status_code";
    pub const OTEL_STATUS_MESSAGE: &str = "otel.status_message";
}

/// OTLP resource attribute names.
pub mod resource {
    /// Name of the deployment environment (for example `production`).
    pub const DEPLOYMENT_ENVIRONMENT_NAME: &str = "deployment.environment.name";
}

/// Default values for config structs.
pub mod defaults {
    pub const SERVICE_NAME: &str = "unknown_service";
    pub const SERVICE_VERSION: &str = "0.0.0";
    pub const ENVIRONMENT: &str = "development";
}

/// Default instrumentation scope values for exported OTLP data.
pub mod scope {
    pub const DEFAULT_NAME: &str = "rolly";
    pub const DEFAULT_VERSION: &str = env!("CARGO_PKG_VERSION");
}

/// Metric event name constants.
///
/// Used in `tracing::info!` events with `metric`, `type`, and `value` fields.
/// These are converted to actual metrics downstream by Vector's `log_to_metric` transform.
pub mod metrics {
    pub const REQUEST_DURATION: &str = "http.server.request.duration";
    pub const REQUEST_COUNT: &str = "http.server.request.count";
    pub const ERROR_COUNT: &str = "http.server.error.count";
}

#[cfg(test)]
mod tests;
