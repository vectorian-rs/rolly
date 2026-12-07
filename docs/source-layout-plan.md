# Source layout refactor plan

Make rolly easier to navigate for contributors and coding agents. Keep the existing crate boundaries and Rust module convention; split files by responsibility, not by line count. This document proposes changes, not completed moves. The disk-spool stack ([#51](https://github.com/vectorian-rs/rolly/pull/51)) has landed; test extraction is tracked in [#56](https://github.com/vectorian-rs/rolly/pull/56).

## Conventions

- Start at `src/feature.rs`. Put private submodules in `src/feature/` and unit tests that need private access in `src/feature/tests.rs`. Use the same rule for nested modules. Don’t introduce `mod.rs` under `src/` or a `tests/` directory per feature just to mirror the source tree.
- Keep crate-level `tests/` for public-API and integration coverage. Leave existing integration-test helpers in place.
- Keep `lib.rs` focused on crate docs, module declarations, public re-exports, and small public contracts. Move substantial implementation to named modules without changing public paths.

## Implementation order

1. **Extract inline tests.** Move unit tests from `rolly/src/otlp_layer.rs` and `rolly/src/metrics.rs` to `otlp_layer/tests.rs` and `metrics/tests.rs`. Keep `#[cfg(kani)]` proofs separate and unchanged. Add `mod_module_files = "warn"` under `[lints.clippy]` in both active crates to enforce the existing source-module convention.
2. **Separate Tokio initialization and disk filesystem policy.** Keep these as independent changes:
   - Move guard lifecycle and subscriber initialization from `rolly-tokio/src/lib.rs` into `guard.rs` and `init.rs`; give periodic metrics scheduling a named module rather than moving it wholesale into initialization. Keep crate-root public paths, including `rolly_tokio::TelemetryGuard`, unchanged through explicit re-exports.
   - Move directory setup, ownership and permission checks, no-follow handling, and locking from `rolly/src/spool.rs` into `rolly/src/spool/fs.rs`. Keep segment recovery, replay, and retention policy in `spool.rs`; preserve `rolly::spool` and its public types.
3. **Extract the Tokio exporter worker.** Move the background loop, `Worker`, and `Uploader` to `rolly-tokio/src/exporter/worker.rs`, leaving the handle and configuration in `exporter.rs`. Keep `ack`, `buffer`, and `spooler` in place unless a separate change demonstrates a clearer dependency boundary.

Defer regrouping OTLP encoders: it is mostly a rename and does not address the largest files. No crate moves, dependency changes, or behavior changes are part of this plan.

## Acceptance checks

Use small, reviewable commits and keep code moves separate from behavior fixes. Preserve public imports, feature flags, and existing tests. Run formatting, all-target/all-feature Clippy, and the workspace tests (including `_bench` wire coverage). For the spool move, require Linux and Windows spool checks, including Windows junction coverage.
