# Verification gaps and optional release checks

Follow-up to [readiness #65](https://github.com/vectorian-rs/rolly/issues/65). Passing ordinary workspace CI is not evidence that the benchmark, optional Vector test, or all formal tools have run. Check the dedicated Exporter Models workflow separately for the current TLC profiles; Kani, fuzzing, and registry-model checking remain separate activities. These checks do not replace the remaining release checklist.

## Unsorted-attribute allocation failure: open

Tracked separately in [#72](https://github.com/vectorian-rs/rolly/issues/72). From the workspace root:

```sh
cargo bench -p rolly --features _bench --bench allocation_scaling
```

On `631c4e8`, Rust 1.99.1 (`58cf8f9c3`), Darwin arm64, the optimized `_bench` run reports **1 allocation and 96 bytes per operation** for each warmed-up rolly counter, gauge, and histogram scenario at N = 100, 1,000, and 10,000. All three zero-allocation assertions fail. The inputs are ordered `method, status, region`; the collision-safe attribute comparison copies and sorts unsorted inputs even when the series already exists. This is not first-insert allocation, and stable allocations/op does not mean zero allocations.

The run subsequently exits 101 on a separate SVG output-path panic: Cargo runs the bench relative to `rolly/`, but the renderer writes `docs/illustration/allocation-scaling.svg` as if it were at the workspace root. The earlier allocation failures remain valid. Track both problems in #72; do not hide them by sorting only the benchmark inputs, relaxing the assertions, or regenerating the historical SVG as if the check passed. A blanket zero-allocation hot-path claim is not supported.

## Vector: optional three-signal smoke check

The regular CI collector round trip uses the OpenTelemetry Collector, not this Compose service. If Vector is used as release evidence, run it explicitly from the workspace root with a clean output set. Docker must be able to bind-mount this checkout (including when Docker runs in a VM). Port 4318 must be free.

```sh
# Stop before cleaning: deleting open sink files can hide new events.
docker compose -f docker-compose.e2e.yaml down
mkdir -p target/vector-output
rm -f target/vector-output/{traces,logs,metrics}.json

docker compose -f docker-compose.e2e.yaml config --quiet
docker compose -f docker-compose.e2e.yaml up -d
# Wait for Vector's HTTP server on :4318; inspect startup errors if needed.
docker compose -f docker-compose.e2e.yaml logs vector
cargo test -p rolly-tokio --features _bench --release --test vector_e2e -- --ignored --nocapture

docker image inspect timberio/vector:latest-alpine --format '{{json .RepoDigests}}'
docker compose -f docker-compose.e2e.yaml down -v
```

The config mount is `rolly/tests/vector-e2e.yaml`; both Compose and the test use the workspace-root `target/vector-output/`. The test rejects nonempty files from previous runs rather than unlinking files that Vector may already have open. Repeat the stop/clean/start sequence before rerunning.

Record the source commit, toolchain, image digest (the Compose tag floats), test exit status, and startup logs with release evidence. A successful run checks decoded traces, logs, and metrics; it does **not** establish bounded overload, drop accounting, outage/restart replay, soak stability, or a shutdown deadline. Those remain separate checks.

## Exporter TLA+ models: current protocols, bounded abstractions

The historical channel model has been replaced. [`exporter.tla`](../rolly/verification/specs/exporter.tla) now models charged-byte buffering, largest-signal/FIFO eviction, reservations, the separate snapshot slot, and flush/shutdown barriers. [`spool_replay.tla`](../rolly/verification/specs/spool_replay.tla) models segment retention, per-signal replay, merge splitting, verdict-specific consume/backoff, disk disable, and restart recovery—including duplicate delivery.

The two models are checked separately, not as a proved composition or Rust refinement. Eight finite profiles check their safety and conditional liveness properties; mutation and reachable-behavior checks test the checks themselves. They do not prove filesystem safety, exact drop counters, end-to-end delivery, or an overall shutdown deadline. Keep implementation tests and release checks for those paths. See the [source mapping and limitations](../rolly/verification/specs/exporter-model.md) and [repeatable verification commands](../rolly/verification/README.md).
