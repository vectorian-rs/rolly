# Migrate Rolly 0.16 to 1.0

Upgrade the Rolly crates you use together to [1.0.0](https://github.com/vectorian-rs/rolly/releases/tag/v1.0.0) or a compatible 1.x version. Rust 1.99.1 or newer is required. See the [Tokio quick start](../README.md#quick-start-tokio) or [runtime-independent examples](../README.md#cli--no-runtime). The core is runtime independent and does not depend on `tracing`; use the Tokio crate for built-in OTLP/HTTP Protobuf transport. The old `rolly-monoio` 0.16 release remains on crates.io and is not part of 1.0.

## Application settings

Load your application config file as usual. Rolly takes settings as Rust values and does not parse the file. Start with `TelemetryConfig::default()`, then assign fields; the config types are `#[non_exhaustive]`, so external struct literals (even with `..Default::default()`) no longer compile.

```rust
use rolly_tokio::{OtlpEndpoint, TelemetryConfig};

let mut config = TelemetryConfig::default();
config.service_name = "orders".into();
config.otlp_traces_endpoint =
    Some(OtlpEndpoint::try_base("http://collector:4318")?);
config.otlp_logs_endpoint =
    Some(OtlpEndpoint::try_full("https://collector.example.net/custom/logs")?);
// None disables a signal.
config.otlp_metrics_endpoint = None;
# Ok::<(), rolly_tokio::InvalidOtlpEndpoint>(())
```

The global endpoint fields now hold `Option<OtlpEndpoint>`, not `Option<String>`. A base gets the signal's standard path appended; a full URL is used as given (no path sends to `/`). To migrate existing base-URL values, use `old.map(OtlpEndpoint::try_base).transpose()?`. Read the original value with `url()` (don't log it; it may contain credentials); use `is_full()` to check its interpretation. `start_metrics` and the low-level `ExporterConfig::*_url` fields still take complete URLs, with no path appended.

Remove assignments to `backpressure_strategy`; there is no selectable policy. Size the ordinary queue with `ExporterLimits::max_buffered_bytes`; it evicts queued data to admit new payloads and never blocks producers. `OtlpHeaders::validate()` now returns `InvalidOtlpHeaders`, which implements `std::error::Error` without carrying header values.

## Tracing layer

The `tracing` layer moved out of `rolly` into the new `rolly-tracing` crate.

- `rolly::build_layer` and `rolly::LayerConfig` move to `rolly_tracing::build_layer` and `rolly_tracing::LayerConfig`. `rolly-tokio` re-exports them with its default `tracing` feature, so `rolly_tokio::build_layer` keeps working.
- Applications that depended on `rolly` only for the layer (for example CLI tools with `NullSink`) add `rolly-tracing`.
- Metric warnings (an instrument type conflict, options that differ from the first registration, a cardinality limit reached) are printed to stderr instead of being emitted as `tracing` events.
- Exemplars find the current span through `rolly::metrics::set_trace_context_source`, which `rolly-tracing` calls when it builds its layer. Nothing changes for applications using the layer.

## Export and shutdown

Replace `init_global_once` / `try_init_global` with `let guard = rolly_tokio::init(config).await?;`. Keep the guard until shutdown. Global init, `TokioExporter::start*`, and `start_metrics` now check configured endpoints before starting. If the Collector can be down at application boot, decide explicitly whether to fail readiness, retry, or [start with stderr logging only](../README.md#how-configuration-works). For global init, assign limits on `config.limits`. A preinstalled `log` logger is retained and is not an init error. A preinstalled tracing subscriber still returns `InitError::SubscriberAlreadySet`, whose source is `tracing::subscriber::SetGlobalDefaultError`.

An explicit `trace_id` alone still only correlates spans. For [connected distributed traces](../README.md#tracing-across-services), call `TraceContext::extract` on trusted input, create a root with `with_remote_parent` (use `parent: None` to override ambient middleware) and inject `current_trace_context()` inside each outbound client span. A remote sampled bit takes precedence over local root sampling. At rate zero, only events already enabled for OTLP logs are attached by default. To include more without changing log export, set `span_event_level` explicitly (this also enables field evaluation for unsampled calls). Rolly does not install middleware, propagate baggage or implement other header formats.

- Inside Tokio, call `guard.shutdown().await` before stopping the runtime. `Drop` only schedules a best-effort drain. `ExporterLimits::shutdown_timeout` sets the async drain budget (5 seconds by default); `export_timeout` is per upload. Neither guarantees delivery or bounds process exit: Tokio runtime teardown can still wait for running blocking work, including spool I/O.
- Replace `ExporterConfig::channel_capacity` with `ExporterLimits::max_buffered_bytes`; it bounds queued and in-flight payloads, not the number of messages. Configure disk via `SpoolConfig::new(dir)`.
- Replace numeric spool signal IDs with `rolly::spool::Signal`. Consume a chunk only on the open spool that read it. After reopening, read again; old acknowledgments are ignored.
- Remove `MetricsExportConfig::start_time`; the registry supplies the start time. Global metrics default to 60 seconds; set `metrics_flush_interval` if you need the former 10-second cadence. App-owned registries opt into exemplars with `MetricsRegistry::with_exemplars()`.
- Histogram queries must tolerate an absent sum after a negative observation. Counts, buckets, minimum and maximum remain available.
- Use `collect_and_encode_registry` for custom OTLP metrics exporters; raw snapshots and test messages are not stable APIs. Set units and cardinality together with `InstrumentOptions`.
- Trace sampling no longer suppresses OTLP log records. The default OTLP log level is now `INFO`; set `config.otlp_log_level = rolly_tokio::LogLevel::Trace` to include application `DEBUG` and `TRACE` again. This setting does not affect traces, span events or stderr.
- Tokio exporter diagnostics now use your tracing subscriber under `rolly_tokio::diagnostics`, instead of always writing to stderr. Enable that target in your subscriber (or use Rolly’s built-in stderr output). Rolly does not send its own diagnostics through OTLP.
- `rolly-tokio` explicitly re-exports application-facing types, not every core module. Use `rolly::constants`, `rolly::metrics` and `rolly::spool` directly for their lower-level APIs. `rolly_tokio::spool::SpoolConfig` remains available.
- Trace ID generation and drop-counter mutation are internal. Supply a 32-digit hexadecimal `trace_id` span field for an explicit trace; read drops with `telemetry_dropped_total()`.
- Use instruments instead of the obsolete `constants::metrics` event names. Inspect fields of `spool::Discards` without an exhaustive pattern.
- Rename queries for `deployment.environment` to `deployment.environment.name`. Add the old key as a separate resource attribute if dashboards still need it. The canonical custom key overrides the typed field.
- To inspect the HTTP client error, use the standard error source chain. The public error no longer exposes a reqwest type.

## Stability

The public APIs of the core, tracing and Tokio crates follow SemVer. Exceptions: `_bench`, `rolly::__private`, and the default-off `experimental-striped-counter` feature and its feature-only APIs. Binding methods, `BoundCounter`, `RowStorage` and `BindError` may change in a minor release. Ordinary counters remain stable even when the feature is enabled. Match both experimental enums with a wildcard arm.

Production deployments should test their Collector, credentials, spool settings and termination grace period before rolling out.
