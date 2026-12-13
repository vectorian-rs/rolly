//! Shared configuration and demo instrumentation. No transport or runtime.

use std::{env, error::Error, ffi::OsStr, time::Duration};

use rolly::{
    Compression, Counter, Gauge, Histogram, InstrumentOptions, LogLevel, MetricsExportConfig,
    MetricsRegistry, OtlpEndpoint, TelemetryConfig,
};
use tracing::{field::Empty, Span};

pub type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

pub const LOOP_JOBS: u32 = 10;
/// Paced jobs start this far apart, so a window lasts `LOOP_PERIOD`.
pub const LOOP_SPACING: Duration = Duration::from_secs(1);
pub const LOOP_PERIOD: Duration = LOOP_SPACING.saturating_mul(LOOP_JOBS);

pub fn parse_loops(arg: Option<&OsStr>) -> Result<u32> {
    arg.and_then(OsStr::to_str)
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|&n| n != 0 && n.checked_mul(LOOP_JOBS).is_some())
        .ok_or_else(|| {
            "--loop requires a positive window count that fits in the job ID range".into()
        })
}

/// Simulated work, identical for both binaries.
pub fn loop_work(id: u32) -> Duration {
    Duration::from_millis(20 + 20 * u64::from(id % 5))
}

pub fn report_sample(window: u32, elapsed: Duration, latencies: &mut [Duration]) {
    latencies.sort_unstable();
    let jobs = latencies.len();
    let percentile_ms =
        |percent: usize| latencies[(percent * jobs).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    println!(
        "Sample {window}: jobs={jobs} elapsed_s={:.3} jobs_per_s={:.3} work_p50_ms={:.2} work_p95_ms={:.2}",
        elapsed.as_secs_f64(),
        jobs as f64 / elapsed.as_secs_f64(),
        percentile_ms(50),
        percentile_ms(95)
    );
}

pub fn report_run(jobs: u32, elapsed: Duration) {
    let seconds = elapsed.as_secs_f64();
    println!(
        "Run complete: jobs={jobs} elapsed_s={seconds:.3} jobs_per_s={:.3}",
        f64::from(jobs) / seconds
    );
}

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

pub fn has_endpoint(config: &TelemetryConfig) -> bool {
    config.otlp_traces_endpoint.is_some()
        || config.otlp_logs_endpoint.is_some()
        || config.otlp_metrics_endpoint.is_some()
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
