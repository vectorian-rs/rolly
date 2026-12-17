# Source layout

- `rolly/src/` owns configuration, metrics, OTLP encoders and disk storage. `spool/fs.rs` handles filesystem safety; `spool.rs` owns retention and replay.
- `rolly-tracing/src/subscriber.rs` composes layers. `otlp_layer.rs` tracks spans and events; `otlp_layer/fields.rs` translates their fields, and `otlp_layer/trace_context.rs` resolves IDs and sampling. `stderr.rs` owns JSON span field updates.
- `rolly-tokio/src/init.rs` installs the subscriber, `guard.rs` coordinates shutdown, and `metrics_export.rs` schedules collection. `exporter.rs` defines the handle, configuration and startup errors. See `exporter/shared.rs` for admission state, `exporter/worker.rs` for scheduling and drain barriers, `exporter/worker/replay.rs` for replay policy, and `delivery.rs` for HTTP outcomes.

`rolly-tokio/src/exporter/startup.rs` validates configuration, checks endpoints and starts the worker. `exporter/tests.rs` groups private suites under `exporter/tests/`, including admission checks in `exporter/tests/buffering.rs`. Run them with `cargo test -p rolly-tokio --lib -- exporter::tests::`.

The worker schedules jobs in `exporter/worker.rs`. `exporter/worker/upload.rs` owns live uploads and the handoff to disk; `exporter/worker/diagnostics.rs` handles drop warnings, rate limiting and recovery reports. Replay decisions stay in `exporter/worker/replay.rs`.

Tokio latency and fairness measurements live in `rolly-tokio/benches/producer_admission.rs`. External collector configs live in `rolly-tokio/tests/fixtures/`.

## Core encoding and tests

- `rolly/src/otlp_common.rs` owns OTLP attribute values, resource encoding and instrumentation scope encoding. `otlp_trace.rs`, `otlp_log.rs` and `otlp_metrics.rs` encode their respective signals; `envelope.rs` wraps and merges requests.
- `rolly/src/metrics/test_*.rs` groups unit tests by behavior: registration, instrument updates, cardinality, series identity and exemplars. Run them with `cargo test -p rolly --lib metrics::`.
- `rolly/tests/wire_compat/` is one integration target with trace, log and metric suites. Run the independent prost decoder checks with `cargo test -p rolly --features _bench --test wire_compat`.
- For Kani harnesses and property-test source paths and commands, see the [verification guide](../rolly/verification/README.md).

## Conventions

Start at `src/feature.rs`; put its private submodules in `src/feature/`. Unit tests that need private access live in `feature/tests.rs` or in focused `feature/test_*.rs` files. Keep crate-level `tests/` for public-API and integration coverage, and timing workloads in `benches/`. Avoid `mod.rs` under `src/`.

Keep `lib.rs` focused on crate docs, declarations, explicit re-exports and small public contracts. Split implementation by responsibility rather than line count.
