# Should we bind labels, and which series should we stripe?

Follow-up to [the lookup controls](counter-factors.md): rather than bypassing
the registry in a diagnostic, this draft implements a real, cloneable bound
handle. Dynamic and bound updates target the **same cumulative OTLP point**.

![Counter recording throughput vs retained heap on skewed traffic, and the effect of cell alignment](binding-paths.svg)

**Decision:** bind stable labels once. For many workers on one known hot route,
give that route padded stripes; use compact atomics and ordinary label lookup
for dynamic, less popular routes. Keep the existing default counter unchanged.
This is a choice for a profiled hot path, not a general rule for every service.

## 1. Is binding enough?

Aggregate **M adds/s** to a *single* route, with an active collector and no
exemplars. The ordinary counter uses today's one mutex per instrument; the
bound mutex is one lock per series. "Bind" means once before timing.

| Writers | Ordinary add | Stripes, lookup each add | Bound mutex | Bound atomic | Bound 8 stripes | Rebind striped row on each add |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 23.5 | 17.5 | 109.9 | 226.9 | 197.1 | 16.2 |
| 8 | 10.3 | 126.2 | 50.6 | 5.6 | 1,471.5 | 8.9 |
| 16 | 11.7 | 90.2 | 53.6 | 5.3 | 835.8 | 6.7 |

Binding removes the lookup penalty even for one writer. With eight writers
it doesn't eliminate sharing of a single storage word: the shared atomic is
*slower* than the bound mutex. The 1,471.5 figure is eight tight producer loops
on one already-bound row, **not application requests/s**. A handle only pays
off when retained; rebinding on each call looks up the row and clones its Arc.

## 2. Must we pay for stripes on every series?

Eight writers, 256 warmed routes, with 80% of adds on one route. Use pairs
with the same number of bound handles to isolate the storage change.

| Binding / storage | M adds/s | Snapshot + encode p50 (µs) | Retained KiB |
|---|---:|---:|---:|
| Ordinary, none bound | 8.7 | 57.9 | 75.7 |
| Only hot bound; all striped | 222.9 | 184.8 | 342.4 |
| **Only hot bound and striped; tail atomic** | **187.3** | **173.4** | **87.4** |
| All bound; all striped | 624.9 | 167.1 | 346.4 |
| All bound; only hot striped | 328.3 | 172.3 | 91.4 |

One cached hot handle retained about **12 KiB more than the ordinary instrument**
and delivered ~21× its counter-loop throughput. Compared to striping all
routes *with only the hot handle retained*, selective striping kept ~84% of
the rate for ~26% of the heap. Binding all routes gave higher throughput but
requires stable identities for all of them. Uniform traffic changes the
decision: binding all 256 compact atomics did 105.2 M/s vs 336.1 for all
bound and striped; binding only route 0 in the selective policy did 50.8.
The collector's p50 did not shrink in proportion to retained heap.

## 3. Could smaller cells or more cells do better?

Separate builds of the real handle. Hold the source, compiler, traffic and
cell count fixed when comparing padding. The M1 Max reports 128-byte cache lines.

| Cells × alignment | 1 writer, hot M/s | 8 writers, hot M/s | 16 writers, hot M/s | Heap, all 256 bound + striped |
|---|---:|---:|---:|---:|
| 8 × 8 B | 198.1 | 24.3 | 11.2 | 106.4 KiB |
| 8 × 64 B | 199.0 | 819.7 | 428.3 | 218.4 KiB |
| 8 × 128 B | 198.8 | 1,490.5 | 803.4 | 346.4 KiB |
| 16 × 128 B | 199.1 | 1,480.3 | 1,569.7 | 602.4 KiB |

At eight writers each can use a distinct cell, yet packing them drops throughput
~61× compared with padded cells. That's consistent with false sharing; no cache
misses were measured. With 16 writers, 16 padded cells largely eliminate the
penalty of two writers sharing a cell. On this host **avoid allocating stripes
to cold rows rather than packing the hot cells closer together**. Don't
extrapolate optimal alignment or width to another CPU.

## 4. Limits: sample capture and observing latency

For eight writers on one bound striped row, the synthetic trace context source
yielded **1,471 / 144 / 8.3 M adds/s** at 0% / 1% / 100% exemplar capture. At
100% the bound mutex and compact atomic measured 11.3 and 11.7 M/s. Sampled
updates publish a value and its pending exemplar together under a per-row lock;
timestamps and context capture also cost work. The probe doesn't attribute the
whole loss to the lock. Keep exemplar semantics rather than advertising
unsampled throughput to applications sampling every request.

