# Verification gaps and optional release checks

Follow-up to [readiness #65](https://github.com/vectorian-rs/rolly/issues/65). Passing ordinary workspace CI is not evidence that the benchmark, optional Vector test, or all formal tools have run. Check the dedicated Exporter Models workflow separately for the current TLC profiles; the registry model runs there too. Kani and fuzzing remain separate activities. These checks do not replace the remaining release checklist.

## Unsorted-attribute allocation regression check

Tracked separately in [#72](https://github.com/vectorian-rs/rolly/issues/72). From the workspace root:

```sh
cargo bench -p rolly --features _bench --bench allocation_scaling
```

On `631c4e8`, Rust 1.99.1 (`58cf8f9c3`), Darwin arm64, the optimized `_bench` run reports **1 allocation and 96 bytes per operation** for each warmed-up rolly counter, gauge, and histogram scenario at N = 100, 1,000, and 10,000. All three zero-allocation assertions fail. The inputs are ordered `method, status, region`; the collision-safe attribute comparison copies and sorts unsorted inputs even when the series already exists. This is not first-insert allocation, and stable allocations/op does not mean zero allocations.

The integrated release candidate instead records **zero allocations and zero bytes** for all nine warmed cases with the original unsorted inputs. First insertions still allocate; the small-attribute fast path is bounded to 16 attributes. SVG output is opt-in (`ROLLY_BENCH_SVG=/absolute/path/to/output.svg`), so the check runs independently of Cargo’s working directory and preserves the historical chart.

## Release packages

[1.0.0](https://github.com/vectorian-rs/rolly/releases/tag/v1.0.0) was published from [`54897ed`](https://github.com/vectorian-rs/rolly/commit/54897edc01ac20b8fa7dff0df997097e06046006). All three downloaded archives matched the verified checksums, and five consumers passed against crates.io. The instructions below are for reproducing checks or preparing a future release, not republishing 1.0.0.

Run from a clean checkout with mise, Bun 1.3.10+, Rust and the workspace dependencies cached. These tasks do not publish or tag:

```sh
mise run release:check
mise run release:package
mise run release:verify
mise run release:qualify  # requires a local Docker daemon (Linux or macOS)
```

The tasks read the workspace version, write archives to `target/package/`, and record checksums and verification state under `target/release-evidence/<commit>/`. Save a copy of the evidence before cleaning `target`. Verification checks archive provenance and runs five offline consumers outside the workspace: core metrics, bound counter, composed W3C subscriber, transport-only Tokio and managed Tokio. Repeat all four tasks if the commit changes.

`release:qualify` runs focused Rust tests for retention, buffering, replay and shutdown. It starts a disposable Collector on random loopback ports, runs the CLI against both a healthy Collector and a local HTTP 503 stub, then starts fresh CLI processes to replay twice into the Collector. Each scenario must yield exactly three distinct jobs, six spans, three correlated logs and three completed jobs in the decoded metrics. See `target/qualification/<timestamp>-<id>/report.md` and the adjacent logs. Runs on modified checkouts are marked as such. This independent local check does not authorize publication or replace the staging gate below.

Only after staging qualification and explicit release approval, review the printed `vVERSION@SHA` and use it for the two **separate, irreversible operations** below. These require `gh`, Git push access and crates.io credentials (`cargo login --registry crates-io` for publishing). Both require clean `main` matching the remote and successful GitHub push workflows.

```sh
# Substitute the exact approved version and full SHA printed above.
ROLLY_PUBLISH='vVERSION@SHA' mise run release:publish
# Wait for all three crates to appear on crates.io before tagging.
ROLLY_TAG='vVERSION@SHA' mise run release:tag
```

Publication proceeds in order: `rolly`, `rolly-tracing`, `rolly-tokio`. If interrupted, wait for the index to update and rerun the publish task; it skips only matching, non-yanked versions. Tagging checks registry hashes and reruns the five consumers without path patches before creating and pushing the annotated tag. It does not create GitHub release notes. If the tag push fails, inspect the local tag before retrying the push; never overwrite a release tag.

For manual package diagnosis, package only the three shipping crates. Workspace-wide packaging includes unpublished examples with path-only dependencies; `--no-verify` does not fix that.

```sh
cargo check --locked --manifest-path rolly/verification/fuzz/Cargo.toml --bins
cargo package --locked -p rolly -p rolly-tracing -p rolly-tokio
shasum -a 256 target/package/rolly*-[0-9]*.crate
```

Record the commit, toolchain and hashes. Extract those exact archives into a clean directory outside the workspace. In fresh consumer manifests use the extracted directories as path dependencies and patch crates.io's `rolly` and `rolly-tracing` to those same paths. Verify the resolved versions and sources with `cargo tree`. Run a core metrics encode, a composed subscriber, Tokio setup/shutdown, and a transport-only consumer without the default tracing feature. Repeat if archive contents change. This tests the packages, not publication or registry availability.

## Staging outage and rolling restart — open release gate (#65)

This deployment check remains outstanding for 1.0.0. Publication and local qualification do not establish production durability.

Run on the actual staging volume using the candidate artifact, production-like limits and the deployment's termination grace period. Agree the traffic mix, outage duration, latency/RSS budgets and acceptable loss with the service owner before starting. Record the commit/image, storage class and mount, replica count, traffic rate, disk/queue limits and grace period. Use a unique request marker and spool directory per replica; never share a live spool between writers.

1. Establish healthy delivery under representative load. Record application p99, RSS, spool bytes, queue/in-flight bytes and per-process drop counters as time series.
2. Interrupt **only the staging collector** under an approved test window. Keep traffic running; observe buffer eviction, disk growth and drops against the agreed limits.
3. Roll replicas with the real termination signal. Measure from the termination signal to actual process exit against the grace period, not just how long `shutdown().await` takes. Runtime teardown can wait on running blocking disk work. Record forced kills and retain the volume across restart. Checked startup requires a healthy collector: record readiness/retry behavior while it is still down, rather than bypassing probes.
4. Restore the collector. Keep sending traffic; verify marked pre-restart data reappears, fresh data flows, disk usage drains and RSS stabilizes. Distinguish replay duplicates from loss; collect counter deltas per process before aggregating.
5. Attach the plots, observed maxima, shutdown times, remaining backlog and pass/fail decision to [#65](https://github.com/vectorian-rs/rolly/issues/65). Local benchmarks and Collector CI do not close this gate.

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

The config mount is `rolly-tokio/tests/fixtures/vector-e2e.yaml`; both Compose and the test use the workspace-root `target/vector-output/`. The test rejects nonempty files from previous runs rather than unlinking files that Vector may already have open. Repeat the stop/clean/start sequence before rerunning.

Record the source commit, toolchain, image digest (the Compose tag floats), test exit status, and startup logs with release evidence. A successful run checks decoded traces, logs, and metrics; it does **not** establish bounded overload, drop accounting, outage/restart replay, soak stability, or a shutdown deadline. Those remain separate checks.

## Exporter TLA+ models: current protocols, bounded abstractions

The historical channel model has been replaced. [`exporter.tla`](../rolly/verification/specs/exporter.tla) now models charged-byte buffering, largest-signal/FIFO eviction, reservations, the separate snapshot slot, and flush/shutdown barriers. [`spool_replay.tla`](../rolly/verification/specs/spool_replay.tla) models segment retention, per-signal replay, merge splitting, verdict-specific consume/backoff, disk disable, and restart recovery—including duplicate delivery.

The two models are checked separately, not as a proved composition or Rust refinement. Nine finite exporter and replay profiles check their safety and conditional liveness properties; mutation and reachable-behavior checks test the checks themselves. They do not prove filesystem safety, exact drop counters, end-to-end delivery, or an overall shutdown deadline. Keep implementation tests and release checks for those paths. See the [source mapping and limitations](../rolly/verification/specs/exporter-model.md) and [repeatable verification commands](../rolly/verification/README.md).
