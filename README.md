# Rolly

Rolly sends metrics, traces and logs to an OpenTelemetry Collector over OTLP/HTTP Protobuf. Record metrics without an async runtime, capture spans and events with [`tracing`](https://docs.rs/tracing), or use Tokio to batch and deliver all three signals.

[1.0.0 release notes](https://github.com/vectorian-rs/rolly/releases/tag/v1.0.0) · [Quick start](#quick-start-tokio) · [Documentation](https://github.com/vectorian-rs/rolly/blob/main/docs/README.md) · [Migration from 0.16](https://github.com/vectorian-rs/rolly/blob/main/docs/migration-1.0.md)

## When to choose Rolly

Choose Rolly if you want to send OTLP/HTTP Protobuf to an existing Collector and control how much work happens in your application:

- **Metrics without a runtime.** Aggregate and encode with `rolly` alone. Its normal dependencies include no `opentelemetry`, `tonic`, `prost`, logging or tracing library. Add `rolly-tracing` for spans and logs or `rolly-tokio` for managed HTTP delivery.
- **Bounded export during outages.** Set [queue, request and shutdown limits](#tokio-export-limits-and-delivery), watch drops, and optionally [buffer on disk](#tokio-disk-buffer-opt-in). Application threads never wait for the Tokio exporter to send HTTP. This trades possible loss for bounded buffering.
- **Lower recording cost for repeated labels.** [Ordering fixed keys](#fixed-metric-attributes) took about 25–40% less time per counter add in two tested cases. For severe contention, [binding one hot series](#many-writers-updating-one-counter) raised recording throughput about 21× in an eight-writer test, at higher collection cost.

These are comparisons between **Rolly configurations**, not application speedups. The [SDK comparison](https://github.com/vectorian-rs/rolly/blob/main/docs/benchmarks/fixed-attributes.md) goes both ways. Profile your service before switching.

**Switching from the SDK?** Rolly can [connect traces across services](#tracing-across-services) with W3C `traceparent` and `tracestate`. You instrument the client and server; Rolly does not install HTTP middleware or propagate baggage.

## Crates

| Crate | Description |
|-------|-------------|
| [`rolly`](https://crates.io/crates/rolly) | Core. OTLP encoding, metrics, disk spool, configuration. No runtime, and no logging or tracing library. |
| [`rolly-tracing`](https://crates.io/crates/rolly-tracing) | The `tracing` layer: spans and events become OTLP traces and logs. |
| [`rolly-tokio`](https://crates.io/crates/rolly-tokio) | Tokio transport: batching HTTP exporter via reqwest, and `init`. |

All three share a workspace version and require **Rust 1.99.1 or newer**. For a Tokio service that owns its subscriber, start with [`rolly_tokio::init`](#quick-start-tokio). If your application already installs a subscriber, [compose the Rolly layer](#composable-setup-no-global-subscriber) instead. Use `rolly` alone to record and encode metrics without a runtime, or see [Transport only](#transport-only) if you need HTTP delivery without a tracing layer.

`rolly-tokio` re-exports application-facing core types and instruments. Its default `tracing` feature also re-exports `build_layer` and `LayerConfig`, so most Tokio applications only need `rolly-tokio` from this workspace. Use `rolly::spool` for the low-level spool API; `rolly_tokio::spool` only exposes `SpoolConfig`. Not all core modules are re-exported.

**API stability:** The public APIs of all three crates follow SemVer. The exceptions are `_bench`, `rolly::__private` and APIs exclusive to the default-off `experimental-striped-counter` feature. Ordinary counters remain stable with that feature enabled.

Try the [runnable CLI and Tokio applications](https://github.com/vectorian-rs/rolly/blob/main/examples/README.md) to verify traces, logs, and metrics against Honeycomb or a local Collector.

## Quick Start (tokio)

Start a local OpenTelemetry Collector with Docker. Run this from a directory Docker can bind-mount (for example, under your home directory). These commands create a fresh Cargo project and write Collector output to `collector-output/`:

```sh
cargo new rolly-quickstart
cd rolly-quickstart
mkdir -p collector-output
curl -fsSLo collector.yaml https://raw.githubusercontent.com/vectorian-rs/rolly/v1.0.0/rolly-tokio/tests/fixtures/otel-config.yaml
docker run -d --name rolly-quickstart-collector --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:14318:4318 -p 127.0.0.1:13133:13133 \
  --mount "type=bind,src=$PWD/collector.yaml,dst=/etc/otelcol-contrib/config.yaml,readonly" \
  --mount "type=bind,src=$PWD/collector-output,dst=/out" \
  otel/opentelemetry-collector-contrib:0.147.0
curl -fsS --retry 10 --retry-all-errors --retry-delay 1 http://127.0.0.1:13133/

cargo add rolly-tokio@1
cargo add tokio@1 --features macros,rt-multi-thread
cargo add tracing@0.1
```

Replace `src/main.rs` with:

```rust
use rolly_tokio::{counter, init, OtlpEndpoint, TelemetryConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config = TelemetryConfig::default();
    config.service_name = "rolly-quickstart".into();
    // A base URL: Rolly appends /v1/traces, /v1/logs and /v1/metrics.
    let collector = OtlpEndpoint::try_base("http://127.0.0.1:14318")?;
    config.otlp_traces_endpoint = Some(collector.clone());
    config.otlp_logs_endpoint = Some(collector.clone());
    config.otlp_metrics_endpoint = Some(collector);

    let guard = init(config).await?;
    tracing::info_span!("process_job", job_id = 42).in_scope(|| {
        counter("jobs_completed", "Jobs completed").add(1, &[]);
        tracing::info!("job completed");
    });

    // Collect the last metrics snapshot and drain while Tokio is running.
    guard.shutdown().await;
    Ok(())
}
```

Run the program and check each signal. If the Collector hasn't flushed its output yet, wait a moment and retry the `grep` commands.

```sh
cargo run
grep -F 'process_job' collector-output/traces.json
grep -F 'job completed' collector-output/logs.json
grep -F 'jobs_completed' collector-output/metrics.json
```

To rerun the app, reuse the running Collector and run `cargo run` again. To recreate the Collector, remove the old one with `docker rm -f rolly-quickstart-collector` before repeating `docker run` from the project directory. Leave it running if you're trying the [async propagation example](#tracing-across-services) below; remove it when you're done.

Call `guard.shutdown().await` while the Tokio runtime is still running. Dropping the guard inside Tokio only schedules a best-effort drain; runtime teardown can cancel it. See [shutdown behavior](#tokio-export-limits-and-delivery) for deadlines and disk I/O.

### How configuration works

Configuring rolly is two steps:

1. Build a `TelemetryConfig`. Start from `TelemetryConfig::default()` and assign the fields you need.
2. Pass it to `init(config).await`.

`TelemetryConfig` is the only input. rolly never reads environment variables or config files, except that `RUST_LOG` filters the optional JSON output on stderr (`log_to_stderr`); load settings from wherever your application keeps them and assign them to the config (see [Loading settings from environment variables](#loading-settings-from-environment-variables)).

For example, `RUST_LOG=warn,my_app=debug` shows warnings and errors by default and debug output for targets starting with `my_app`. Span and field selectors are not supported; an unset or empty filter falls back to `info`, and an invalid one falls back to `info` with a warning on stderr. This only affects stderr, not OTLP export.

The config says where each signal goes:

| Field | Value |
|---|---|
| `otlp_traces_endpoint`, `otlp_logs_endpoint`, `otlp_metrics_endpoint` | `Some(OtlpEndpoint::base(url))`: rolly appends `/v1/traces`, `/v1/logs` or `/v1/metrics` to the URL's path, before any query. `Some(OtlpEndpoint::full(url))`: the complete URL, used as-is. `None`: the signal is not exported. |
| `otlp_headers` | HTTP headers sent with every request, such as an API key. |
| `otlp_compression` | `Compression::Gzip` or `Compression::None` (default). |
| `otlp_log_level` | Minimum severity for OTLP log records (`LogLevel::Info` by default). Set `LogLevel::Trace` for every application log level or `LogLevel::Off` to disable log records. Does not affect stderr or span sampling. |
| `span_event_level` | Optional minimum severity for events attached to sampled spans. Defaults to all levels except at local sampling rate zero, where only events enabled for OTLP logs are considered. |
| `max_attribute_value_bytes` | Longest exported string from application fields: attribute values, log bodies, span event names and status messages (32 KiB by default). Longer values are cut at a character boundary. |
| `limits` | Startup timeout, memory budgets, export deadline and the opt-in disk spool. |

An existing `log` logger remains installed. When no logger is installed, `init` also bridges `log` records into tracing. `init` returns an error if the configuration is invalid (including an endpoint that is not an absolute `http://` or `https://` URL), a global tracing subscriber is already set, or a configured endpoint fails its startup checks:

1. A connection opens, directly or through a proxy, and for `https`, the TLS handshake completes.
2. The endpoint returns HTTP 200 for an empty OTLP/HTTP Protobuf export sent with your headers and compression. The probe checks the HTTP status, not the response acknowledgment or acceptance of nonempty payloads. Verify actual delivery with a smoke test.

**Using Honeycomb?** Its endpoint rejects the Tokio exporter's empty startup probe. Send from Rolly to a local or reachable Collector configured to forward to Honeycomb; see the [Honeycomb setup](https://github.com/vectorian-rs/rolly/blob/main/examples/README.md#send-to-honeycomb).

Connection failures (including a host name that does not resolve), timeouts and HTTP 429, 502, 503 and 504 are retried with backoff until `config.limits.startup_timeout` (default 10 seconds), so a collector that starts a moment after your service is still found. TLS failures and other statuses, such as 401, 404 or 204, fail at once. The error names the signal and the failed check, never the URL:

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let config = rolly_tokio::TelemetryConfig::default();
use rolly_tokio::{init, EndpointCheck, InitError, StartError};

// App policy: keep serving with stderr logging for retryable probe failures.
let guard = match init(config.clone()).await {
    Ok(guard) => guard,
    Err(InitError::Exporter(StartError::Unreachable(error)))
        if matches!(
            error.check(),
            EndpointCheck::Connect | EndpointCheck::Http | EndpointCheck::Status(429 | 502 | 503 | 504)
        ) =>
    {
        eprintln!("OTLP export disabled: {error}");
        let mut local = config;
        local.otlp_traces_endpoint = None;
        local.otlp_logs_endpoint = None;
        local.otlp_metrics_endpoint = None;
        local.log_to_stderr = true;
        init(local).await?
    }
    Err(error) => return Err(error.into()),
};
// Run your application, then drain before stopping Tokio.
guard.shutdown().await;
# Ok(())
# }
```

This policy still reports TLS failures and permanent HTTP failures such as 401 as startup errors. Alert when fallback is used: it installs a local-only global subscriber and does not reconnect or enable OTLP when the Collector returns. If telemetry is required for readiness, keep the checked startup failure instead.

Config structs are `#[non_exhaustive]`. When migrating from a struct literal (even one with `..Default::default()`), start with the config's default or constructor, then set the public fields you need. Use `SpoolConfig::new(dir)` for a disk spool or `MetricsExportConfig::new(service_name)` if you encode metrics in a custom transport.

### Hosted backends and compression

Backends that authenticate with a header, such as an API key, take it in `otlp_headers`, an `OtlpHeaders` built from `(name, value)` pairs; it is sent with every request for all three signals, including the startup checks. Header values never appear in logs or in the configs' `Debug` output. `Compression::Gzip` gzips request bodies:

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let api_key = "my-test-key";
use rolly_tokio::{init, Compression, OtlpEndpoint, TelemetryConfig};

let mut config = TelemetryConfig::default();
config.service_name = "my-service".into();
config.otlp_traces_endpoint = Some(OtlpEndpoint::try_base("https://collector.example.com")?);
config.otlp_headers = [("x-api-key", api_key)].into();
config.otlp_compression = Compression::Gzip;
let guard = init(config).await?;
// Run your service, then drain before stopping Tokio.
guard.shutdown().await;
# Ok(())
# }
```

`TokioExporter` and standalone metrics take the same settings as `ExporterConfig::headers`/`compression` and `MetricsConfig::headers`/`compression`.

### Loading settings from environment variables

rolly has no environment-variable support of its own: your application reads the variables it wants and assigns them. This reads the standard OpenTelemetry variables:

```rust,ignore
use rolly_tokio::{Compression, OtlpEndpoint, TelemetryConfig};

fn config_from_env() -> TelemetryConfig {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let mut config = TelemetryConfig::default();
    if let Some(name) = var("OTEL_SERVICE_NAME") {
        config.service_name = name;
    }
    // A base URL for every signal.
    if let Some(url) = var("OTEL_EXPORTER_OTLP_ENDPOINT") {
        let endpoint = OtlpEndpoint::base(url);
        config.otlp_traces_endpoint = Some(endpoint.clone());
        config.otlp_logs_endpoint = Some(endpoint.clone());
        config.otlp_metrics_endpoint = Some(endpoint);
    }
    // A complete URL for one signal, used as-is.
    if let Some(url) = var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") {
        config.otlp_traces_endpoint = Some(OtlpEndpoint::full(url));
    }
    // `key=value` pairs separated by commas.
    if let Some(list) = var("OTEL_EXPORTER_OTLP_HEADERS") {
        config.otlp_headers = list
            .split(',')
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| (key.trim(), value.trim()))
            .collect();
    }
    if var("OTEL_EXPORTER_OTLP_COMPRESSION").as_deref() == Some("gzip") {
        config.otlp_compression = Compression::Gzip;
    }
    config
}

let mut config = config_from_env();
config.service_version = env!("CARGO_PKG_VERSION").into(); // code can still override
let guard = rolly_tokio::init(config).await?;
```

[`rolly-tokio/examples/config_from_env.rs`](https://github.com/vectorian-rs/rolly/blob/main/rolly-tokio/examples/config_from_env.rs) is a complete version that also handles `OTEL_RESOURCE_ATTRIBUTES` and the logs and metrics endpoints. The OpenTelemetry spec percent-encodes list values; decode them if yours use it. The same pattern works for a config file or command-line flags: read your settings, assign the fields, call `init`.

## Composable Setup (no global subscriber)

For frameworks that manage their own tracing subscriber:

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
use rolly_tokio::{build_layer, ExporterConfig, LayerConfig, TelemetryGuard, TelemetrySink, TokioExporter};
use std::sync::Arc;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

let mut exporter_config = ExporterConfig::default();
exporter_config.traces_url = Some("http://collector:4318/v1/traces".into());
// Checks the endpoint first, as `init` does.
let exporter = TokioExporter::start(exporter_config).await?;

let guard = TelemetryGuard::from(exporter.clone());
let sink: Arc<dyn TelemetrySink> = Arc::new(exporter.clone());
let mut config = LayerConfig::default();
config.export_logs = false;
config.service_name = "my-service".into();
config.service_version = "0.1.0".into();
config.environment = "prod".into();
let layer = build_layer(&config, sink);

tracing_subscriber::registry()
    .with(layer)
    // .with(my_custom_layer) // compose with your own layers
    .init();

guard.shutdown().await;
# Ok(())
# }
```

## CLI / No Runtime

For metrics alone, run `cargo add rolly@1`. This program encodes a snapshot without an HTTP client or async runtime. Your application decides when and where to send it.

```rust
use rolly::{collect_and_encode_registry, MetricsExportConfig, MetricsRegistry};

fn main() {
    let registry = MetricsRegistry::new();
    registry.counter("jobs_completed", "Jobs completed").add(1, &[]);
    let config = MetricsExportConfig::new("worker");
    let payload = collect_and_encode_registry(&registry, &config).unwrap();
    println!("{} bytes of OTLP metrics", payload.len());
}
```

For local stderr logging without export, run `cargo add rolly@1 rolly-tracing@1 tracing-subscriber@0.3` and install the layer in your application:

```rust
use rolly::NullSink;
use rolly_tracing::{build_layer, LayerConfig};
use std::sync::Arc;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

let mut config = LayerConfig::default();
config.log_to_stderr = true;
config.export_traces = false;
config.export_logs = false;
config.service_name = "my-cli".into();
config.service_version = "0.1.0".into();
config.environment = "dev".into();
let layer = build_layer(&config, Arc::new(NullSink));

tracing_subscriber::registry().with(layer).init();
```

## Transport only

Turn off `rolly-tokio`'s default `tracing` feature to omit `rolly-tracing`, `tracing-subscriber`, and the `init` and `build_layer` APIs. The exporter and standalone metrics still work. The transport uses `tracing` to emit diagnostics and suppress instrumentation around its own HTTP work; it does not install a subscriber. The `rolly` core itself has no logging or tracing dependencies.

```sh
cargo add rolly-tokio@1 --no-default-features
```

`TokioExporter` accepts encoded OTLP requests through `TelemetrySink`, and `start_metrics` exports an app-owned `MetricsRegistry`. Metric exemplars read the current trace context through `rolly::metrics::set_trace_context_source`; `rolly-tracing` registers its source when it builds its layer.

## Signals

| Signal  | Format | Standard |
|---------|--------|----------|
| Traces  | OTLP `ExportTraceServiceRequest` protobuf | Yes |
| Logs    | OTLP `ExportLogsServiceRequest` protobuf  | Yes |
| Metrics | OTLP `ExportMetricsServiceRequest` protobuf | Yes |

Rolly exports all three signals using [OTLP/HTTP Protobuf](https://opentelemetry.io/docs/specs/otlp/). Use a receiver that supports OTLP/HTTP Protobuf for the signals you enable. OTLP/gRPC and OTLP/HTTP JSON are not supported.

## Metrics

Counter, Gauge, and Histogram with client-side aggregation:

```rust
use rolly::{counter, gauge, histogram};

let req = counter("http.server.requests", "Total HTTP requests");
// Fixed keys in ascending order; the values can vary per request.
let attrs = &[("method", "GET"), ("route", "/api/users"), ("status", "200")];
req.add(1, attrs);

let mem = gauge("process.memory.usage", "Memory usage in bytes");
mem.set(1_048_576.0, &[("unit", "bytes")]);

let latency = histogram(
    "http.server.duration",
    "Request latency in seconds",
    &[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0],
);
latency.observe(0.042, attrs);
```

Histograms report counts, buckets and extrema even when the sum is unavailable. A negative observation suppresses the optional OTLP sum for that cumulative series, including later snapshots.

Attribute order does not matter for unique keys. If a key occurs more than once in a metric observation, its last value is used before series lookup and export. Instruments in the global registry can capture an **exemplar** with `trace_id` + `span_id` from an active sampled rolly span.

To set both an OTLP unit and a limit on distinct attribute sets, use an app-owned registry's `*_with_options` methods:

```rust
use rolly::{InstrumentOptions, MetricsRegistry};

let registry = MetricsRegistry::new();
let latency = registry.histogram_with_options(
    "http.server.request.duration",
    "Request latency",
    &[0.005, 0.05, 0.5],
    InstrumentOptions::default().with_unit("s").with_max_cardinality(200),
);
latency.observe(0.042, &[("http.route", "/api/users")]);
```

If no limit is set, the instrument uses the registry's default. Re-registering a name with different options keeps the original instrument and its settings.

### Fixed metric attributes

Write fixed keys once in **strictly ascending order** (e.g. `method, route, status` above). Counters, gauges and histograms can use that slice directly instead of copying and sorting it. Values need not be sorted. Avoid sorting on every request or reordering duplicates: the last value for a key wins. Keep route templates bounded; never use individual request IDs as metric labels.

On one warmed counter with one writer, ordering five keys reduced recording time from **122 to 92 ns/add**; ordering sixteen reduced it from **505 to 302 ns/add**. No feature or new API is needed. See [measurements, controls and raw pairs](https://github.com/vectorian-rs/rolly/blob/main/docs/benchmarks/fixed-attributes.md).

### Many writers updating one counter

The default-off feature and binding APIs are [experimental](https://github.com/vectorian-rs/rolly/blob/main/docs/migration-1.0.md#stability): they may change in a minor release.

**Upgrading does not automatically make `counter.add(1, attrs)` faster.** Keep
the ordinary counter unless profiling shows threads waiting to update the same
counter. If many workers repeatedly record the same labels (for example,
`route=/checkout`), enable `experimental-striped-counter` on `rolly` and
[bind those labels once at startup](https://github.com/vectorian-rs/rolly/blob/main/docs/benchmarks/binding-paths.md#how-to-use-the-opt-in).
Each worker then calls `checkout.add(1)` on the cached handle: no label lookup
on that path, and writers can update separate cells instead of waiting on one
lock. Other routes need no handles. The exporter sums the cells and still emits
**one cumulative point** for the checkout labels.

**What got 21× faster?** Counter recording, not HTTP requests. On an M1 Max
with eight writers, 256 routes, 80% of adds to one route and exemplars off, the
ordinary and selectively striped paths on the **same build** recorded **8.9M
and 190.0M adds/s**. The instrument used **4.2 KiB more heap**, and median
collection plus encoding took **230.7 µs instead of 58.5 µs**. The separate
loopback HTTP test showed no request speedup. See the [measurements and raw data](https://github.com/vectorian-rs/rolly/blob/main/docs/benchmarks/binding-paths.md)
before choosing this tradeoff for your service.

### Standalone metrics with Tokio

Use an app-owned registry to export metrics without touching your tracing subscriber:

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let instance_id = String::from("instance-42");
use std::sync::Arc;
use rolly_tokio::{start_metrics, MetricsConfig, MetricsRegistry};

let registry = Arc::new(MetricsRegistry::new());
let latency = registry.histogram_with_unit(
    "http.server.request.duration",
    "Request latency",
    "s",
    &[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0],
);
let mut config = MetricsConfig::default(); // exports every 60s
config.service_name = "my-service".into();
config.resource_attributes = vec![("service.instance.id".into(), instance_id)];
// Checks the endpoint first, as `init` does.
let guard = start_metrics("http://localhost:4318/v1/metrics", registry, config).await?;
latency.observe(0.042, &[("method", "GET")]);
// On shutdown, collect once more and wait for pending export attempts:
guard.shutdown().await;
# Ok(())
# }
```

Units are OTLP instrument metadata, not point attributes; rolly does not convert values or bucket boundaries. App-owned registries disable exemplars by default; use `MetricsRegistry::with_exemplars()` to opt in when a rolly layer provides the trace context.

Both global-init and standalone metrics export every **60 seconds** by default. To retain the former 10-second global cadence, set `config.metrics_flush_interval = Some(Duration::from_secs(10))` on your `TelemetryConfig`. This does not change USE polling or the per-upload timeout.

### Tokio export limits and delivery

Traces, logs, and caller-supplied metrics share one 8 MiB memory budget covering queued payloads and uploads in flight; each payload is charged its size plus 64 bytes. When the budget is full, the oldest queued payloads are dropped, starting with whichever signal holds the most, and producers never block. The first drop emits one warning, and every drop is counted by `telemetry_dropped_total()`. Uploads in flight use at most half the budget, so new data always has room (batch assembly may briefly use one extra batch copy).

`max_request_bytes` caps live request bodies before compression (4 MiB by default; set it to match your receiver). The exporter sends a full batch without waiting for the flush interval and drops and counts a single live payload or snapshot that exceeds the limit, with one warning. Disk replay merges only up to the limit, but replays an individual batch spooled under a larger limit whole. `max_attribute_value_bytes` (32 KiB by default) cuts application attribute values, log bodies, span event names and status messages at a character boundary.

Built-in periodic metrics (including `spawn_metrics_loop` with `TokioExporter`) and explicit `send_metrics_snapshot` calls share one cumulative stream per exporter. Use `send_metrics` for unrelated requests or deltas; these remain eligible for disk buffering. Snapshots use a separate budget: at most one snapshot in flight and the newest pending snapshot, up to 4 MiB each. Replaced snapshots can lose intermediate gauge values and exemplars, but later cumulative counts include earlier observations. An oversized snapshot is dropped with a one-time warning, without replacing a valid pending snapshot.

Each upload has a 10-second deadline covering compression, retries, server-directed delays, and the response. Only HTTP 429, 502, 503 and 504, refused connections, and connections closed before a response are retried, with jittered backoff and `Retry-After` honored; a retry that would not fit the deadline is not attempted. Other statuses (including 204, 401 and 500), redirects, TLS failures and invalid URLs are not retried. A retry after a dropped connection can duplicate data. Delivery is not guaranteed.

An HTTP 200 is read as an OTLP acknowledgment. Partial rejections and warnings are reported but not retried, and a malformed, truncated or oversized acknowledgment is reported as unconfirmed delivery rather than success. Reports are structured `tracing` events without URLs, credentials or collector-provided text. Set custom budgets or deadline via `TelemetryConfig::limits`, `TokioExporter::start_with_limits`, or `MetricsConfig::limits`.

**Exporter diagnostics:** the `rolly_tokio::diagnostics` target follows the app's tracing subscriber. With built-in JSON stderr output, for example, `RUST_LOG=info,rolly_tokio::diagnostics=warn` shows exporter warnings and errors. Rolly never exports that target as OTLP logs or span events. Diagnostics are emitted when a subscriber is installed; startup failures returned by `init` can be reported by the caller.

The policy: diagnostics never repeat per batch, carry no URLs, credentials or collector-provided text, and are emitted by the exporter's worker, never on the thread that records telemetry.

| Event | Level | How often |
|---|---|---|
| Collector endpoint is down | `WARN` | Once per outage, per endpoint |
| Collector endpoint is back (`outage_seconds`, `failures_not_reported`) | `INFO` | Once per outage, per endpoint |
| Collector export or replay did not complete cleanly (`outcome`, `kept_on_disk`, `not_reported`) | `WARN` | First failure at once, then at most once a minute per endpoint; `not_reported` counts the failures in between. Reset when the endpoint answers again; failures still held back then are counted in the recovery event, or in one warning at shutdown |
| Export buffer full; payload larger than `max_request_bytes`; payload larger than half of `max_buffered_bytes`; oversized metrics snapshot | `WARN` | Once per cause, per exporter; every drop is counted by `telemetry_dropped_total()` |
| Disk buffer disabled, or spool segments skipped or dropped | `WARN` | Once per cause |
| Endpoint path is `/`; shutdown deadline expired | `WARN` | Once |
| Export task failed (a panic) | `ERROR` | Each time |

Each Collector endpoint (traces, logs, metrics) is tracked separately. It counts as down after no connection, no answer in time, or HTTP 429, 502, 503 or 504, and back once it takes or refuses a request. Other failures, such as HTTP 401 or 500, neither start nor end an outage.

**Exporter health:** `TokioExporter::stats()`, or `TelemetryGuard::exporter_stats()` after `init`, returns an `ExporterStats`: per endpoint whether it is configured, its queued bytes, requests accepted and failed (including replays and metric snapshots) and how long it has looked down; plus bytes in flight and `telemetry_dropped_total()`. An unconfirmed HTTP 200 counts as failed for these stats even though it is not retried or spooled. Reading stats takes two short locks:

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let guard = rolly_tokio::init(rolly_tokio::TelemetryConfig::default()).await?;
if let Some(stats) = guard.exporter_stats() {
    if let Some(down_for) = stats.traces.down_for {
        eprintln!("traces collector down for {down_for:?}, {} bytes queued", stats.traces.queued_bytes);
    }
}
# Ok(())
# }
```

Rolly suppresses instrumentation while polling its own HTTP operations. To catch events from detached HTTP tasks as well, OTLP excludes the targets `h2`, `hyper`, `hyper_rustls`, `hyper_util`, `reqwest`, `rustls`, `tokio_rustls`, `want` and their module targets at every level, including when those libraries are used by the app. This backstop does not filter other subscriber outputs.

**Shutdown:** `ExporterLimits::shutdown_timeout` defaults to **5 seconds** for the async drain, independent of upload queue depth. Inside Tokio, `Drop` only schedules a best-effort drain. Call and await `shutdown()` before stopping the runtime. At expiry the exporter cancels unfinished network work and counts abandoned live payloads as drops. A timed-out upload may already have reached the receiver.

The drain deadline is **not a process-exit deadline**. Tokio cannot cancel already running blocking work, such as a stalled spool write, and normal runtime teardown can still wait for it. A running disk operation can also keep the spool directory locked after the async drain returns; a new exporter in the same process may then start without disk buffering. Previously spooled data remains available for replay. Test time from termination signal to actual process exit on your deployment volume, within your real termination grace period.

### Tokio disk buffer (opt-in)

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let mut config = rolly_tokio::TelemetryConfig::default();
use rolly_tokio::{init, spool::SpoolConfig};

// Defaults: 64 MiB, 24 hours.
config.limits.disk = Some(SpoolConfig::new("/var/lib/my-service/telemetry"));
let guard = init(config).await?;
// Run your service, then drain before stopping Tokio.
guard.shutdown().await;
# Ok(())
# }
```

When an upload fails because the collector looks unavailable (HTTP 429, 502, 503 or 504, a refused or dropped connection, a failed DNS lookup, or the export deadline), the batch is written to disk instead of being dropped. Each signal's endpoint is tracked on its own. While one looks unavailable, new batches of that signal go straight to disk, and the exporter probes the endpoint by replaying its oldest spooled data, with a backoff from 1 to 30 seconds that also honors `Retry-After`. Once it answers, spooled batches are replayed oldest first, merged into requests of up to 1 MiB (a single original batch can be larger), alongside live traffic and without using its concurrency slots. Rejected batches, partial rejections and unconfirmed deliveries are never spooled, and neither are cumulative metric snapshots: the next snapshot supersedes them.

If a merged replay gets HTTP 400 or 413, or no answer before the deadline, the exporter halves the request size for that signal and retries, down to single batches, until its spooled data is drained. A rejected merged request never deletes its constituent batches. Successful uploads, partial or unconfirmed acknowledgments, and original batches rejected with HTTP 400 or 413 are not replayed again. Other failures, such as authentication, TLS or server errors, keep the data on disk and back off the replay, while new batches are still sent: such a failure does not mean the collector is down. A single batch the collector never answers in time is sent again at each probe, until it expires: without an answer, a slow collector looks the same as an unreachable one. Data of a signal the exporter does not send stays on disk until it expires. Replay requests are not covered by `max_buffered_bytes`: each signal replays one at a time, of up to 1 MiB or one spooled batch.

The spool keeps at most `max_bytes` in segment files of up to 4 MiB, or an eighth of `max_bytes` if that is smaller, and deletes the oldest segment when full; data older than `max_age` is deleted too, and a batch larger than `max_bytes` is not kept. All three count as drops, per payload, and so do a batch held back from an unavailable endpoint that cannot be written to disk and spooled data whose segment file something else deleted. A batch whose upload failed and that cannot be written is a failed delivery, reported but not counted.

**Disk buffering is best effort, not an at-least-once guarantee.** The spool can bridge an outage across a restart, but retention limits, disk failures and abrupt termination can lose data. Writes are not fsynced. A dropped connection can duplicate a batch, and after a restart a partly replayed segment starts again from its beginning.

Use one directory per process; a second exporter on the same directory runs without a spool, and the standalone metrics exporter ignores `disk`. Disk operations run one at a time. Any disk error, or a disk operation that takes longer than the export deadline once it starts, turns the spool off with one warning.

Use a spool path with no symlink components, Windows reparse points (including junctions), or `..`. For example, on macOS use `/private/tmp` rather than `/tmp`. The spool checks each parent before creating a child directory.

On Unix, the spool checks ownership and permissions when it opens, and never changes them:

- The spool directory must belong to the service account or root. It may be readable by others, such as the 0755 of `mkdir` or systemd's `StateDirectory=`, but it must not be writable by group or other users. Ancestors must be owned by the service account or root; any group- or world-writable ancestor must have the sticky bit set.
- The `traces`, `logs` and `metrics` directories inside it are created 0700, and segment files and the `.lock` file 0600. They must be owned by the service account. A signal directory or lock file that others can access, that another user owns, or that is a symlink keeps the exporter from opening the spool.
- A segment file that is not a regular 0600 file owned by the service account, or whose sequence number another segment file already uses, is left unread and outside the byte and age limits, with one warning, so the spool keeps working. Fix or rename it and restart to replay it. Recovery never overwrites an existing segment file.

In containers, a Kubernetes `emptyDir` (0777), a volume prepared with `fsGroup`, and the group-writable directories OpenShift uses for its arbitrary UIDs are writable by others without the sticky bit, so the spool refuses them, as its directory or above it. Make the mount sticky before the service starts, for example with an init container that runs as root, and point `dir` at a subdirectory, which the service creates 0700 under its own UID, arbitrary or not:

```yaml
initContainers:
  - name: spool-permissions
    image: busybox
    command: ["chmod", "1777", "/var/spool/my-service"]
    securityContext:
      runAsUser: 0
    volumeMounts:
      - name: spool
        mountPath: /var/spool/my-service
# and in the service: SpoolConfig::new("/var/spool/my-service/telemetry")
```

Where no container may run as root, as under OpenShift's default `restricted-v2` SCC, use a directory under `/tmp` of the container filesystem instead. It outlasts collector outages but not container restarts.

On platforms without Unix modes, configure equivalent permissions yourself.

## OTel Semantic Fields

All three signals now emit the resource attribute `deployment.environment.name` instead of `deployment.environment`. Update dashboards, alerts, and Collector rules that query the legacy key. If you need both temporarily, add `deployment.environment` explicitly to `resource_attributes`; custom resource attributes override generated values, and the last value for a repeated key wins.

For programmatic config, resource identity resolves as follows:

| Application settings | Exported value |
|---|---|
| `service_name`, `service_version`, or `environment` field | Supplies its corresponding canonical resource key. |
| A custom canonical key (`service.name`, `service.version`, `deployment.environment.name`) | Overrides the corresponding field; the last value for that key wins. |
| Custom `deployment.environment` | Exported as a separate legacy key. Does not override the `environment` field. |
| Both deployment keys | Both are exported with their own values. |

For new instrumentation, `constants::fields` provides `HTTP_REQUEST_METHOD`, `HTTP_RESPONSE_STATUS_CODE`, `URL_PATH`, and `URL_FULL`. Legacy constants retain their values and are not rewritten on export. Choose a URL field based on what you actually record; a path is not a full URL.

The tracing layer recognizes standard OTel control fields:

```rust
let span = tracing::info_span!(
    "http_request",
    "otel.kind" = "server",
    "otel.status_code" = tracing::field::Empty,
    "otel.status_message" = tracing::field::Empty,
);

// Set status after processing:
span.record("otel.status_code", "ok");
```

| Field | OTLP Mapping | Values |
|-------|-------------|--------|
| `otel.kind` | `SpanKind` | server, client, producer, consumer, internal |
| `otel.status_code` | `StatusCode` | ok, error, unset |
| `otel.status_message` | `SpanStatus.message` | any string |

These fields are consumed by the layer and do **not** appear as span attributes in exported data.

## Tracing across services

When checkout retries a payment, both attempts share a trace ID. Each attempt needs its own client span ID so payments can identify **which attempt** called it. An explicit `trace_id` alone cannot provide that link.

With the Rolly layer installed, extract a **trusted** caller's [W3C Trace Context](https://www.w3.org/TR/trace-context/) before creating the server span. Create a client span for each outbound attempt. Inject **inside** that span, not from its parent. The same helpers are available from `rolly_tracing` without Tokio.

For async HTTP, instrument the handler future with the server span. Give each outbound attempt its own client span, and call `current_trace_context()` and `inject()` **inside the same instrumented future** that awaits the HTTP send. The runnable [async propagation example](https://github.com/vectorian-rs/rolly/blob/main/rolly-tokio/examples/async_propagation.rs) shows the full adapter, including trusted extraction, bounded multi-header `tracestate` handling, and a single retry on HTTP 503.

With the Quick Start Collector running, start this demo peer in a second terminal. It alternates 503 and 200 so the example exercises both attempts:

```sh
python3 - <<'PY'
from http.server import BaseHTTPRequestHandler, HTTPServer
from itertools import cycle

statuses = cycle((503, 200))

class Payments(BaseHTTPRequestHandler):
    def do_GET(self):
        print(self.headers.get("traceparent"), flush=True)
        self.send_response(next(statuses))
        self.end_headers()

HTTPServer(("127.0.0.1", 8080), Payments).serve_forever()
PY
```

Then run this from a checkout of Rolly:

```sh
cargo run --locked -p rolly-tokio --example async_propagation -- http://127.0.0.1:8080/
```

The peer prints two `traceparent` headers with the same trace ID and different parent IDs. The Quick Start's `collector-output/traces.json` shows two `payment_attempt` spans under `checkout`. Stop the demo peer with Ctrl+C.

- Prefer `parent: None` for request boundaries. With ordinary contextual syntax (`info_span!("request")`), a local ancestor visible to Rolly (for example, middleware) wins. Keep the closure to **one** constructor: the first root seen by Rolly consumes the context, and disabled or filtered spans do not consume it.
- For async work use `tracing::Instrument` to instrument the future, including the actual send. Do not hold an entered span guard across `.await`. A newly spawned task does not automatically inherit its caller's span.
- Reject duplicate parent headers. Missing or invalid parents start a local root; invalid state alone is dropped. Use fresh outbound headers or clear both old headers first. Do not forward vendor state across a trust boundary.
- Valid `tracestate` is forwarded **and included in every exported span**. Never put secrets or personal data in it. Up to 512 bytes per span plus protobuf overhead count toward buffer and request limits before compression. To keep the trace ID, parent and sampling decision but discard vendor state for both export and forwarding, use `TraceContext::extract(traceparent, None)`.
- Do not accept arbitrary public headers: an upstream sampled bit can override local root sampling. Pass `None` for untrusted callers. Context is not authentication.

## Sampling

**Local roots** sample deterministically from the trace ID and configured rate. Children inherit their parent's decision. Explicitly accepted remote parents supply the sampled bit **even at local rate zero**. Disable trace export separately if you must not export spans. An unsampled span can still inject context downstream.

- `Some(1.0)` or `None` — sample all local roots (default)
- `Some(0.1)` — sample about 10% of local roots
- `Some(0.0)` — sample no local roots

At local rate zero, Rolly still exports spans for a sampled remote parent. By default it only attaches events already enabled for OTLP logs, so a service with INFO logs need not evaluate expensive DEBUG or TRACE fields. Set `config.span_event_level = Some(rolly_tokio::LogLevel::Trace)` to capture all span events without increasing log volume. This enables field evaluation even outside sampled spans: `tracing` checks callsite interest before it supplies an event's parent. Other layers (including stderr) can independently enable fields.

Child spans and span events within a sampled-out trace are suppressed. OTLP logs are exported independently of trace sampling and keep their correlation IDs, even if the corresponding trace was not exported. Metrics are never sampled.

Random trace and span IDs come from a per-thread generator seeded once from the operating system. A process that forks after creating spans, without `exec`, continues that generator in both parent and child, so both produce the same IDs on the forking thread. Fork before creating spans, or `exec` after forking.

## Comparing with the OpenTelemetry SDK

Choose by signal support, propagation needs and workload. Rolly sends OTLP/HTTP without generated protobuf messages or a gRPC client. The SDK's dependency graph depends on its enabled exporters and features. Inspect the graph you actually deploy (for example, `cargo tree --locked -p rolly-tokio -e normal` with default tracing versus `--no-default-features`). Compare clean release builds of the **same application** on the same target with fresh target directories; a count or compile time from another feature set is not a switching estimate.

The [recording comparison](https://github.com/vectorian-rs/rolly/blob/main/docs/benchmark-methodology.md) measures warmed instruments, not HTTP delivery. Rolly can be competitive for a few labels and slower at higher label counts; neither that benchmark nor the loopback exporter benchmark establishes an end-to-end advantage over the SDK.

## Verification

The [release checks](https://github.com/vectorian-rs/rolly/blob/main/docs/verification-gaps.md#release-packages) include fresh consumers and local outage/replay tests. Before deployment, test recovery, resource use and process exit on your own volume with your termination grace period.

- Kani harnesses for bounded encoder, ID and metric properties ([scope and toolchain requirements](https://github.com/vectorian-rs/rolly/blob/main/rolly/verification/README.md))
- 3 TLA+ specifications (byte-budgeted exporter/control, spool/replay, metrics registry concurrency); [bounded scopes and repeatable checks](https://github.com/vectorian-rs/rolly/blob/main/rolly/verification/README.md)
- 3 cargo-fuzz targets for crash/panic freedom
- Property tests for field encoding, trace-ID parsing and request merging
- Wire-compatibility tests: rolly encodes, prost/opentelemetry-proto decodes
- OTLP acknowledgment parser checked against prost on valid, malformed and truncated responses

## License

MIT
