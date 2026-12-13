# Hash labels or stripe writers?

Yes: if eight cells contribute to the **same cumulative series**, the total is
a **report-time read**. Suppose two threads add 40 and 60 requests for the
same route. With writer stripes the collector reads `[40, 60, 0, …]` and
exports **one** point with value 100. It never resets the cells. With label
shards both threads hash to the same shard and update one value of 100; no
cross-shard sum is needed. Different routes remain separate in both designs.

![Aggregate writes, sampled add p99, collect-and-encode p50 at 1/4/8 writers, and warmed heap by cardinality](counter-distribution.svg)

## Eight writers: what changes?

Medians of four rounds. Rates are aggregate **M updates/s**, latency is the
sampled **p99 of one counter add**, and collection is **p50 wall time for a
snapshot plus OTLP encoding** (no transport). Each triple is in the order
**current mutex / 8 label shards / 8 writer stripes**.

| Traffic | M updates/s ↑ | Add p99, µs ↓ | Collect + encode, µs ↓ |
|---|---:|---:|---:|
| One route | 8.6 / 8.2 / 178.6 | 36.85 / 36.13 / 0.17 | 9.2 / 8.0 / 6.3 |
| 80% one route, 20% over 255 others | 7.5 / 6.4 / 139.6 | 39.50 / 37.50 / 0.25 | 38.5 / 40.6 / 111.1 |
| Uniform over 256 routes | 6.0 / 7.1 / 133.5 | 42.67 / 18.65 / 0.21 | 44.0 / 75.7 / 110.9 |

- **Hash the labels when the load is spread out.** On uniform traffic at four
  writers, sharding delivered 18.4 vs 7.8 M/s for the current counter. At eight
  it still reduced p99, but throughput was only 7.1 vs 6.0 M/s. It did not
  improve throughput with one dominant route. On one writer it also costs
  something: 16.9 vs 20.8 M/s for uniform traffic.
- **Stripe the writers to split writes to one route.** All variants still hash
  and check labels on each add. The striped prototype has a frozen, lock-free-to-read
  directory, so comparing only against the mutex would conflate two changes.
  The fourth, unplotted control uses **the same directory and one padded
  saturating atomic** per series. On one hot route with eight writers it did
  4.1 M/s vs 178.6 with eight cells. On uniform traffic it already did 62.0
  M/s vs 133.5: the directory matters too. These are counter-loop numbers,
  **not** requests/s.
- **Moving work to collection isn't free.** At 256 routes, requested live heap
  after warming was **77.1 / 53.6 / 308.5 KiB**. Eight padded cells reserve
  1,024 bytes per series for values alone, even for rarely updated routes.
  On the skewed workload collection took about 2.9× as long with stripes as
  with today's counter. Do not infer heap savings for a production sharded
  registry: the prototypes omit registry metadata, collision spill storage
  and exemplars.

## Reproduce

From the repository root, using the workspace lockfile:

```sh
cargo bench --locked -p rolly --features _bench --bench counter_distribution > docs/benchmarks/counter-distribution.csv
cargo bench --locked -p rolly --features _bench --bench counter_distribution_heap > docs/benchmarks/counter-distribution-heap.csv
python3 docs/benchmarks/render_counter_distribution.py
```

[Timing CSV: all 144 runs including the one-cell control](counter-distribution.csv)
· [Retained heap CSV](counter-distribution-heap.csv)
· [Full-size chart](counter-distribution.svg).
Harness revision `526c816` (Rolly 0.16.0); rustc 1.99.1, aarch64-apple-darwin,
optimized bench profile, Apple M1 Max (32 GiB), macOS 15.7.7, AC power.
No CPU pinning; OS scheduling, power mode and background load uncontrolled.
These short local runs are not confidence intervals or CI timing thresholds.

### What the harness actually compares

- **Current:** the shipping app-owned registry, `Counter::add` and registry
  snapshot. **Labels:** production attribute normalization, hash and equality
  helpers, eight padded mutex/map pairs, `hash(labels) % 8` locks exactly one;
  this fixture puts 31–33 of the 256 routes on each shard. **Stripes/control:**
  the same label helpers with a prepopulated immutable map and eight/one
  128-byte padded cells per series. `writer_id % N` is a stable stripe hint,
  not a CPU affinity assumption. The atomic update saturates and permits
  writers to share a stripe. Writers 0–7 have distinct hints in the eight-cell
  timed runs: best case for stripe assignment. No bound handles or direct
  integer route indexing inside any store's `add`.
- Precreate one or 256 distinct sorted `route,status` label pairs and exercise
  the paths before starting the timer. Each writer replays a seeded shuffled
  trace (same seed across candidates). In the skewed trace, 1,020 of 1,275
  updates hit one route; the rest visit every other route once. Four rotated
  implementation orders per (distribution, writer count). Each writer runs
  for 650 ms with the clock checked every 256 adds; aggregate throughput uses
  first writer start to last finish. Pool one randomly positioned sample per
  batch across writers to calculate each round's p99. Timer overhead is not
  subtracted; sub-microsecond readings are quantized on this machine.
- A separate reader sleeps 10 ms **between** snapshots (48–56 collections per
  round here). Every path emits the same logical snapshot shape through
  Rolly's OTLP encoder. Collection time excludes validation, payload disposal
  and transport. Check per-series identity and monotonicity on every snapshot;
  replay each writer's completed cycles and tail outside the timed interval to
  verify the **exact final value for every route** after all writers exit.
  Relaxed loads of different stripes need not describe the same instant.
- Memory is measured in a **separate binary** using the system allocator with
  `stats_alloc`. Count net requested heap bytes to construct and warm the
  store, including owned labels, maps and cells; exclude input fixtures, OS
  thread stacks, snapshots and harness samples. Not peak heap, allocator
  fragmentation or RSS. This binary also checks saturation across distinct
  stripes and reuse of the same stripe by multiple writer IDs.

**Decision:** label sharding is worth testing if a service has many busy
routes; it is not a fix for a single hot route. If that route matters to
request latency, try selective writer striping rather than eight cells on
every series. Before choosing either for production, repeat with real
request p99, a growable directory, the instrument-wide cardinality limit,
hash collisions, exemplars, and more active writers than stripes. None of the
prototypes ships in the library.
