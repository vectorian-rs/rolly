//! Field names, resource keys and defaults shared by telemetry frontends.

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
    /// Explicit trace ID, supplied as 32 hexadecimal digits.
    pub const TRACE_ID: &str = "trace_id";
    /// Span ID field name.
    pub const SPAN_ID: &str = "span_id";
    /// Legacy HTTP method attribute; prefer `HTTP_REQUEST_METHOD`.
    pub const HTTP_METHOD: &str = "http.method";
    /// Legacy HTTP URI attribute; prefer `URL_PATH` or a redacted `URL_FULL`.
    pub const HTTP_URI: &str = "http.uri";
    /// Legacy HTTP status attribute; prefer `HTTP_RESPONSE_STATUS_CODE`.
    pub const HTTP_STATUS_CODE: &str = "http.status_code";
    /// HTTP request method (OpenTelemetry semantic conventions).
    pub const HTTP_REQUEST_METHOD: &str = "http.request.method";
    /// HTTP response status code (OpenTelemetry semantic conventions).
    pub const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
    /// Path component of a URL, without its query or fragment.
    pub const URL_PATH: &str = "url.path";
    /// Full URL. Remove credentials and redact sensitive query values before recording it.
    pub const URL_FULL: &str = "url.full";
    /// Elapsed request time in milliseconds.
    pub const HTTP_LATENCY_MS: &str = "http.latency_ms";
    /// Cloudflare request identifier.
    pub const CF_REQUEST_ID: &str = "cf.request_id";
    /// Control field selecting the exported span kind.
    pub const OTEL_KIND: &str = "otel.kind";
    /// Control field setting the span status code.
    pub const OTEL_STATUS_CODE: &str = "otel.status_code";
    /// Control field describing the span status.
    pub const OTEL_STATUS_MESSAGE: &str = "otel.status_message";
}

/// OTLP resource attribute names.
pub mod resource {
    /// Name of the deployment environment (for example `production`).
    pub const DEPLOYMENT_ENVIRONMENT_NAME: &str = "deployment.environment.name";
}

/// Default values for config structs.
pub mod defaults {
    /// Fallback service name when none is configured.
    pub const SERVICE_NAME: &str = "unknown_service";
    /// Fallback service version when none is configured.
    pub const SERVICE_VERSION: &str = "0.0.0";
    /// Fallback deployment environment.
    pub const ENVIRONMENT: &str = "development";
}

/// Default instrumentation scope values for exported OTLP data.
pub mod scope {
    /// Default instrumentation scope name.
    pub const DEFAULT_NAME: &str = "rolly";
    /// Default scope version, taken from this crate at build time.
    pub const DEFAULT_VERSION: &str = env!("CARGO_PKG_VERSION");
}

#[cfg(test)]
mod tests;
