# rolly — Current State and Path to 1.0

**Status:** Active direction; supersedes the release scope in the [v2 PRD](prd-rolly-v2.md).
**Workspace version:** 0.16.0, with further changes under Unreleased in the [changelog](../../CHANGELOG.md).
**License:** MIT.

## Supported scope

rolly is lightweight Rust observability built on `tracing`, with hand-written OTLP protobuf over HTTP. The workspace ships two crates at a shared version:

| Crate | Responsibility |
|-------|----------------|
| `rolly` | Synchronous, runtime-agnostic core: protobuf encoding, tracing layer, metrics registry, trace IDs, USE collection, and the disk segment store. No async runtime or HTTP-client dependency. |
| `rolly-tokio` | Tokio HTTP exporter, batching and delivery policy, periodic metrics, opt-in disk replay, initialization helpers, and lifecycle guards. Re-exports the core API. |

`rolly-monoio` is no longer in the repository; its 0.16 source remains at the `v0.16.0` tag. It is outside workspace builds, tests, dependency checks, and releases. Its existing crates.io publication remains available. Restoring it requires separate implementation and CI work; it does not block 1.0.

Runtime independence is a core boundary, not a promise to ship multiple runtime adapters. Framework middleware, request instrumentation, and trace-context propagation belong to applications/frameworks, not this workspace.

## Architecture and ownership

```text
Application owns tracing subscriber and shutdown
  ├─ rolly::build_layer() + application/framework layers
  │    └─ Arc<dyn TelemetrySink>
  │         └─ rolly_tokio::TokioExporter → OTLP HTTP collector
  ├─ rolly::MetricsRegistry → collection/encoding → transport
  └─ optional USE polling and disk buffering
```

The public `TelemetrySink` contract is synchronous and must not block producers. It provides signal submission, not a runtime or lifecycle API. `NullSink` supports core-only/no-runtime use. Custom transports can implement the trait without adding runtime dependencies to the core.

Applications can use Tokio global-init helpers for convenience. Libraries and frameworks should expose/compose layers rather than install a global subscriber. `init_global_once` tolerates an already-installed subscriber by returning a no-op guard with a warning; it does not attach an OTLP layer to the existing subscriber.

Use explicit async `shutdown()` for deterministic draining of pending export attempts while the runtime is alive. Guard `Drop` is best effort, not an acknowledgment or durability guarantee.

## Metrics

- Counters, gauges, and explicit-boundary histograms aggregate in a synchronous registry. Histogram upper bounds are inclusive.
- Units are instrument metadata. Values and bucket boundaries are not converted.
- Cumulative start timestamps belong to the registry; restarting export does not reset them.
- The global registry can capture exemplars from active sampled rolly spans. App-owned registries disable capture by default; `MetricsRegistry::with_exemplars()` opts in.
- `rolly_tokio::start_metrics` exports an app-owned registry independently of the tracing subscriber. Its default interval is 60 seconds.
- Linux USE polling records CPU utilization and memory usage as registry-backed gauges, not metric-shaped log events. Scheduling belongs to the runtime/application.

## Tokio delivery contract

The [README](../../README.md#tokio-export-limits-and-delivery) is the detailed configuration and operating guide. The design constraints are:

- Non-blocking producers and byte-bounded buffering, including live uploads. Under pressure, queued payloads are evicted and counted. `ExporterLimits::max_buffered_bytes` replaces the removed `ExporterConfig::channel_capacity`.
- Periodic cumulative metrics retain an in-flight snapshot and the newest pending snapshot rather than accumulating stale snapshots.
- Uploads have an overall deadline. Retries are restricted to selected transient failures, with jittered backoff and bounded `Retry-After` handling. Redirects are disabled.
- An HTTP 200 must be interpreted as an OTLP acknowledgment. Partial rejection, collector warnings, and malformed/truncated/oversized acknowledgments are not treated as ordinary full success or blindly retried.
- Diagnostics must not expose endpoint credentials or collector-provided text.

### Optional disk buffering

`ExporterLimits::disk` enables a size- and age-bounded spool. Signals are tracked independently; unavailable endpoints are probed by replay, and stored batches are replayed oldest first. Replay adapts merged request sizes when necessary. Cumulative metrics snapshots are not spooled, and the standalone metrics exporter ignores `disk`.

This is bounded outage buffering, not lossless delivery: retention evicts old data, writes are not fsynced, disk failures can disable the spool, and uncertain delivery/restarts can duplicate batches. Delivery is at-least-once at best. Use one directory per exporter process. Symlinks/reparse points are refused; Unix ownership and permissions are checked. See the [operating guide](../../README.md#tokio-disk-buffer-opt-in) for permissions, container setup, drop accounting, and recovery details.

## Verification and dependencies

Keep generated OpenTelemetry/prost messages as test references, not runtime encoding dependencies. Keep runtime feature selection narrow; dependency additions should justify their cost. The core's runtime independence does not mean it has no filesystem or platform-specific dependencies.

Verification combines wire-compatibility and acknowledgment-parser tests, property tests, fuzz targets, Kani harnesses, and TLA+ models. These have different scopes: model checking proves bounded properties of a model, not end-to-end delivery guarantees for the current exporter. See [`rolly/verification`](../../rolly/verification/README.md) for proof/model commands and limitations.

CI checks the workspace, formatting, Clippy, tests, wire compatibility, a collector round trip, Windows spool behavior, and dependency policy. Fuzzing and formal-model tooling are separate verification activities, not all continuously run by workspace CI. The Rust baseline is **1.99.1** for the workspace minimum, development toolchain, and CI. The companion [toolchain update (#58)](https://github.com/vectorian-rs/rolly/pull/58) pins that version; do not lower the baseline to the earlier 1.89 spool requirement.

## Path to 1.0

[#43](https://github.com/vectorian-rs/rolly/issues/43) is the release checklist; [#1](https://github.com/vectorian-rs/rolly/issues/1) tracks broader readiness. Do not equate implemented functionality with a completed release gate.

1. Audit and stabilize the supported public API, defaults, errors, lifecycle, and delivery contract.
2. Verify the final changes on supported platforms and the minimum Rust version, including overload, acknowledgment parsing, shutdown, spool recovery, and downstream Tokio integration.
3. Finalize migration notes for breaking changes since 0.16 and keep examples aligned with the actual API.
4. Set the shared version and exact internal dependency to 1.0.0, verify packages, publish `rolly` first and `rolly-tokio` second, then verify clean downstream consumption.

Do not publish the parked monoio crate in this release. Adding a blocking producer strategy, restoring monoio, adding gRPC, and restoring Tower middleware are not 1.0 requirements. Span links remain outside the current 1.0 scope. Internal source-layout work must preserve public import paths and stay separate from behavior changes.
