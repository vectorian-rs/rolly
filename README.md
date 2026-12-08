# rolly

Lightweight Rust observability. Hand-rolled OTLP protobuf over HTTP, built on [tracing](https://docs.rs/tracing).

No `opentelemetry`, `tonic`, or `prost`.

## Crates

| Crate | Description |
|-------|-------------|
| [`rolly`](https://crates.io/crates/rolly) | Runtime-agnostic core. Encoding, metrics, tracing layer. Zero runtime deps. |
| [`rolly-tokio`](https://crates.io/crates/rolly-tokio) | Tokio transport. Batching HTTP exporter via reqwest. |

Both share a workspace version. Add the runtime crate that matches your async runtime — it re-exports everything from `rolly` core.

Upgrading? See the [0.16 → 1.0 migration guide](docs/migration-1.0.md).

## Quick Start (tokio)

```toml
[dependencies]
rolly-tokio = "0.16"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tracing = "0.1"
```

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
use rolly_tokio::{try_init_global, OtlpEndpoint, TelemetryConfig};
use std::time::Duration;

let mut config = TelemetryConfig::default();
config.service_name = "my-service".into();
config.service_version = env!("CARGO_PKG_VERSION").into();
config.environment = "prod".into();
config.otlp_traces_endpoint = Some(OtlpEndpoint::try_base("http://collector:4318")?);
config.otlp_logs_endpoint = Some(OtlpEndpoint::try_base("http://collector:4318")?);
config.otlp_metrics_endpoint = Some(OtlpEndpoint::try_base("http://collector:4318")?);
config.use_metrics_interval = Some(Duration::from_secs(30));
let guard = try_init_global(config)?;

// Enabled signals are exported as OTLP/HTTP Protobuf.
tracing::info_span!("process_job", job_id = 42).in_scope(|| {
    tracing::info!("job completed");
});

// Wait for pending export attempts before the Tokio runtime exits.
guard.shutdown().await;
# Ok(())
# }
```

Your application owns configuration loading. If you use a config file, parse it in your application and copy its telemetry settings into `TelemetryConfig`. Initialization uses the config you pass. Set any endpoint to `None` to disable that signal. Invalid endpoint URLs fail initialization rather than discarding telemetry later. Call `guard.shutdown().await` while the Tokio runtime is still running. Inside Tokio, dropping the guard only schedules a best-effort drain; runtime teardown can cancel it. Outside Tokio, dropping the guard waits up to the configured shutdown deadline.

Config structs are `#[non_exhaustive]`. When migrating from a struct literal (even one with `..Default::default()`), start with the config's default or constructor, then set the public fields you need. Use `SpoolConfig::new(dir)` for a disk spool or `MetricsExportConfig::new(service_name)` if you encode metrics in a custom transport.

### Hosted backends, compression and environment variables

Backends that authenticate with a header, such as an API key, take it in `otlp_headers`, an `OtlpHeaders` built from `(name, value)` pairs; it is sent with every request for all three signals. Header values never appear in logs or in the configs' `Debug` output. `Compression::Gzip` gzips request bodies:

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let api_key = "my-test-key";
use rolly_tokio::{try_init_global, Compression, OtlpEndpoint, TelemetryConfig};

let mut config = TelemetryConfig::default();
config.service_name = "my-service".into();
config.otlp_traces_endpoint = Some(OtlpEndpoint::try_base("https://api.honeycomb.io")?);
config.otlp_headers = [("x-honeycomb-team", api_key)].into();
config.otlp_compression = Compression::Gzip;
let guard = try_init_global(config)?;
// Run your service, then drain before stopping Tokio.
guard.shutdown().await;
# Ok(())
# }
```

`TelemetryConfig::from_env()` starts from the defaults and reads the standard OpenTelemetry variables: `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_EXPORTER_OTLP_ENDPOINT` and its `_TRACES_`, `_LOGS_` and `_METRICS_` variants, `OTEL_EXPORTER_OTLP_HEADERS`, and `OTEL_EXPORTER_OTLP_COMPRESSION`. Assign fields after `from_env()` to override environment settings:

```rust,ignore
use rolly_tokio::{init_global_once, TelemetryConfig};

let mut config = TelemetryConfig::from_env();
config.service_version = env!("CARGO_PKG_VERSION").into();
let guard = init_global_once(config);
// Run your service, then drain before stopping Tokio.
guard.shutdown().await;
```

```sh
OTEL_SERVICE_NAME=checkout \
OTEL_EXPORTER_OTLP_ENDPOINT=https://otlp.example.com \
OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20$TOKEN" \
OTEL_EXPORTER_OTLP_COMPRESSION=gzip \
./my-service
```

Without an endpoint variable, export stays off. `OTEL_EXPORTER_OTLP_ENDPOINT` is a base URL: rolly appends `/v1/traces`, `/v1/logs`, or `/v1/metrics` to its path. A signal-specific variable is a complete URL used as-is, including a custom path or query; it overrides the generic URL for that signal. A full HTTP URL without a path sends to `/`. URLs must have an `http://` or `https://` scheme and a host; fragments are not accepted. Programmatic config uses the same distinction: `Some(OtlpEndpoint::try_base(base_url)?)` for a base or `Some(OtlpEndpoint::try_full(url)?)` for a complete URL. Invalid values, protocols other than `http/protobuf`, signal-specific headers and compression, and timeout variables are ignored with a warning on stderr. `TokioExporter` and standalone metrics take the same settings as `ExporterConfig::headers`/`compression` and `MetricsConfig::headers`/`compression`.

## Composable Setup (no global subscriber)

For frameworks that manage their own tracing subscriber:

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
use rolly_tokio::{TokioExporter, ExporterConfig, TelemetryGuard, TelemetrySink};
use rolly::{build_layer, LayerConfig};
use std::sync::Arc;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

let mut exporter_config = ExporterConfig::default();
exporter_config.traces_url = Some("http://collector:4318/v1/traces".into());
let exporter = TokioExporter::start(exporter_config)?;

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

```rust
use rolly::{build_layer, LayerConfig, NullSink};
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
req.add(1, &[("method", "GET"), ("status", "200")]);

let mem = gauge("process.memory.usage", "Memory usage in bytes");
mem.set(1_048_576.0, &[("unit", "bytes")]);

let latency = histogram(
    "http.server.duration",
    "Request latency in seconds",
    &[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0],
);
latency.observe(0.042, &[("method", "GET"), ("route", "/api/users")]);
```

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
let guard = start_metrics("http://localhost:4318/v1/metrics", registry, config)?;
latency.observe(0.042, &[("method", "GET")]);
// On shutdown, collect once more and wait for pending export attempts:
guard.shutdown().await;
# Ok(())
# }
```

Units are OTLP instrument metadata, not point attributes; rolly does not convert values or bucket boundaries. App-owned registries disable exemplars by default; use `MetricsRegistry::with_exemplars()` to opt in when a rolly layer provides the trace context.

Both global-init and standalone metrics export every **60 seconds** by default. To retain the former 10-second global cadence, set `config.metrics_flush_interval = Some(Duration::from_secs(10))` on your `TelemetryConfig`. This does not change USE polling or the per-upload timeout.

### Tokio export limits and delivery

Traces, logs, and caller-supplied metrics share one 8 MiB memory budget covering queued payloads and uploads in flight; each payload is charged its size plus 64 bytes. When the budget is full, the oldest queued payloads are dropped, starting with whichever signal holds the most, and producers never block. The first drop prints one warning, and every drop is counted by `telemetry_dropped_total()`. Uploads in flight use at most half the budget, so new data always has room (batch assembly may briefly use one extra batch copy).

Built-in periodic metrics use a separate budget: at most one snapshot in flight and the newest pending snapshot, up to 4 MiB each. Replaced snapshots can lose intermediate gauge values and exemplars, but later cumulative counts include earlier observations. An oversized snapshot is dropped with a one-time warning, without replacing a valid pending snapshot.

Each upload has a 10-second deadline covering compression, retries, server-directed delays, and the response. Only HTTP 429, 502, 503 and 504, refused connections, and connections closed before a response are retried, with jittered backoff and `Retry-After` honored; a retry that would not fit the deadline is not attempted. Other statuses (including 204, 401 and 500), redirects, TLS failures and invalid URLs are not retried. A retry after a dropped connection can duplicate data, so delivery is at-least-once at best.

An HTTP 200 is read as an OTLP acknowledgment. Partial rejections and warnings are reported but not retried, and a malformed, truncated or oversized acknowledgment is reported as unconfirmed delivery rather than success. Reports go to stderr without URLs, credentials or collector-provided text. Set custom budgets or deadline via `TokioExporter::start_with_limits`, `try_init_global_with_limits`, or `MetricsConfig::limits`.

**Shutdown:** `ExporterLimits::shutdown_timeout` defaults to **5 seconds** for the whole shutdown, independent of the number of upload waves. Under Kubernetes’ default 30-second termination grace period, that leaves 25 seconds for the rest of the application’s shutdown, assuming shutdown starts promptly. At expiry the exporter cancels unfinished network work and counts abandoned live payloads as drops. Previously spooled data stays available for replay; blocking disk operations already in progress may still finish. A timed-out upload may already have reached the receiver.

### Tokio disk buffer (opt-in)

```rust
# #[tokio::main]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
# let config = rolly_tokio::TelemetryConfig::default();
use rolly_tokio::{spool::SpoolConfig, try_init_global_with_limits, ExporterLimits};

let mut limits = ExporterLimits::default();
// Defaults: 64 MiB, 24 hours.
limits.disk = Some(SpoolConfig::new("/var/lib/my-service/telemetry"));
let guard = try_init_global_with_limits(config, limits)?;
// Run your service, then drain before stopping Tokio.
guard.shutdown().await;
# Ok(())
# }
```

When an upload fails because the collector looks unavailable (HTTP 429, 502, 503 or 504, a refused or dropped connection, a failed DNS lookup, or the export deadline), the batch is written to disk instead of being dropped. Each signal's endpoint is tracked on its own. While one looks unavailable, new batches of that signal go straight to disk, and the exporter probes the endpoint by replaying its oldest spooled data, with a backoff from 1 to 30 seconds that also honors `Retry-After`. Once it answers, spooled batches are replayed oldest first, merged into requests of up to 1 MiB (a single original batch can be larger), alongside live traffic and without using its concurrency slots. Rejected batches, partial rejections and unconfirmed deliveries are never spooled, and neither are cumulative metric snapshots: the next snapshot supersedes them.

If a merged replay gets HTTP 400 or 413, or no answer before the deadline, the exporter halves the request size for that signal and retries, down to single batches, until its spooled data is drained. A rejected merged request never deletes its constituent batches. Successful uploads, partial or unconfirmed acknowledgments, and original batches rejected with HTTP 400 or 413 are not replayed again. Other failures, such as authentication, TLS or server errors, keep the data on disk and back off the replay, while new batches are still sent: such a failure does not mean the collector is down. A single batch the collector never answers in time is sent again at each probe, until it expires: without an answer, a slow collector looks the same as an unreachable one. Data of a signal the exporter does not send stays on disk until it expires. Replay requests are not covered by `max_buffered_bytes`: each signal replays one at a time, of up to 1 MiB or one spooled batch.

The spool keeps at most `max_bytes` in segment files of up to 4 MiB, or an eighth of `max_bytes` if that is smaller, and deletes the oldest segment when full; data older than `max_age` is deleted too, and a batch larger than `max_bytes` is not kept. All three count as drops, per payload, and so do a batch held back from an unavailable endpoint that cannot be written to disk and spooled data whose segment file something else deleted. A batch whose upload failed and that cannot be written is a failed delivery, reported but not counted. Spooled data survives restarts, so delivery is at-least-once: a dropped connection during replay can resend batches, and after a restart a partly replayed segment is replayed from its start. Writes are not fsynced. Use one directory per process; a second exporter on the same directory runs without a spool, and the standalone metrics exporter ignores `disk`. Disk operations run one at a time. Any disk error, or a disk operation that takes longer than the export deadline once it starts, turns the spool off with one warning.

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

All three signals now emit the resource attribute `deployment.environment.name` instead of `deployment.environment`. Update dashboards, alerts, and Collector rules that query the legacy key. If you need both temporarily, add `deployment.environment` explicitly to `resource_attributes`, or set it in `OTEL_RESOURCE_ATTRIBUTES`, where it also sets `environment`; custom resource attributes override generated values, and the last value for a repeated key wins.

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

## Sampling

Trace sampling is **deterministic based on trace_id** — the same trace always gets the same decision across services.

- `Some(1.0)` or `None` — export all traces (default)
- `Some(0.1)` — export 10% of traces
- `Some(0.0)` — export no traces

Child spans and span events within a sampled-out trace are suppressed. OTLP logs are exported independently of trace sampling and keep their correlation IDs, even if the corresponding trace was not exported. Metrics are never sampled.

## Why not OpenTelemetry SDK?

- Version lock-step across `opentelemetry-*` crates
- ~120 transitive dependencies, 3+ minute compile times
- `drop()` doesn't flush (shutdown footgun)
- gRPC bloat from `tonic`/`prost`

rolly hand-rolls the protobuf wire format. The wire format has been stable since 2008.

## Verification

- 20 Kani proof harnesses for protobuf encoding correctness
- 3 TLA+ specifications (byte-budgeted exporter/control, spool/replay, metrics registry concurrency); [bounded scopes and repeatable checks](rolly/verification/README.md)
- 3 cargo-fuzz targets for crash/panic freedom
- 9 proptests for roundtrip encoding
- Wire-compatibility tests: rolly encodes, prost/opentelemetry-proto decodes
- OTLP acknowledgment parser checked against prost on valid, malformed and truncated responses

## License

MIT