**Latency observer check.** Do not interpret the sampled add p99 in the CSV
as the p99 of *all* calls. For eight writers the sum of all call durations is
bounded by eight times the elapsed wall time. In the first shared-atomic run,
5.59M adds/s put the all-call mean at **at most 1.43 µs**, so an all-call p99
above about **143 µs** is impossible. The timed subset reported **409 µs**.
This bound was violated in four of its five runs. Exact totals still passed.

We changed only the timing policy in a separate 60-process control
(`bee4fe6`): no per-add clocks, time one in 256, or time every add but retain
the same random one in 256. At eight writers the bound shared atomic did
**6.35 / 5.29 / 2.70 M/s** respectively; its measured p99 was **278 µs**
with sparse clocks vs **31 µs** under uniform timing. Timing every call also
changes the workload, so neither is a correction for unobserved latency. The
throughput ranking survived without per-add clocks: **11.1M** ordinary,
**52.5M** bound mutex, **6.35M** bound atomic, **1,645M** bound striped.
Use aggregate throughput and retained heap for the decision here, not a
claim of nanosecond application p99.

## Using the experimental API

Enable `rolly/experimental-striped-counter` on this branch. Register *before*
any other code registers the name, and bind the chosen hot labels before the
first dynamic add to those labels.

```rust
use rolly::{metrics::RowStorage, InstrumentOptions, MetricsRegistry};
let registry = MetricsRegistry::new();
let requests = registry.bindable_counter("requests_total", "",
    InstrumentOptions::default().with_max_cardinality(256), RowStorage::Atomic);
let checkout = requests.bind_with_storage(&[("route", "/checkout")], RowStorage::Striped)?;
checkout.add(1);
requests.add(1, &[("route", "/contact")]);
# Ok::<(), rolly::metrics::BindError>(())
```

Binding a new label set admits a zero point and consumes a cardinality slot.
`bind` selects the instrument default. Rebinding canonical-equivalent labels
shares their value and first-admitted storage; there is no silent migration.
Dropping all handles does not reset a registered series. An ordinary counter
or a full instrument rejects unsupported/new bindings explicitly. A bound
update captures the caller's exemplar context, not the binder's.

## Reproduce

From the repository root; run drivers sequentially, not alongside builds:

```sh
cargo test --locked -p rolly --features experimental-striped-counter --test striped_counter
python3 docs/benchmarks/run_binding_paths.py > docs/benchmarks/binding-paths.csv
cargo bench --locked -p rolly --features experimental-striped-counter --bench binding_heap > docs/benchmarks/binding-heap.csv
python3 docs/benchmarks/run_binding_layout.py --rev 24bd9c4
python3 docs/benchmarks/run_binding_observer.py > docs/benchmarks/binding-observer.csv
python3 docs/benchmarks/render_binding_paths.py
```

[Policy timing CSV](binding-paths.csv) · [retained heap](binding-heap.csv) ·
[layout timing](binding-layout.csv) · [layout heap](binding-layout-heap.csv) ·
[observer control](binding-observer.csv).

- Apple M1 Max (8 performance + 2 efficiency cores), macOS 15.7.7 arm64,
  rustc 1.99.1, release profile, AC power, no pinning/frequency control.
  Historical policy run: `b5d75e7`; layout source: `24bd9c4`.
- 400 policy observations: five independently shuffled blocks of 80 conditions,
  one fresh process per condition. Pre-admit one or 256 two-label series.
  Each OS writer exercises its seeded trace with zero deltas, then all start
  behind a common barrier and run to a shared 500 ms deadline. Count work
  until the last writer stops. Traces repeat shuffled cycles: one ID, 1,020
  hot + 255 other IDs, or all 256 in equal proportion. No timed string creation.
  The skewed tail is uniform, not a fitted production distribution.
- Time a random add per 256 and collect + OTLP encode between 10 ms waits;
  no HTTP, network export or allocator tracking in these runs. Validate *every*
  label set and exact cumulative value against each writer's completed cycles
  and tail after exit. All reported summaries are medians of run statistics,
  not confidence intervals. The timer affects very cheap writes.
- StatsAlloc heap measurements are separate processes from timing; include
  registry, warmed rows, map buckets and the actual retained handles. Exclude
  route-generator inputs, allocator fragmentation, previously initialized TLS,
  in-flight snapshots and thread stacks. These are not RSS or peak memory.
- 120 separate width/alignment runs: the driver patches only the aligned cell
  declaration in a disposable local clone and uses the existing benchmark
  width override. No alignment switch ships in the application library.
