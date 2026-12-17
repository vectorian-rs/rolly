# Source layout

- `rolly/src/` owns configuration, metrics, OTLP encoders and disk storage. `spool/fs.rs` handles filesystem safety; `spool.rs` owns retention and replay.
- `rolly-tracing/src/subscriber.rs` composes layers. `otlp.rs` tracks spans and events; `otlp/fields.rs` translates their fields, and `otlp/trace_context.rs` resolves IDs and sampling. The layer suites live in `otlp/tests/`. `stderr.rs` owns JSON span field updates.
- `rolly-tokio/src/init.rs` installs the subscriber, `guard.rs` coordinates shutdown, and `metrics_export.rs` schedules collection. `exporter.rs` defines the handle, configuration and startup errors. See `exporter/shared.rs` for admission state, `exporter/worker.rs` for scheduling and drain barriers, `exporter/worker/replay.rs` for replay policy, and `delivery.rs` for HTTP outcomes.

`rolly-tokio/src/exporter/startup.rs` validates configuration, checks endpoints and starts the worker. `exporter/tests.rs` groups private suites under `exporter/tests/`, including admission checks in `exporter/tests/buffering.rs`. Run them with `cargo test -p rolly-tokio --lib -- exporter::tests::`.

The worker schedules jobs in `exporter/worker.rs`. `exporter/worker/upload.rs` owns live uploads and the handoff to disk; `exporter/worker/diagnostics.rs` handles drop warnings, rate limiting and recovery reports. Replay decisions stay in `exporter/worker/replay.rs`.

Tokio latency and fairness measurements live in `rolly-tokio/benches/producer_admission.rs`. External collector configs live in `rolly-tokio/tests/fixtures/`.

`rolly-tokio/src/delivery.rs` coordinates attempts under one upload deadline. `delivery/http.rs` builds requests, compresses payloads and reads acknowledgments. `delivery/outcome.rs` classifies results and documents the live versus replay decisions; `delivery/retry.rs` handles backoff and `Retry-After`.

## Core encoding and tests

- `rolly/src/otlp.rs` declares the wire encoders. `otlp/common.rs` encodes attribute values, resources and scopes. `otlp/trace.rs`, `otlp/log.rs` and `otlp/metrics.rs` encode individual signals. `envelope.rs` wraps and merges requests.
- `trace.rs` groups W3C propagation (`trace/context.rs`) and ID generation, parsing and sampling (`trace/id.rs`). These are separate from trace wire encoding.
- `metrics/export.rs` collects registry snapshots and passes them to the OTLP metrics encoder. Scheduling stays in `rolly-tokio`.
- `metrics/tests.rs` and `spool/tests.rs` group private suites under `metrics/tests/` and `spool/tests/`. Run them with `cargo test -p rolly --lib -- metrics::tests:: spool::tests::`.
- `rolly/tests/integration.rs` exercises crate-root APIs as an external caller. Other integration targets retain their own feature gates and test processes.
- `rolly/tests/wire_compat/` is one integration target with trace, log and metric suites. Run the independent prost decoder checks with `cargo test -p rolly --features _bench --test wire_compat`.
- For Kani harnesses and property-test source paths and commands, see the [verification guide](../rolly/verification/README.md).

## Conventions

Start at `src/feature.rs`; put its private submodules in `src/feature/`. In the core crate, put private unit tests in `feature/tests.rs`. For larger suites, declare focused submodules there and place them in `feature/tests/`. Keep crate-level `tests/` for public-API and integration coverage, and timing workloads in `benches/`. Avoid `mod.rs` under `src/`.

Keep `lib.rs` focused on crate docs, declarations, explicit re-exports and small public contracts. Split implementation by responsibility rather than line count.
