//! Configuration for the tracing layers.

/// Configuration for building telemetry layers.
///
/// Start from [`Self::default`] and assign the fields you want to override.
///
/// Struct literals, even with struct update syntax, do not compile
/// outside this crate:
///
/// ```compile_fail,E0639
/// let config = rolly_tracing::LayerConfig { export_logs: false, ..rolly_tracing::LayerConfig::default() };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LayerConfig {
    /// Whether to emit JSON-formatted logs to stderr.
    pub log_to_stderr: bool,
    /// Whether to export traces via the sink.
    pub export_traces: bool,
    /// Whether to export logs via the sink.
    pub export_logs: bool,
    /// Service name for OTLP resource attributes.
    pub service_name: String,
    /// Service version for OTLP resource attributes.
    pub service_version: String,
    /// Deployment environment for OTLP resource attributes.
    pub environment: String,
    /// Custom resource attributes. The last value for a key wins;
    /// custom values can override generated resource attributes.
    pub resource_attributes: Vec<(String, String)>,
    /// Sampling rate for local roots (0.0–1.0). Defaults to 1.0. Explicit
    /// remote parents supply the sampling decision even at rate zero.
    /// Does not affect OTLP log export.
    pub sampling_rate: f64,
    /// Minimum severity for OTLP log records. Defaults to [`rolly::LogLevel::Info`].
    /// Does not change stderr output or span sampling.
    pub otlp_log_level: rolly::LogLevel,
    /// Minimum severity for events attached to sampled spans, independent of
    /// log export. By default capture all levels, except at local sampling rate
    /// zero where only events enabled for OTLP logs are considered. Set to
    /// `Some(rolly::LogLevel::Trace)` for all remote span events even at zero rate;
    /// this enables field evaluation even outside sampled spans.
    pub span_event_level: Option<rolly::LogLevel>,
    /// Maximum bytes of a string exported from application fields, default 32 KiB.
    /// Values are cut at a UTF-8 character boundary. Numeric fields are unchanged.
    pub max_attribute_value_bytes: usize,
    /// Instrumentation scope name in exported OTLP data.
    pub scope_name: String,
    /// Instrumentation scope version.
    pub scope_version: String,
}

impl LayerConfig {
    /// Effective `(service.name, service.version, deployment.environment.name)`
    /// used by the OTLP layer. The last custom value for a canonical key overrides
    /// its corresponding field. The legacy `deployment.environment` key is an
    /// independent custom attribute, not an alias in programmatic configuration.
    pub fn resource_identity(&self) -> (&str, &str, &str) {
        let [name, version, environment] = rolly::__private::identity(
            [&self.service_name, &self.service_version, &self.environment],
            &self.resource_attributes,
        );
        (name, version, environment)
    }
}

impl Default for LayerConfig {
    fn default() -> Self {
        Self {
            log_to_stderr: false,
            export_traces: true,
            export_logs: true,
            service_name: rolly::constants::defaults::SERVICE_NAME.to_string(),
            service_version: rolly::constants::defaults::SERVICE_VERSION.to_string(),
            environment: rolly::constants::defaults::ENVIRONMENT.to_string(),
            resource_attributes: Vec::new(),
            sampling_rate: 1.0,
            otlp_log_level: rolly::LogLevel::Info,
            span_event_level: None,
            max_attribute_value_bytes: rolly::__private::DEFAULT_MAX_ATTRIBUTE_VALUE_BYTES,
            scope_name: rolly::constants::scope::DEFAULT_NAME.to_string(),
            scope_version: rolly::constants::scope::DEFAULT_VERSION.to_string(),
        }
    }
}
