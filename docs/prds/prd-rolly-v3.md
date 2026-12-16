# rolly — 1.0 scope and release requirements

**Status:** Requirements for [1.0.0](https://github.com/vectorian-rs/rolly/releases/tag/v1.0.0), published December 16, 2026. This document supersedes the [v2 PRD](prd-rolly-v2.md). See the [documentation index](../README.md) for current guidance.
**Workspace version:** [1.0.0](../../CHANGELOG.md).
**License:** MIT.

## Supported scope

Rolly provides runtime-independent metrics, optional `tracing` integration and OTLP/HTTP Protobuf delivery. The workspace ships three crates at a shared version:

| Crate | Responsibility |
|-------|----------------|
| `rolly` | Synchronous, runtime-agnostic core: protobuf encoding, acknowledgment decoding, metrics registry, trace IDs, USE collection, and the disk segment store. No async runtime, logging, tracing or HTTP-client dependency. |
| `rolly-tracing` | Subscriber layer for spans, events, correlated logs and metric exemplar context. |
| `rolly-tokio` | Tokio HTTP exporter, batching and delivery policy, periodic metrics, opt-in disk replay, initialization helpers, and lifecycle guards. Re-exports application-facing core APIs and, by default, the tracing layer. |

`rolly-monoio` is no longer in the repository; its 0.16 source remains at the `v0.16.0` tag. It is outside workspace builds, tests, dependency checks, and releases. Its existing crates.io publication remains available. Restoring it requires separate implementation and CI work; it does not block 1.0.

Runtime independence is a core boundary, not a promise to ship multiple runtime adapters. Applications own middleware and request instrumentation. Rolly must provide the framework-independent propagation primitives.

### Distributed tracing — required for 1.0

The [implementation plan and acceptance tests](../trace-context-1.0.md) gate release on remote parent extraction, outbound context injection, W3C Trace Context, distributed sampling context and a connected distributed trace tree. A shared trace ID alone does not meet these requirements.

## Architecture and ownership

```text
Application owns tracing subscriber and shutdown
  ├─ rolly_tracing::build_layer() + application/framework layers
  │    └─ Arc<dyn TelemetrySink>
  │         └─ rolly_tokio::TokioExporter → OTLP HTTP collector
  ├─ rolly::MetricsRegistry → collection/encoding → transport
  └─ optional USE polling and disk buffering
```

The public `TelemetrySink` contract is synchronous and must not block producers. It provides signal submission, not a runtime or lifecycle API. `NullSink` supports core-only/no-runtime use. Custom transports can implement the trait without adding runtime dependencies to the core.

Applications can call `rolly_tokio::init(config).await` to probe endpoints, start export and install a global subscriber. An existing subscriber results in `InitError::SubscriberAlreadySet`, not a no-op guard. Libraries and frameworks should compose layers instead.

Use explicit async `shutdown()` for deterministic draining of pending export attempts while the runtime is alive. Guard `Drop` is best effort, not an acknowledgment or durability guarantee.

## Metrics

- Counters, gauges, and explicit-boundary histograms aggregate in a synchronous registry. Histogram upper bounds are inclusive. After a negative observation, that cumulative series omits its OTLP sum.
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

This is bounded outage buffering, not lossless delivery: retention evicts old data, writes are not fsynced, disk failures can disable the spool, and uncertain delivery/restarts can duplicate batches. Use one directory per exporter process. Symlinks/reparse points are refused; Unix ownership and permissions are checked. See the [operating guide](../../README.md#tokio-disk-buffer-opt-in) for permissions, container setup, drop accounting, and recovery details.

## Verification and dependencies

Keep generated OpenTelemetry/prost messages as test references, not runtime encoding dependencies. Keep runtime feature selection narrow; dependency additions should justify their cost. The core's runtime independence does not mean it has no filesystem or platform-specific dependencies.

Verification combines wire-compatibility and acknowledgment-parser tests, property tests, fuzz targets, Kani harnesses, and TLA+ models. These have different scopes: model checking proves bounded properties of a model, not end-to-end delivery guarantees for the current exporter. See [`rolly/verification`](../../rolly/verification/README.md) for proof/model commands and limitations.

CI checks the workspace, formatting, Clippy, tests, wire compatibility, a collector round trip, Windows spool behavior, and dependency policy. Fuzzing and formal-model tooling are separate verification activities, not all continuously run by workspace CI. The Rust baseline is **1.99.1** for the workspace minimum, development toolchain, and CI. The companion [toolchain update (#58)](https://github.com/vectorian-rs/rolly/pull/58) pins that version; do not lower the baseline to the earlier 1.89 spool requirement.

## Original release requirements

The following list records the plan, not a pending publication. The three crates were published and tagged; deployment-specific staging verification is still outstanding.

[#65](https://github.com/vectorian-rs/rolly/issues/65) tracks release verification; [#1](https://github.com/vectorian-rs/rolly/issues/1) tracks broader readiness.

1. Audit and stabilize the supported public API, defaults, errors, lifecycle, and delivery contract.
2. Verify the final changes on supported platforms and the minimum Rust version, including overload, acknowledgment parsing, shutdown, spool recovery, and downstream Tokio integration.
3. Finalize migration notes for breaking changes since 0.16 and keep examples aligned with the actual API.
4. Set the shared version and both exact internal pins to 1.0.0. [Verify the three archives and clean consumers](../verification-gaps.md#release-packages), then complete the [staging outage and rolling restart](../verification-gaps.md#staging-outage-and-rolling-restart--open-release-gate-65).
5. After release approval, publish in order: `rolly` → `rolly-tracing` → `rolly-tokio`. Verify registry consumption before tagging.

Do not publish the parked monoio crate in this release. Adding a blocking producer strategy, restoring monoio, adding gRPC, and restoring Tower middleware are not 1.0 requirements. Span links remain outside the current 1.0 scope. Internal source-layout work must preserve public import paths and stay separate from behavior changes.
