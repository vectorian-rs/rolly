# Source layout

- `rolly/src/` owns configuration, metrics, OTLP encoders and disk storage. `spool/fs.rs` handles filesystem safety; `spool.rs` owns retention and replay.
- `rolly-tracing/src/subscriber.rs` composes layers. `otlp_layer.rs` tracks spans and events; `otlp_layer/fields.rs` translates their fields.
- `rolly-tokio/src/init.rs` installs the subscriber, `guard.rs` coordinates shutdown, and `metrics_export.rs` schedules collection. `exporter.rs` defines the handle, configuration and startup errors. See `exporter/shared.rs` for admission state, `exporter/worker.rs` for scheduling and replay, and `delivery.rs` for HTTP outcomes.

## Conventions

Start at `src/feature.rs`; put its private submodules in `src/feature/`. Unit tests that need private access live in `feature/tests.rs` or in focused `feature/test_*.rs` files. Keep crate-level `tests/` for public-API and integration coverage, and timing workloads in `benches/`. Avoid `mod.rs` under `src/`.

Keep `lib.rs` focused on crate docs, declarations, explicit re-exports and small public contracts. Split implementation by responsibility rather than line count.
