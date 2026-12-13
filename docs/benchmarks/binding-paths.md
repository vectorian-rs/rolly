# Which counter series should we bind and stripe?

**Measured implementation: `47016a5` (includes main `7bc0796`).** Five randomized blocks on an Apple M1 Max. Each run uses the registry’s recording path, with cumulative collection and OTLP encoding in another thread. This is aggregate **counter adds/s**, not request throughput or exporter delivery. The earlier [loopback HTTP fixture](striped-http.md) did not demonstrate a request speedup; it was not rerun here.

![Aggregate counter throughput and retained heap at eight writers on an 80%-hot route, and cell alignment on one bound route](binding-paths.svg)

## One known hot route among 256

Eight writers, 80% of adds to one warmed two-label series, 20% spread evenly across 255 others. No exemplars. The ordinary baseline uses the same feature-enabled binary. Timing and heap use the same policy but separate processes. “Bound” means a retained handle, not a bind per request.

| Binding / storage | M adds/s | Collect + encode p50 (µs) | Retained KiB |
|---|---:|---:|---:|
| Ordinary; no handles | 8.9 | 58.5 | 75.7 |
| Only hot bound; all striped | 252.4 | 229.2 | 334.9 |
| Only hot bound and striped; tail atomic | 190.0 | 230.7 | 79.9 |
| All bound; all striped | 652.0 | 202.5 | 338.8 |
| All bound; only hot striped | 323.1 | 222.8 | 83.8 |

Binding and striping **only the hot series**, with ordinary attribute lookup into compact atomics for the tail, retained **4.2 KiB more** than the ordinary instrument and recorded **21.3×** its rate in this loop. The five selective runs ranged from 178.7 to 196.1 M adds/s. Compare the two “only hot bound” rows to isolate tail storage at fixed handle count; compare them with the “all bound” rows to see the cost of tail lookup. Collection is not free: its median went from 58.5 µs ordinary to 230.7 µs selective.

**Integration check after #88 and #89:** at `aeefdc2` (includes main `1da1e29`), the same eight-writer, 80%-hot fixture measured **7.37M adds/s ordinary vs 155.32M adds/s selective**. The cached handle was faster in all six pairs. These are medians from a separate session, not a before/after comparison of the merge. [Raw pairs](binding-integration.csv). To repeat, build with `cargo build --release --locked -p rolly --bench binding_paths --features experimental-striped-counter,_bench`; run the binary as `binding_paths MODE skew 8 0 SEED` with seeds 600–605 and modes `ordinary` and `select-hot`, alternating which goes first. Heap was not remeasured in this check.

Changing the distribution changes the trade: with eight writers and **uniform** traffic, only binding and striping route 0 gave 47.4 M/s, against 109.1 M/s with all compact atomics bound and 308.7 M/s with all striped rows bound.

