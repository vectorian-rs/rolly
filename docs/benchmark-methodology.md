# Benchmark methodology

Benchmarks measure a specific build and workload, not a universal advantage over another telemetry library. Committed results are historical snapshots; rerun before making current performance claims.

## Targets and ownership

Run commands below from the workspace root.

| Location | Measures |
|----------|----------|
| `rolly/benches/proto_encoding.rs`, `otlp_encoding.rs`, `metrics_encoding.rs` | Core wire encoding |
| `rolly/benches/comparison_otel.rs` | [Matched SDK comparison](benchmarks/otel-comparison.md) for counters, gauges and histograms; [fixed key order](benchmarks/fixed-attributes.md) |
| `rolly/benches/counter_storage_options.rs` | [Bound counter storage under contention](benchmarks/counter-storage-options.md): mutex vs shared atomic vs per-writer slots, not end-to-end recording |
| `rolly/benches/counter_distribution.rs`, `counter_distribution_heap.rs` | [Hot vs mixed vs uniform requests](benchmarks/counter-distribution.md): real counter, label-hash sharding and writer stripes, with periodic collection and encoding |
| `rolly/benches/allocation_scaling.rs` | Allocation behavior as workload size changes |
| `rolly/benches/binding_paths.rs`, `binding_heap.rs` | [Bound counter storage, selective striping, cell layout and timer bias](benchmarks/binding-paths.md) |
| `rolly-tracing/benches/trace_context.rs` | [Span lifecycle, W3C codec and forwarding](#trace-context) |
| `rolly-tracing/benches/scaling.rs` | [Spool, resource and span scaling: elapsed time and allocations](benchmarks/quadratic-followups.md) |
| `rolly-tokio/benches/hot_path.rs` | Tracing/export submission overhead |
| `rolly-tokio/benches/exporter_throughput.rs` | Test-channel submission and in-memory batch concatenation (not HTTP throughput) |
| `rolly-tokio/benches/producer_admission.rs` | Production byte-queue admission with the worker parked: sampled p99 and producer speed ratio, with and without eviction |
| `rolly/benches/mutex_contention.rs` | Shared instrument, same vs distinct two-label series per writer, with and without periodic collect-and-encode |
| `rolly-tokio/benches/production_path.rs` | Application-thread cost and delivered bytes on loopback; `full_global` does not export metric snapshots or write JSON stderr |
| `rolly-tokio/benches/realistic_scenario.rs` | Mixed application operations, attribute dimensions, and sustained load |
| `rolly-tokio/benches/generate_flamecharts.rs` | Profiling and comparison-image generation (macOS `sample`) |

Earlier striped-counter [loopback HTTP](benchmarks/striped-http.md) and [lookup/retry controls](benchmarks/counter-factors.md) are historical; their reports pin worktrees for reproducing the measurements without keeping diagnostic code in the library.

The `_bench` feature exposes internals for measurement. It is not a supported application API.

The [warmed, unsorted allocation check](verification-gaps.md#unsorted-attribute-allocation-regression-check) passed on the integrated candidate. It checks existing small attribute sets, not first inserts or arbitrary widths. SVG generation is optional; the historical chart is not release evidence.

```sh
# Core recording comparison and allocation scaling
cargo bench --locked -p rolly --features _bench --bench comparison_otel
cargo bench -p rolly --features _bench --bench allocation_scaling

# Multi-producer contention and admission (default features, optimized)
cargo bench --locked -p rolly --bench mutex_contention
cargo bench --locked -p rolly-tokio --bench producer_admission

# Tokio application workload and submission overhead
cargo bench -p rolly-tokio --features _bench --bench realistic_scenario
cargo bench -p rolly-tokio --features _bench --bench hot_path

# Optional benchmark-name filter
cargo bench -p rolly-tokio --features _bench --bench realistic_scenario -- ecommerce_
```

Use explicit packages and benchmark targets rather than the old root-level `benches/` commands. Inspect each benchmark's setup before interpreting the result: an in-memory sink isolates CPU overhead, while a live exporter includes scheduling, backpressure, and transport effects.

For a measured example and the limits of the results, see the [shared-instrument and producer-admission comparison](benchmarks/producer-contention.md).

## Trace context

```sh
cargo test --locked -p rolly-tracing --test span_allocations
cargo bench --locked -p rolly-tracing --bench trace_context
cargo bench --locked -p rolly-tokio --bench production_path
```

Use the first command for deterministic allocation limits, not timings. The second
reports median ns/op across seven warmed loops in one process. It varies 10,000
prebuilt header pairs, exercises no state, 25 and 500 bytes of state, normalization
and duplicate rejection, and passes borrowed headers to a callback without copying
them into a carrier. Local root/child spans enter and close against a null sink.
Forwarding extracts a parent, opens server and client spans, and injects from the
client. Incoming sampling alternates, overriding a zero local rate. No network is
involved. The third command checks ordinary local request instrumentation with the
real exporter and a loopback receiver. None measures client-visible service latency.

For comparisons, use separate build directories and alternate revisions across
fresh processes. Compare matched runs, not just the fastest sample. The local
fast paths require no configuration. Use `inject` rather than `traceparent()`
when a carrier accepts borrowed values, and pass `None` for unneeded vendor state.
Carrier copies and state repeated on exported spans still cost bytes.

## Reproducible runs

Record the following alongside new baselines:

- Commit, workspace/crate version, `Cargo.lock`, Rust version, target, profile, and feature flags.
- CPU, OS, power mode, background load, and relevant runtime/worker configuration.
- Workload: operations, traffic weights, attribute count, distinct series count, histogram boundaries, exemplar/subscriber state, and registry ownership.
- Export conditions: sink/collector, batching, memory limits, concurrency, deadline, and whether disk buffering is enabled.

Warm up before measuring. Separate existing-series recording from first-insert allocation and collection/encoding. Compare equivalent work: prepare SDK attributes outside the timed loop when rolly inputs are prepared outside it too. App-owned registries now disable exemplars by default; comparisons must state whether exemplar capture is active on either side.

Criterion writes estimates and confidence intervals under `target/criterion/`. Preserve the uncertainty, not just a rounded ratio. Run timing separately from allocation tracking, whose instrumentation changes the cost being measured. Allocation counts are not RSS, and bytes allocated per second are not resident memory.

For sustained-load and resource-budget claims, also measure queue/drop counters, pending/in-flight data, collection latency, and steady-state memory. Producer latency alone does not show successful delivery. Verify overload and outage/replay behavior separately; a fast drop path is not exporter throughput.

## Committed artifacts

- [`benchmarks/benchmark_results.toml`](benchmarks/benchmark_results.toml) stores recorded core/SDK comparisons. Its generation timestamp is not evidence that the measurements apply to the current source.
- `benchmarks/flamechart_*.svg` and `comparison_table.svg` visualize that profiling snapshot.
- `rolly/benches/baseline.toml` stores a historical mixed-workload baseline with metadata, operation weights, and a CPU budget; `illustration/performance.svg` visualizes it.
- `illustration/allocation-scaling.svg` is another recorded snapshot, not a CI assertion.

Do not change old measurements or their version labels just to match the current workspace version. Commit fresh raw results and their visualizations together, with provenance and an explanation of changed workloads or tooling.

### Profiling and renderer limitations

`generate_flamecharts` uses macOS `sample`; it is not a portable CI benchmark. It reads Criterion results and writes relative `docs/benchmarks/` paths. Check the working directory and inputs before generating artifacts.

The legacy renderer at `rolly/tools/render_baseline.rs` still expects `benches/baseline.toml` and `docs/illustration/performance.svg` relative to the same working directory. After the workspace split those paths no longer coexist: running it from the workspace root cannot find its input, and running it from `rolly/` targets the wrong output directory. Registering `-p rolly` does not fix those file paths. Until the tool is made workspace-aware, use a scratch directory with that layout and copy reviewed outputs back; do not present `cargo run --example render_baseline` as a working root-level regeneration command.

## Interpreting budgets

For operation latency `mean_ns` and traffic weight `w`:

```text
weighted_avg_us = sum(mean_ns / 1000 * w)
cpu_percent_of_one_core = weighted_avg_us * target_ops_per_sec / 1_000_000 * 100
```

Weights must sum to one. This is a CPU-cost estimate, not a throughput or tail-latency guarantee. A mixed-workload benchmark, contention tests, and process-level memory measurements are still needed to validate a service budget. Differences from historical results can reflect hashing, collision checks, exemplar policy, transport policy, compiler changes, or benchmark setup—not just regressions in the recording path.
