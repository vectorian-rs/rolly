# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2026-12-16

[Release notes](https://github.com/vectorian-rs/rolly/releases/tag/v1.0.0) · [Migration from 0.16](docs/migration-1.0.md)

### Added
- `TelemetrySink::send_metrics_snapshot` defaults to `send_metrics` for existing sinks. `TokioExporter` coalesces these snapshots without spooling them, including those from `spawn_metrics_loop`. Use one snapshot stream per exporter.
- W3C `traceparent` and `tracestate` propagation via `TraceContext`, `with_remote_parent` and `current_trace_context`. Explicitly accepted remote parents supply the sampling decision even at a local root sampling rate of zero. At rate zero, span events default to the OTLP log threshold. Set `span_event_level` to capture more events independently of log export.
- `rolly-tracing`, a new crate with `build_layer` and `LayerConfig`. The core is logging-independent; the Tokio transport still uses `tracing` for diagnostics and HTTP suppression.
- `rolly::metrics::set_trace_context_source` tells metric exemplars how to find the current trace context. `rolly-tracing` sets it when it builds its layer.
- `rolly-tokio` has a default `tracing` feature for `init` and the re-exported layer. Disabling it leaves the exporter, standalone metrics, and transport diagnostics available.
- `rolly_tokio::init(config).await` is the one way to set up telemetry: it checks every configured endpoint, starts the exporter and installs the global subscriber, and returns `Result<TelemetryGuard, InitError>`. Each endpoint must accept a connection (directly or through a proxy), complete TLS for `https`, and answer an empty OTLP export with HTTP 200, as every export must, sent with the configured headers and compression. Connection failures, timeouts and HTTP 429, 502, 503 and 504 are retried until `ExporterLimits::startup_timeout` (default 10 seconds); TLS failures and other statuses fail at once. A collector endpoint whose path is `/` is reported with a warning once the subscriber is installed. `StartError::Unreachable` holds an `EndpointError` that names the signal and the failed `EndpointCheck`, never the URL.
- The Tokio exporter emits one diagnostic when a signal's endpoint goes down (no connection, no answer, or HTTP 429, 502, 503 or 504) and one when it accepts an export again, with the outage length. Works with or without the disk spool.
- `TelemetryConfig::limits` sets the startup timeout, memory budgets, export and shutdown deadlines, and disk spool for `init`.
- `rolly-tokio/examples/config_from_env.rs` and a README section show how to build a `TelemetryConfig` from the standard `OTEL_*` variables in application code.
- The default-off `rolly/experimental-striped-counter` feature lets applications bind stable labels once and opt a hot counter series into striped storage. Ordinary counters are unchanged; see the [recording and collection measurements](docs/benchmarks/binding-paths.md).
- `InstrumentOptions` and the registry's `counter_with_options`, `gauge_with_options`, and `histogram_with_options` methods support setting the OTLP unit and cardinality limit together.
- Tokio standalone metrics export from an app-owned registry, with a 60-second default interval, OTLP instrument units, and opt-in exemplars.
- Opt-in disk spool for the Tokio exporter (`ExporterLimits::disk`). Batches the collector could not take are kept on disk (default 64 MiB and 24 hours, oldest dropped first) and replayed oldest first once it answers. Each signal's endpoint is tracked on its own: while one is unavailable, new batches of that signal go to disk untried and the endpoint is probed with a 1–30 second backoff that honors `Retry-After`. Spooled data is deleted only once the collector takes it or refuses it as invalid; if it refuses a merged replay as invalid or too large, or does not answer it in time, the request size is halved until it fits, down to single batches. Other replay failures, such as authentication or server errors, keep the data and back off the replay without holding back new batches. Cumulative metric snapshots are never spooled, and the standalone metrics exporter ignores `disk`. Each dropped payload is counted once, except that a replayed batch the spool deletes to make room while its replay is in flight counts as dropped even if that replay delivers it. Disk operations run one at a time, each bounded by the export deadline from when it starts. Symlinked spool paths and ancestors are refused. On Unix, spool files are owner-only; a spool directory others can write to, or a signal directory or lock file others can access, is refused, and an unsafe segment file, or one whose sequence number is taken, is skipped with a warning.
- `rolly::spool`: a size- and age-bounded on-disk segment store for the runtime crates. The low-level API uses `Signal::{Traces, Logs, Metrics}` instead of numeric indexes for `append`, `read`, `has_data`, and `Chunk::signal`. `SpoolConfig` and the disk format are unchanged.
- OTLP request headers, for backends that authenticate with one: `rolly::OtlpHeaders`, set with `TelemetryConfig::otlp_headers`, `ExporterConfig::headers` and `MetricsConfig::headers`. `OtlpHeaders::validate` checks them when the exporter starts; they are marked sensitive in the HTTP client, and their values are left out of every log line and of `Debug` output.
- Gzip request compression: `rolly::Compression`, set with `TelemetryConfig::otlp_compression`, `ExporterConfig::compression` or `MetricsConfig::compression`. Each request is compressed once, at the fastest gzip level, on Tokio's blocking pool and within its export deadline, and retries resend the same bytes. If compression uses up the deadline, nothing is sent, the batch is reported as failed, and the collector is not treated as unavailable. Spooled data is stored uncompressed. Off by default.

- `TokioExporter::stats()` and `TelemetryGuard::exporter_stats()` return `ExporterStats`: per endpoint whether it is configured, queued bytes, requests accepted and failed (including replays and snapshots) and how long it has looked down; plus bytes in flight and the drop counter.
- `ExporterLimits::max_request_bytes` (default 4 MiB, before compression) bounds every request body. Batches stop before it and are sent as soon as a request's worth is queued; disk replays merge at most that much (a single batch spooled under a larger limit is replayed whole); a payload or snapshot larger than it is dropped, counted and warned about once.
- `max_attribute_value_bytes` on `TelemetryConfig` and `LayerConfig` (default 32 KiB) cuts string attribute values, log bodies, span event names and status messages at a character boundary.
- `production_path` benchmark: one instrumented request through `build_layer`, the Tokio exporter and HTTP to a local collector, with no rolly, metrics only, 1% sampled tracing and full tracing.

### Changed
- The default-off binding API is [experimental](docs/migration-1.0.md#stability); `RowStorage` and `BindError` are non-exhaustive. Ordinary counter defaults are unchanged.
- Recording span fields can safely update exemplar-enabled metrics, including with JSON stderr enabled. Statically unused OTLP events no longer evaluate fields unless another layer wants them.
- `init` retains an existing `log` logger and returns a guard after installing a subscriber. `InitError::SubscriberAlreadySet` now holds `tracing::subscriber::SetGlobalDefaultError`.
- Empty OTLP string and byte values retain their oneof type, including empty metric point labels. `ExporterConfig` debug output hides endpoint URLs as well as header values.
- `build_layer` can be installed after an application layer, and `TelemetryGuard` warns if dropped unused.
- **Breaking:** The Tokio facade no longer re-exports all core modules. Removed the inert backpressure setting, public trace-ID helpers, drop-counter mutators and legacy metric event constants. Header validation errors are typed and spool discard reasons are non-exhaustive. See the [migration guide](docs/migration-1.0.md).
- Stderr `RUST_LOG` filtering now uses target prefixes and levels instead of `EnvFilter`. Bracketed span and field directives are no longer supported and cause the filter to fall back to `info`, with a warning on stderr. OTLP export is unchanged.
- Disk spool expiry and per-signal lookups no longer scan the entire backlog. Deduplication of wide resource attributes and updates on wide spans no longer scan a growing attribute list for every key. See the [scaling benchmarks](docs/benchmarks/quadratic-followups.md).
- Spans whose trace is not exported (sampled out, or with trace export off) keep only their trace context: no attribute copies, timing or event storage. In the `production_path` benchmark a request costs 41% less with metrics only and 35% less with 1% sampling; exported spans move their data out at close instead of copying it (13% less with full tracing).
- The tracing layer encodes its resource and scope once instead of for every span and log record, and the Tokio exporter joins a live batch's payloads so adjacent items sharing a resource and scope need only one wrapper, without changing item order. Payloads from other `TelemetrySink` users that are not shaped like rolly's are still sent as they are, and disk replays still join spooled batches as stored, so a replayed request repeats the resource once per spooled batch.
- The tracing layer no longer copies strings `tracing` provides as `&'static str`: attribute keys, span names, event names and severity text.
- The tracing layer encodes each payload into a reusable per-thread buffer and copies out exactly the bytes written (a thread keeps at most 16 KiB between payloads), sizes attribute lists from the callsite's field count, and moves an event's fields from its log record to its span event instead of cloning them. Metric exemplars read the current trace context without cloning the current span. In the `production_path` benchmark, together with the two entries above, a fully traced request costs 36% less (6.3 µs to 4.0 µs) with 62% fewer allocations (100 to 38) and 45% fewer request bytes; with metrics only it costs 6% less.
- String values longer than 32 KiB are now cut; raise `max_attribute_value_bytes` to keep longer ones.
- Failed exports and replays are warned about at once, then at most once a minute per endpoint, with `not_reported` counting the failures between; failures still held back when the endpoint recovers are counted in its recovery event (`failures_not_reported`), or in one warning at shutdown. Before, an outage without a disk spool printed one warning per batch. All exporter diagnostics, including the oversized-snapshot warning, are now emitted by the worker.
- **Breaking:** The `tracing` layer moved from `rolly` to `rolly-tracing`. `rolly` no longer depends on `tracing` or `tracing-subscriber`. Use `rolly_tracing::{build_layer, LayerConfig}`; `rolly-tokio` still re-exports them, so `rolly_tokio::build_layer` is unchanged.
- **Breaking:** Metric registry warnings (an instrument registered as another type, options that differ from the first registration, a cardinality limit reached) go to stderr instead of being emitted as `tracing::warn!` events. A differing-options warning is printed once per instrument.
- **Breaking:** OTLP log records now default to `INFO`; set `otlp_log_level = LogLevel::Trace` to include application `DEBUG` and `TRACE` records again, or `LogLevel::Off` to disable log records. This does not change trace sampling, span events or stderr filtering.
- **Breaking:** `init_global_once` and `try_init_global` are removed; use `init(config).await`. It returns an error instead of panicking, including when a global subscriber is already set.
- **Breaking:** `TokioExporter::start`, `TokioExporter::start_with_limits` and `start_metrics` are `async` and check their endpoints the same way before starting. A collector that is down at startup is now an error.
- **Breaking:** `ExporterLimits` moved to `rolly` (still available as `rolly_tokio::ExporterLimits`) and gained `startup_timeout`.
- **Breaking:** `TelemetryConfig`, `LayerConfig`, `MetricsConfig`, `MetricsExportConfig`, `ExporterConfig`, `ExporterLimits`, and `SpoolConfig` can no longer be constructed with struct literals outside their defining crate (including literals using `..Default::default()`). Start with `Default`, or use `SpoolConfig::new(dir)` and `MetricsExportConfig::new(service_name)`, then assign public fields.
- **Breaking:** `StartError::HttpClient` now contains rolly's opaque `HttpClientError`; use `Error::source()` for the underlying transport cause. Zero global metrics or USE intervals return `InitError::InvalidConfig` instead of `InitError::Exporter`.
- **Breaking:** Traces, logs, and metrics emit `deployment.environment.name` instead of `deployment.environment`. Update dashboard and Collector queries or add the legacy key explicitly as a custom resource attribute. Added current HTTP method/status and URL field constants without changing the existing constants.
- **Breaking:** Global metrics now export every 60 seconds by default, matching standalone metrics. Set `metrics_flush_interval` to 10 seconds to retain the previous cadence. USE polling and upload deadlines are unchanged.
- **Breaking:** `TelemetryConfig`'s OTLP endpoint fields hold `OtlpEndpoint` values. Use `OtlpEndpoint::try_base(url)` for a base URL or `OtlpEndpoint::try_full(url)` for an exact signal URL. `OtlpEndpoint::url()` and `is_full()` read them back.
- Resource and metric point attribute keys are unique on the wire; the last value for a repeated key wins. A `service.name`, `service.version` or `deployment.environment.name` in `resource_attributes` now replaces the configured value instead of being sent alongside it, and the startup log shows the value sent. Duplicate metric attribute keys are normalized before series lookup and cardinality accounting.
- `InitError`, `StartError::HttpClient` and `HttpClientError` no longer repeat their cause in their messages; it is available through `Error::source()`, so error-chain reports print each cause once.
- `OtlpEndpoint::resolve` puts exactly one `/` between a base URL and the signal path, whether or not the path starts with one.
- Requires Rust 1.99.1 or newer, declared as the workspace `rust-version`. Development and CI use the pinned 1.99.1 toolchain.
- `rolly-tokio` requires Tokio 1.41 or newer.
- Tokio keeps traces, logs and caller-supplied metrics in one byte budget (default 8 MiB; each payload costs its size plus 64 bytes) covering queued payloads and uploads in flight. When full, the oldest queued payloads are dropped and the first drop prints a warning. Uploads in flight use at most half the budget. Built-in cumulative metrics keep one in-flight snapshot and only the newest pending snapshot.
- **Breaking:** `ExporterConfig::channel_capacity` is removed; `ExporterLimits::max_buffered_bytes` is the memory limit.
- Tokio OTLP delivery has an overall deadline, honors `Retry-After` on retryable failures, and disables redirects. It retries only HTTP 429/502/503/504, refused connections and disconnects before a response; other statuses, TLS failures, invalid URLs, DNS failures and malformed responses are not retried.
- Tokio reads an HTTP 200 as an OTLP acknowledgment: full success, success with a warning, partial rejection, or unconfirmed delivery (malformed, truncated or oversized). None of these are retried, and collector text is never logged.
- `rolly-tokio` no longer depends on `prost` at runtime. A small private parser decodes the acknowledgment; prost remains a test-only reference.
- App-owned registries no longer capture exemplars by default. Use `MetricsRegistry::with_exemplars()` to restore capture when a rolly tracing layer is present. The global registry is unchanged.
- Exported metrics carry their instrument unit (empty for instruments with no unit).
- **Breaking:** `MetricsExportConfig::start_time` is removed. Cumulative points use the registry's creation time as `start_time_unix_nano`.
- **Breaking:** `MetricsRegistry::collect` and raw snapshot types are internal. Custom OTLP exporters can use `collect_and_encode_registry`; benchmarks can use `rolly::bench::collect_metrics` with `_bench`. There is no public API for reading individual metric values; tests that need them can decode the encoded request. Tokio's `ExportMessage` is now exposed only through `rolly_tokio::bench` with `_bench`.

### Fixed
- `Spool::consume` ignores stale and foreign acknowledgments, including after reopening an empty directory. No disk format change.
- Cumulative OTLP histograms omit the optional sum once a series observes a negative value. Counts, buckets and extrema are unchanged.
- The blocking CLI example reports warnings, partial rejections and unconfirmed responses without replaying HTTP 200 batches. A failed upload no longer ends `--loop` early.
- Tokio exporter diagnostics now use structured, redacted `tracing` events under `rolly_tokio::diagnostics` instead of writing directly to stderr. The application subscriber controls the output; Rolly never sends these events through its own OTLP exporter.
- Prevent HTTP transport diagnostics from feeding back into export. Suppress tracing while polling exporter HTTP work and exclude known transport targets from OTLP at every level, including bridged `log` records from detached HTTP tasks.
- Trace ID and span ID generation returns `Option`; if randomness is unavailable, the tracing layer skips the affected spans rather than panicking. Random IDs now come from a per-thread generator seeded once from the operating system instead of a system call per trace ID. A process that forks after creating spans, without `exec`, produces the same IDs in parent and child on the forking thread.
- Tokio exporters reject invalid HTTP(S) endpoints at startup without exposing their URLs. Export timeouts above one hour are rejected rather than risking deadline overflow.
- OTLP logs are exported independently of trace sampling, retaining correlation IDs even when their trace is not exported.
- `init` no longer doubles the slash when a base endpoint ends in `/`.
- Metric exemplars are attached only when the nearest rolly span was sampled. An unsampled span no longer gives metrics an exemplar pointing at a trace that is never exported.
- Two distinct attribute sets whose hashes collide are now kept as separate series in counters, gauges and histograms. Previously the second set's updates were silently dropped. Both sets count against the cardinality limit.
- A histogram sum that overflows to infinity from finite observations is now left out of the OTLP data point instead of being exported as `±Inf`; count, buckets, min and max are still sent.
- The histogram bucket Kani proof now checks the bucket function production uses, including inclusive upper bounds.

### Removed
- `rolly-monoio` is no longer part of the workspace and is not released. Its source is removed from the repository; the 0.16 source remains at the `v0.16.0` tag, and the published 0.16 crate stays on crates.io.

### Fixed
- A panicking metrics upload no longer stops metrics export for the rest of the process.
- Metrics collection recovers from a poisoned lock instead of panicking, including in `TelemetryGuard::drop`.
- Shutdown has a configurable overall deadline (5 seconds by default). At expiry, unfinished live work is discarded and counted; existing spool data stays on disk. Dropping a guard inside Tokio, including a `LocalSet`, schedules a best-effort drain without blocking the runtime. Outside Tokio, `Drop` waits up to the configured deadline.
- Very large metrics or USE intervals (such as `Duration::MAX`) no longer panic.
- Oversized metrics snapshots print a one-time warning with the size and the limit.
- Restarting an exporter over the same registry no longer resets cumulative counters and histograms: their start time no longer moves with the exporter.
- Tokio telemetry sent after the exporter's worker has ended (its runtime shut down without `shutdown()`, or it panicked) is dropped and counted, and payloads still queued are freed and counted, instead of waiting for a worker that is gone.
- The Tokio buffer-full warning is printed by the exporter's worker, so a blocked stderr can no longer stall an application thread that sends telemetry.
- Tokio bounds the number of pending flush and shutdown commands. A `flush()` whose caller stops waiting (for example after a timeout) does not run a drain later.

## [0.16.0] - 2026-04-14

### Changed
- **Breaking:** USE metrics (`process.cpu.utilization`, `process.memory.usage`) now use real `Gauge` instruments instead of `tracing::info!` events — they appear as OTLP metrics, not logs
- `sysconf` return value validated before use — skips USE metrics on failure instead of producing bogus values
- `Gauge::set` rejects non-finite values (NaN, Infinity), matching `Histogram::observe` behavior
- Counter and gauge re-registration warns on conflicting metadata (description, cardinality limit)
- Cross-type metric name conflicts (same name as counter + gauge, etc.) emit a warning via `MetricKind` enum
- `on_record()` replaces existing span attributes by key instead of appending duplicates
- Metric conflict checks moved to slow path only (no unnecessary read locks on fast-path cache hits)
- Final metrics flush drains exporter channel first to avoid backpressure drop on shutdown

### Fixed
- **Breaking:** Histogram bucket selection uses OTel inclusive-upper-bound semantics (`b < value` instead of `b <= value`) — values exactly on a boundary now stay in the lower bucket
- `on_event` respects `event.is_root()` — events with `parent: None` no longer inherit the current span's trace context
- `span.record()` no longer produces duplicate OTLP attributes when updating a field set at span creation
- USE metrics now exported as OTLP metrics even when `export_logs` is disabled
- `sysconf(-1)` no longer silently produces absurd CPU/memory values on Linux
- Tokio: `channel_capacity=0` and `flush_interval=0` now return `StartError::InvalidConfig` instead of panicking
- Monoio: zero `channel_capacity`, `flush_interval`, `use_metrics_interval`, `metrics_flush_interval` clamped to safe defaults with warning
- Histogram re-registration: full boundary comparison (was length-only), plus description and cardinality checks

## [0.15.0] - 2026-04-13

### Added
- OTel semantic span fields: `otel.kind`, `otel.status_code`, `otel.status_message` mapped to OTLP `SpanKind`/`SpanStatus`
- Span events: `tracing::info!()` inside a span now appears in OTLP span timeline (Jaeger, Tempo) in addition to standalone log records
- `dropped_events_count` tracked and encoded (OTLP Span field 12) when events exceed `MAX_SPAN_EVENTS` (128)
- Auto-generated trace IDs for root spans without explicit `trace_id` field (UUID v4 fallback)
- `TelemetryGuard::shutdown()` async method for deterministic drain on both runtimes
- `max_pending_batches` config on monoio `ExporterConfig` (default 32) — bounds memory when collector is slow
- `InFlightGuard` panic safety on monoio worker threads
- Final metrics flush on shutdown — last metrics interval no longer lost
- `scope_name` and `scope_version` configurable via `OtlpLayerConfig` and `LayerConfig`
- `Default` impls for `TelemetryConfig` and `LayerConfig` — enables `..Default::default()` construction
- `Debug` and `Clone` derives on `TelemetryConfig`, `LayerConfig`, `MetricsExportConfig`, `ExporterConfig` (both runtimes)
- `constants::defaults` module with `SERVICE_NAME`, `SERVICE_VERSION`, `ENVIRONMENT`
- `constants::scope` module with `DEFAULT_NAME`, `DEFAULT_VERSION`
- GitHub Actions CI pipeline (check, fmt, clippy, test)
- E2E exemplar propagation test
- Monoio init-time URL validation (warns on malformed URLs)
- PRD v3 documenting current state and path to 1.0

### Changed
- `init_global_once` warns instead of panicking when subscriber already set (both runtimes)
- `build_layer()` scopes `EnvFilter` to fmt_layer only — OTLP export no longer affected by `RUST_LOG`
- **rolly-tokio:** `Exporter::shutdown()` waits for exporter loop to finish (was fire-and-forget)
- **rolly-tokio:** `flush()` retries until all batch buffers are empty (was acking before drained when semaphore full)
- **rolly-tokio:** Exporter loop refactored to `BatchState`/`BatchConfig` (parity with monoio)
- **rolly-monoio:** Exporter uses separate data/control channels — flush/shutdown no longer starve under sustained traffic
- **rolly-monoio:** Exporter loop refactored to `BatchState`/`BatchConfig`
- Metrics registry recovers from lock poisoning instead of cascading panics
- Metrics hash collision detection: `attrs_match()` verifies attribute equality, collisions silently dropped (not merged)
- Counter `u64` input clamped to `i64::MAX` with `saturating_add` (OTLP uses signed int64)
- `record_u64` clamps to `i64::MAX` (was wrapping negative via `as i64`)
- Non-finite histogram boundaries filtered at construction; non-finite observations rejected
- `max_concurrent_exports` clamped to >= 1 (prevents zero-permit deadlock)
- `otel.*` fields work via both `record_str` and `record_debug` paths
- `scope_name` changed from `"pz-o11y"` to `"rolly"` (configurable)
- `eprintln!` prefix `"pz-o11y"` → `"rolly-tokio"` in tokio exporter
- Both exporters extract `try_send()` helper distinguishing channel-full from channel-closed
- `trace_id` no longer duplicated as span attribute (matches OTel SDK behavior)
- Zero-filled `parent_span_id`, `trace_id`, `span_id` omitted from OTLP encoding (absent = empty, not invalid all-zeros)
- Histogram re-registration with different boundaries logs a warning and returns the original
- Event parent resolution uses `event.parent()` first, then `ctx.lookup_current()` (correct explicit-parent handling)
- `debug_assert!` in `encode_message_field_in_place` verifying buffer invariant
- Workspace dependency centralized via `[workspace.dependencies]`
- README rewritten for 0.15.0 — removed stale `rolly::init()` and Tower middleware references

### Fixed
- Tokio flush acking before all batches exported when semaphore full
- Final metrics double-fire in shutdown + Drop (now `take()` in shutdown)
- `flush_and_drain` bounded to 64 iterations to prevent busy-spin
- Hash collision silently merging different attribute sets into one metric
- Standalone log events misattributing trace context (was using current span, not event parent)
- Span event truncation silent (now tracks and encodes `dropped_events_count`)

## [0.14.0] - 2026-04-10

### Changed
- **rolly-monoio:** HTTP transport switched from raw TCP to `ureq` — adds TLS support (rustls)
- **rolly-monoio:** HTTP POSTs now run on spawned OS threads, keeping the monoio event loop responsive
- **rolly-monoio:** `flush()` / `shutdown()` wait for all in-flight POSTs before completing

### Removed
- **rolly-monoio: Breaking:** `StartError` removed — `Exporter::start()` now returns `Self` directly (URL validation happens at POST time via ureq)

## [0.13.0] - 2026-04-10

### Added
- **New crate: `rolly-monoio`** — monoio-based transport for thread-per-core runtimes
  - `MonoioExporter` using crossbeam channels and raw TCP HTTP/1.1 POST
  - `init_global_once()` / `try_init_global()` for monoio runtime context
  - `TelemetryGuard` with best-effort non-blocking drop
  - Adaptive poll loop (10ms active, 100ms idle) to reduce CPU usage at idle
  - 21 tests including e2e roundtrip and backpressure validation

### Changed
- `shutdown()` in rolly-monoio now waits for drain completion (was fire-and-forget)
- `#[non_exhaustive]` added to `BackpressureStrategy`, `StartError`, and `InitError` across all crates — adding variants in future releases is no longer semver-breaking

## [0.12.0] - 2026-04-10

### Added
- **New crate: `rolly-tokio`** — tokio-based transport for rolly observability
  - `TokioExporter` — batching HTTP exporter with retry and concurrency control
  - `ExporterConfig` with `Default` impl (1024 channel, 512 batch, 1s flush, 4 concurrent)
  - `init_global_once()` / `try_init_global()` — one-liner telemetry setup
  - `spawn_metrics_loop()` — background metrics aggregation
  - `TelemetryGuard` — graceful flush/shutdown on drop, safe in async contexts
  - `InitError` / `StartError` — proper error types (no panics in fallible paths)
- `increment_dropped_total()` in rolly core — shared drop counter for all exporter implementations
- `BackpressureStrategy` moved to rolly core (runtime-agnostic)
- `_bench` feature on `rolly-tokio` with bench module re-exporting core + exporter internals

### Changed
- **Breaking:** `rolly` core no longer depends on `tokio`, `reqwest`, or `bytes` — zero runtime dependencies
- **Breaking:** `Exporter::start()` returns `Result<Self, StartError>` instead of panicking
- **Breaking:** `try_init_global()` returns `Result<TelemetryGuard, InitError>` (was `TryInitError`)
- `TelemetryGuard::drop` uses `block_in_place` inside multi-thread runtimes (no more "runtime within runtime" panic)
- Migrated tokio-dependent benchmarks (`hot_path`, `realistic_scenario`, `generate_flamecharts`) to `rolly-tokio`
- Migrated tokio-dependent tests (`backpressure`, `sampling_zero_rate`) to `rolly-tokio`
- E2e tests now use `rolly_tokio::init_global_once()` instead of deprecated `rolly::init()`

### Removed
- **Breaking:** `rolly::init()` — use `rolly_tokio::init_global_once()` or `rolly::build_layer()`
- **Breaking:** `rolly::TelemetryGuard` (core version) — use `rolly_tokio::TelemetryGuard`
- **Breaking:** `rolly::exporter` module — exporter lives in `rolly-tokio` now
- `tokio`, `reqwest`, `bytes` removed from rolly core dependencies
- `metrics_aggregation_loop` removed from core
- `use_metrics::start()` / `poll_loop()` removed from core (use `collect_use_metrics()` + your own scheduler)

## [0.11.0] - 2026-04-10

### Added
- `TelemetrySink` trait — runtime-agnostic transport boundary for OTLP signals
- `NullSink` — no-op sink for stderr-only setups, CLI tools, and tests
- `build_layer()` + `LayerConfig` — composable layer construction without installing a global subscriber
- `collect_and_encode_metrics()` + `MetricsExportConfig` — runtime-agnostic metrics collection and OTLP encoding
- `UseMetricsState` + `collect_use_metrics()` — runtime-agnostic USE metrics polling with explicit state ownership
- Custom `resource_attributes` field on `TelemetryConfig` for user-defined OTLP resource key-value pairs

### Changed
- `OtlpLayer` now holds `Arc<dyn TelemetrySink>` instead of `Exporter` directly
- `OtlpLayerConfig.exporter` renamed to `OtlpLayerConfig.sink` (takes `Arc<dyn TelemetrySink>`)
- `metrics_aggregation_loop` refactored to use `collect_and_encode_metrics()` internally
- `use_metrics` refactored: `poll_loop` now delegates to `poll_once(&mut UseMetricsState)`

### Deprecated
- `init()` — use `build_layer()` for composable setups, or `rolly_tokio::init_global_once()` when available

### Removed
- **Breaking:** Tower middleware (`CfRequestIdLayer`, `PropagationLayer`) — moved to downstream frameworks
- **Breaking:** `tower` feature flag and `tower`, `http`, `pin-project-lite` dependencies

## [0.9.0] - 2026-03-17

### Added
- Configurable `BackpressureStrategy` (drop / block) for the exporter
- Vector-based end-to-end integration tests
- TLA+ formal specifications for exporter and metrics registry
- cargo-fuzz targets for hex, trace, and log encoding
- Proptest strategies for trace, log, and hex encoding
- Kani proof harnesses for the metrics module
- Remaining practical tests for v1.0.0 readiness
- Verification coverage SVG diagram

### Changed
- Consolidated project layout and applied diagram design system
- Replaced plotters dependency with hand-crafted SVG for architecture diagram
- Excluded non-essential files (`.agent-prompts/`, `.claude/`, `docs/prds/`) from crate package

### Fixed
- Tightened Kani proof harness bounds for tractable verification

## [0.5.1] - 2026-03-10

### Changed
- Updated crates.io README

## [0.5.0] - 2026-03-10

### Added
- Histogram instrument with client-side bucketing
- Exemplar support on Counter, Gauge, and Histogram
- Realistic e-commerce benchmark suite
- `Arc<Vec>` zero-copy collect path and SVG baseline charts
- Configurable cardinality limiting for metrics
- Optimized hashing (blake3) for metric label sets
- Allocation scaling benchmark with SVG table visualization
- 8/10/16-attribute counter and histogram comparison benchmarks
- Baseline and diff flamechart generation

### Changed
- **Breaking:** `TelemetryConfig` fields now accept `String` instead of `&'static str`
- Renamed crate from `ro11y` to `rolly`
- Moved benchmark-methodology.md to `docs/`
- Use Criterion as single source of truth for benchmark methodology

## [0.4.0] - 2026-03-08

### Added
- Deterministic head-based trace sampling with configurable `sampling_rate`
- Kani proofs, proptest, and wire-compatibility test infrastructure

## [0.3.0] - 2026-03-07

### Added
- Native OTLP metrics with Counter and Gauge instruments
- Metrics benchmarks for encoding, counter/gauge ops, and collect
- Proto/trace/log encoding benchmarks

### Changed
- **Breaking:** metrics encoding uses hand-rolled protobuf (no `prost` at runtime)

## [0.2.0] - 2026-03-07

### Changed
- **Breaking:** independent trace and log export configuration — separate endpoint URLs for traces and logs

## [0.1.3] - 2026-03-06

### Added
- Shared field/metric constants module
- Tower middleware feature-gated behind `cfg(feature = "tower")`

### Changed
- Renamed `cf_id` to `request_id` and made `hex_encode` public

## [0.1.0] - 2026-03-05

### Added
- Initial release of the rolly observability crate
- Hand-rolled OTLP protobuf encoding for traces and logs over HTTP
- `tracing`-based `OtlpLayer` subscriber
- Async batch exporter with configurable endpoints
- crates.io packaging and metadata

[1.0.0]: https://github.com/vectorian-rs/rolly/compare/v0.16.0...v1.0.0
[0.16.0]: https://github.com/vectorian-rs/rolly/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/vectorian-rs/rolly/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/vectorian-rs/rolly/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/vectorian-rs/rolly/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/vectorian-rs/rolly/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/vectorian-rs/rolly/compare/v0.9.0...v0.11.0
[0.9.0]: https://github.com/vectorian-rs/rolly/compare/v0.5.1...v0.9.0
[0.5.1]: https://github.com/vectorian-rs/rolly/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/vectorian-rs/rolly/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/vectorian-rs/rolly/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/vectorian-rs/rolly/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/vectorian-rs/rolly/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/vectorian-rs/rolly/compare/v0.1.0...v0.1.3
[0.1.0]: https://github.com/vectorian-rs/rolly/releases/tag/v0.1.0
