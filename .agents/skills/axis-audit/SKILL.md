---
name: axis-audit
description: Audit Rolly's code organization and architectural boundaries with code traces, dependency evidence, and a tested-combination matrix. Use for architecture reviews, release readiness, or evaluating a change to metrics, tracing, wire encoding, delivery, storage, or application ownership.
license: MIT
---

# Rolly architecture axis audit

Map ownership before proposing changes. Trace actual behavior and prove separations where possible. Distinguish deliberate integration from responsibility that has leaked across a boundary. This is an audit, not a refactor.

## Target and output

- Use the user's arguments to scope the audit to a crate, subsystem, PR, or revision. By default, audit the whole repository at remote `main`. Record the exact SHA and whether it was freshly fetched. Inspect the requested tree independently of any dirty or stale checkout; do not switch or reset the user's branch.
- Write `docs/audits/YYYY-MM-DD-axis-audit.md` in the working tree, using the audit date. For a read-only request, return the report without writing it. Paths below are relative to the repository root.
- Start with `docs/source-layout-plan.md`, workspace manifests, and crate roots. Treat this map and the docs as hypotheses to verify. Do not edit implementation by default. If fixes are explicitly requested, make only the narrow changes justified by findings, with focused tests. Do not mix file moves with behavior changes.

## Ownership map to test

| Axis | Expected owner | Boundary to verify |
| --- | --- | --- |
| Metric recording and aggregation | `rolly/src/metrics/`: instruments, series identity, cardinality, aggregation, snapshots | No Tokio, HTTP, or subscriber dependency. The exemplar context hook is intentional; recording does not own export cadence. Storage strategies preserve documented aggregation semantics, not necessarily instantaneous snapshot equality under concurrent writes. |
| Span capture and propagation | `rolly-tracing`: subscriber callbacks, context lookup, sampling inheritance, and log correlation. `rolly/src/trace/context.rs`: W3C codec | The codec does not own the carrier or peer trust. Representation choices do not change parent edges or sampling decisions. Unsampled spans still carry context and can correlate logs; span events and exported log records have different gates. |
| OTLP wire contract | `rolly/src/proto.rs`, `otlp.rs` and `otlp/`, `envelope.rs`, `ack.rs` | Encoders, merging, and acknowledgment parsing do not own HTTP retries, admission, or durable consume decisions. Check wire semantics with an independent decoder, not just self-round-trips. |
| Admission, scheduling, and HTTP delivery | `rolly-tokio/src/buffer.rs`, `exporter/{shared,worker}.rs`, `delivery.rs` | Producers do not wait for HTTP or disk. Admission, acknowledgment, and drain are distinct outcomes. Retry, flush, and shutdown policy do not leak into encoders or subscribers. |
| Durable storage and replay | `rolly/src/spool.rs` and `spool/`: records, retention, recovery, consume identity. Tokio `spooler.rs` and `exporter/worker/replay.rs`: async coordination and replay policy | Storage does not own HTTP verdicts or backoff. A stale chunk cannot consume a new record. Replay may duplicate or lose data under the documented conditions. The async drain budget does not bound process exit or imply durability. |
| Library and application ownership | `TelemetrySink`, `rolly_tracing::build_layer`, `rolly_tokio::init`, and runnable examples | Callers own carrier trust, credentials, readiness policy, and process lifetime. Document intentional global state and environment reads instead of assuming they are absent. Keep `rolly::__private`, `_bench`, and default-off experimental APIs outside the stable extension contract. |

## Procedure

1. **Map the actual owners.** Identify each axis's inputs, outputs, policy, boundary symbols, feature gates, and sanctioned cross-axis calls. Check shared code and re-exports for dependencies that leak upstream. Use `cargo tree -e normal` to distinguish shipping dependencies from test and benchmark dependencies; examine core, composed tracing, default Tokio, and transport-only Tokio separately.
2. **Trace key paths with real symbols and files.** Verify the current call graph rather than assuming these landmarks are direct calls:
   - **Metrics:** `Counter::add` or `Histogram::observe` → series lookup/admission → aggregation → `collect_and_encode_registry` → periodic/final snapshot → delivery. Trace the core-only path without a runtime or subscriber first.
   - **Distributed traces:** `TraceContext::extract` → `with_remote_parent` → `resolve_context` → child span and correlated log → `current_trace_context().inject(...)` for each outbound attempt. Separately trace span close through OTLP encoding and submission. Follow sampled and unsampled parents and the filtered-ancestor path.
   - **Delivery and recovery:** `TelemetrySink` → exporter admission → worker dispatch → HTTP outcome and `ack::parse` → retry, drop, or spool → replay → `Spool::consume`. Also trace a cumulative metrics snapshot and explain why it does not follow the same spool path.
   - **Lifecycle:** startup checks → global `init` versus caller-owned composition → flush → `TelemetryGuard::shutdown` → runtime teardown. Separate startup, upload, async drain, and actual process-exit budgets.
3. **Prove separations and contracts.** Search production modules for environment reads, globals, blocking operations, `cfg` gates, and `__private` imports and explain the ownership of each relevant hit. Inspect `.github/workflows/` and use focused `cargo check`/`cargo test` runs. Start with `rolly/tests/wire_compat`, `rolly/tests/w3c_interop.rs`, `rolly-tracing/tests/distributed_trace.rs`, and `rolly-tokio/tests/collector_roundtrip.rs` where relevant. Check whether each test uses a stub, a real Collector, or the real deployment volume. Record commands actually run and gaps; a source search is not behavioral evidence, a compiled fuzz target is not a campaign, and a bounded model is not a proof of the Rust implementation.
4. **Build a compatibility matrix.** For combinations relevant to the target, mark **implemented**, **built**, **tested**, and **qualified** as separate evidence levels. Include the revision, command or CI job, platform, feature flags, and observed scope. Mark **not applicable** and **not tested** separately. Consider:
   - Core-only / composed tracing / default Tokio / transport-only Tokio.
   - Local or remote parent × sampled or unsampled × vendor state absent or present.
   - Live export or disk replay × healthy, rejected, or unavailable receiver; include partial or unconfirmed acknowledgments where relevant.
   - Ordinary or experimental metrics × concurrent recording and collection.
   - Linux, macOS, and Windows for the storage and lifecycle behavior each actually exercises.
5. **Write evidence-backed findings.** For each finding give severity, paths and symbols, the violated contract, a concrete failure or change scenario, the evidence and its limits, and the smallest recommendation. Include the actual ownership map, traced paths, compatibility matrix, the contracts as implemented, and an incremental roadmap. Separate blockers from follow-ups and note what should stay unchanged.

## Decision standard

An axis is sound when it can be exercised independently, dependencies point in the intended direction, and a change inside it preserves the documented behavior of adjacent axes. Independence does not mean every mode is identical: a sampled-out span can still propagate and correlate logs, live and replay delivery have different guarantees, and cumulative snapshots intentionally bypass the spool. Establish that each difference is owned, documented, and tested rather than flattening the contracts into one.