The [previous binding report](https://github.com/vectorian-rs/rolly/blob/12448da8c90227c3c2a095d2a6b961f8bfd4f026/docs/benchmarks/binding-paths.md) measured **187.3 M/s and 87.4 KiB** for the selective case on the *older directory*. Do not use that heap or timing for the revised admission, bucket layout and counter representation. The difference between sessions is not an isolated measurement of any one change.

## One hot series: lookup and storage are separate costs

No exemplars; same collector. All rates in M adds/s. The ordinary counter locks the instrument; a bound mutex locks only its series. The shared atomic has one word, while the striped handle uses eight padded cells.

| Writers | Ordinary | Stripes, lookup each add | Bound mutex | Bound atomic | Bound striped | Rebind striped each add |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 23.7 | 17.1 | 109.9 | 223.1 | 199.1 | 16.2 |
| 8 | 10.7 | 131.5 | 51.3 | 5.3 | 1,515.5 | 9.9 |
| 16 | 11.4 | 91.2 | 54.6 | 4.6 | 839.7 | 6.9 |

Binding once removes repeated attribute normalization and directory lookup. It does not remove contention on a shared word. Rebinding every time also clones a row handle. Measure the path that the proposed instrumentation would actually call.

## Can we pack the cells instead?

Same source except for the indicated compile-time width and alignment in disposable builds. Hot bound row, no exemplars. Final column includes all handles and 256 striped series, not just value storage.

| Cells × alignment | 1 writer, M/s | 8 writers, M/s | 16 writers, M/s | Retained KiB |
|---|---:|---:|---:|---:|
| 8 × 8 B | 198.4 | 24.1 | 10.8 | 98.8 |
| 8 × 64 B | 198.3 | 772.9 | 258.9 | 210.8 |
| 8 × 128 B | 198.8 | 1,517.7 | 812.9 | 338.8 |
| 16 × 128 B | 199.8 | 1,482.3 | 1,601.8 | 594.8 |

At eight writers and eight cells, 128-byte alignment gave 63.0× the throughput of packed cells on this CPU (128-byte cache lines). This is consistent with false sharing, not a direct measurement of cache misses. Choosing fewer *striped series* avoids the same heap cost without packing the hot cells. Do not prescribe this alignment for other targets from this run.

## Exemplars and the latency observer

Eight writers updating one bound striped row recorded **1,515.5 / 147.1 / 8.3 M/s** with a synthetic trace context source at **0% / 1% / 100%** capture. A sampled add publishes its delta and pending exemplar together; timestamps and context capture also cost work. A contended try-lock that dropped the exemplar would measure a different contract.

Observer control, eight writers on one hot series, exemplars off. Rates in M adds/s:

| Mode | No per-add clocks | Time 1 in 256 | Time all, retain 1 in 256 |
|---|---:|---:|---:|
| Ordinary | 10.9 | 10.2 | 5.0 |
| Bound mutex | 52.0 | 50.1 | 6.4 |
| Bound atomic | 6.1 | 5.3 | 2.6 |
| Bound striped | 1,650.9 | 1,525.9 | 152.6 |

The shared atomic’s measured p99 was 218.5 µs with sparse clocks and 54.0 µs with every call timed. Neither is an unbiased service-latency measurement. For example, one policy run completed 5.32 M adds/s with eight writers. Summed call durations cannot exceed eight times elapsed wall time: mean ≤ about 1.50 µs, hence all-call p99 ≤ about 151 µs. Its timed subset reported 206.5 µs. Use rate and retained heap here; use end-to-end instrumentation for request latency.

## How to use the opt-in

**Experimental:** the feature and its binding APIs may change in a minor release. See the [stability policy](../migration-1.0.md).

**Enable the API, then opt in one instrument.** Add `features = ["experimental-striped-counter"]` to your existing `rolly` dependency, keeping its version or Git source. For a crate that inherits `rolly` from its workspace:

```toml
[dependencies]
rolly = { workspace = true, features = ["experimental-striped-counter"] }
```

Enabling the feature alone does not switch any existing counter to stripes. Use the same registry your exporter collects from:

```rust
use rolly::{metrics::{BindError, RowStorage}, InstrumentOptions, MetricsRegistry};

fn main() -> Result<(), BindError> {
    // At startup: compact storage for ordinary routes; stripes only for checkout.
    let registry = MetricsRegistry::new();
    let requests = registry.bindable_counter("requests_total", "Completed requests",
        InstrumentOptions::default().with_max_cardinality(256), RowStorage::Atomic);
    let checkout = requests.bind_with_storage(&[("route", "/checkout")], RowStorage::Striped)?;

    // In request handlers: share checkout (or clone it once per worker).
    checkout.add(1);
    requests.add(1, &[("route", "/contact")]); // dynamic labels, no handle needed
    Ok(())
}
```

- **Order matters.** Register `requests_total` as bindable before any code registers it as an ordinary counter. Bind checkout before its first dynamic add: the first admission picks storage, and a later bind does not convert an existing atomic row into stripes. Do not bind per request; that repeats the lookup you meant to remove.
- **No new metric identity.** A bound add and a dynamic add with the same labels increment the same point. Binding a new series admits a zero point and consumes one slot of the same instrument-wide cardinality limit. Dropping a handle does not reset the series.
- **Same export semantics.** Collection sums the cells without resetting them. A read during writes is not simultaneous across all cells; after writers stop the total is exact up to saturation. Exemplars use the recording worker’s context, not the context at bind time. Frequent exemplar capture can substantially reduce the recording gain.

**Recommendation:** leave ordinary counters unchanged. Try a retained, padded handle if a profile shows stable labels shared by many writers on the critical path. Decide whether to deploy from service traffic, hardware, sampling, cardinality churn and collector budget—not this counter-loop rate. There is no multi-writer SDK comparison here.

## Reproduce

From the repository root at `47016a5`, on AC power, run sequentially without concurrent builds. Use a disposable worktree if preserving the checked-in results:

```sh
git worktree add --detach ../rolly-binding-run 47016a5
cd ../rolly-binding-run
export PYTHONDONTWRITEBYTECODE=1
unset ROLLY_BINDING_TIMER
cargo test --locked -p rolly --features experimental-striped-counter --test striped_counter
cargo bench --locked -p rolly --features experimental-striped-counter --bench binding_heap > docs/benchmarks/binding-heap.csv
python3 docs/benchmarks/run_binding_paths.py > docs/benchmarks/binding-paths.csv
python3 docs/benchmarks/run_binding_layout.py --rev 47016a5
python3 docs/benchmarks/run_binding_paths.py --observer > docs/benchmarks/binding-observer.csv
python3 docs/benchmarks/render_binding_paths.py
```

[Policy timing CSV](binding-paths.csv) · [retained heap](binding-heap.csv) · [layout timing](binding-layout.csv) · [layout heap](binding-layout-heap.csv) · [observer control](binding-observer.csv).

- Apple M1 Max, 8 performance + 2 efficiency cores, 32 GiB, macOS 15.7.7 arm64, rustc 1.99.1, release profile, no affinity or frequency control.
- 400 policy observations: five separately shuffled blocks of 80, one fresh process per condition. Pre-admit one or 256 two-label series. Each OS writer exercises its seeded trace with zero deltas, starts at a common barrier and records through a shared 500 ms deadline. Count work until the last writer stops. Traces repeat shuffled cycles: one ID, 1,020 hot + 255 other IDs, or all 256 equally. No timed string creation.
- Time a random add per 256 in the policy run. A separate reader collects and OTLP-encodes between 10 ms waits. After each run verify every series and the exact sum of completed writes. Report medians of five run statistics, not confidence intervals.
- 120 layout and 60 observer timing trials use the same fixture. Layout changes only stripe count and cell alignment in a temporary local clone. No width override, pinned bucket or retry probe is exposed by the library.
- StatsAlloc heap measurements include registry, warmed rows, map buckets and actual retained handles. They exclude route-generator inputs, allocator fragmentation, previously initialized TLS, in-flight snapshots and thread stacks. They are neither RSS nor peak memory.
