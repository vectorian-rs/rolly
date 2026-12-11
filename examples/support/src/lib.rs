//! Shared configuration and demo instrumentation. No transport or runtime.

use std::{env, error::Error, time::Duration};

use rolly::{
    Compression, Counter, Gauge, Histogram, InstrumentOptions, LogLevel, MetricsExportConfig,
    MetricsRegistry, OtlpEndpoint, TelemetryConfig,
};
use tracing::{field::Empty, Span};

pub type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

/// The examples, not rolly, read these environment variables.
pub fn config(default_service: &str, version: &str) -> Result<TelemetryConfig> {
    let get = |name| env::var(name).ok().filter(|value| !value.trim().is_empty());
    let base = get("OTEL_EXPORTER_OTLP_ENDPOINT")
        .map(OtlpEndpoint::try_base)
        .transpose()?;
    let endpoint = |name| -> Result<_> {
        Ok(get(name)
            .map(OtlpEndpoint::try_full)
            .transpose()?
            .or_else(|| base.clone()))
    };

    let mut config = TelemetryConfig::default();
    config.service_name = get("OTEL_SERVICE_NAME").unwrap_or_else(|| default_service.into());
    config.service_version = version.into();
    config.environment = "rolly-demo".into();
    config.resource_attributes = vec![(
        "demo.run_id".into(),
        get("ROLLY_DEMO_RUN_ID").unwrap_or_else(|| {
            format!(
                "{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
            )
        }),
    )];
    config.otlp_traces_endpoint = endpoint("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")?;
    config.otlp_logs_endpoint = endpoint("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")?;
    config.otlp_metrics_endpoint = endpoint("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")?;
    if let Some(headers) = get("OTEL_EXPORTER_OTLP_HEADERS") {
        for pair in headers.split(',') {
            let (name, value) = pair
                .split_once('=')
                .ok_or("expected OTLP header name=value")?;
            config.otlp_headers.append(name.trim(), value.trim());
        }
    }
    config.otlp_headers.validate()?;
    config.otlp_compression = match get("OTEL_EXPORTER_OTLP_COMPRESSION").as_deref() {
        None | Some("gzip") => Compression::Gzip,
        Some("none") => Compression::None,
        Some(_) => return Err("OTEL_EXPORTER_OTLP_COMPRESSION must be gzip or none".into()),
    };
    if let Some(value) = get("ROLLY_DEMO_SAMPLING") {
        let rate: f64 = value.parse().map_err(|_| "invalid ROLLY_DEMO_SAMPLING")?;
        if !(0.0..=1.0).contains(&rate) {
            return Err("ROLLY_DEMO_SAMPLING must be between 0 and 1".into());
        }
        config.sampling_rate = Some(rate);
    }

    config.otlp_log_level = LogLevel::Info;
    config.max_attribute_value_bytes = 65;
    Ok(config)
}

pub fn metrics_config(config: &TelemetryConfig) -> MetricsExportConfig {
    let mut metrics = MetricsExportConfig::new(&config.service_name);
    metrics.service_version = config.service_version.clone();
    metrics.environment = config.environment.clone();
    metrics.resource_attributes = config.resource_attributes.clone();
    metrics
}

pub struct Jobs {
    completed: Counter,
    queue_depth: Gauge,
    duration: Histogram,
}

impl Jobs {
    pub fn new(registry: &MetricsRegistry) -> Self {
        Self {
            completed: registry.counter_with_unit("demo.jobs.completed", "Completed jobs", "{job}"),
            queue_depth: registry.gauge_with_unit("demo.queue.depth", "Waiting jobs", "{job}"),
            duration: registry.histogram_with_options(
                "demo.job.duration",
                "Job duration",
                &[0.01, 0.05, 0.1, 0.25, 1.0],
                InstrumentOptions::default()
                    .with_unit("s")
                    .with_max_cardinality(2),
            ),
        }
    }

    pub fn span(id: u32) -> Span {
        tracing::info_span!(
            "process_job",
            "demo.job.id" = id,
            "otel.kind" = "consumer",
            "otel.status_code" = Empty,
            "otel.status_message" = Empty,
        )
    }

    /// Call inside the job span so logs and metric exemplars can link back to it.
    pub fn finish(&self, id: u32, elapsed: Duration, remaining: u32) {
        let failed = id % 3 == 2;
        tracing::info_span!("validate_job").in_scope(|| {
            // Trace event, but below the Info threshold for OTLP log records.
            tracing::debug!("validated job input");
        });

        let span = Span::current();
        if failed {
            span.record("otel.status_code", "error");
            span.record("otel.status_message", "simulated validation failure");
            tracing::warn!("job failed (intentional demo error)");
        } else {
            span.record("otel.status_code", "ok");
            // Intentionally too long: the OTLP string cap preserves whole characters.
            tracing::info!("demo.detail" = % "é".repeat(48), "job completed");
        }

        // Only bounded attributes go on metrics. Keep job IDs on spans instead.
        let attributes = &[("outcome", if failed { "error" } else { "ok" })];
        self.completed.add(1, attributes);
        self.queue_depth.set(f64::from(remaining), &[]);
        self.duration.observe(elapsed.as_secs_f64(), attributes);
    }
}
