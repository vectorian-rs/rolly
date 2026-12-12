# What is limiting the hot counter?

**Historical diagnostic:** timings at `f1c68fb`, retries at `de1eef9`. The current library does not expose pinned buckets, retry counters or a stripe-width override. See [current binding policies](binding-paths.md).

This follow-up to the [HTTP and counter comparison](striped-http.md) measures
**counter updates only**. All rates are aggregate (sum of completed updates
across writers / wall time); doubling writers is not doubling available CPUs.

![Public counter throughput by writer count and lookup controls for one writer](counter-factors.svg)

The next [binding and selective-striping iteration](binding-paths.md) tests this hypothesis with real handles, including mixed traffic and exemplar capture.

## Results

Medians of seven rounds, with collection active. **Millions of completed
public adds per second across all writers**, not per-thread throughput.

| Writers | Current mutex | 1 atomic cell | 8 cells | 16 cells |
|---:|---:|---:|---:|---:|
| 1 | 22.8 | 17.2 | 16.4 | 16.6 |
| 2 | 12.9 | 17.5 | 33.7 | 33.0 |
| 4 | 9.0 | 5.6 | 68.0 | 65.6 |
| 8 | 9.4 | 3.0 | 130.2 | 122.2 |
| 10 | 10.2 | 2.8 | 105.7 | 128.8 |
| 16 | 10.2 | 3.0 | 91.7 | 128.8 |

**Why the one-writer loss?** The full mutex took 43.9 ns/add, versus 60.8
for the eight-cell path. Reducing the latter to one cell still took 58.2 ns.
Binding the actual row once gave **3.31 / 3.30 / 3.32 ns** for 1 / 8 / 16
cells: retaining eight cells is not what makes a single writer slow. In the
lookup controls the live bucket took 51.1 ns; retaining the bucket but still
hashing and matching the labels took 44.6 ns (faster in 6 of 7 blocks).
Bypassing the lookup entirely gave the 3.30 ns above. This identifies the
warmed lookup/dispatch path as the place to optimize. It does **not** assign
the full 16.9 ns gap to ArcSwap or to hashing: the ordinary counter also
looks up labels, and these controls aren't additive instruction timings.

**Why the peak at eight?** Hold 16 writers fixed: giving them 16 cells
instead of eight raised the public rate **91.7 → 128.8M/s**, in the same
direction in all seven blocks. The corresponding bound-row control rose
**1,169 → 2,077M/s**. One cell forced eight writers to compete for the same
word and managed only **3.0M/s** on the full path, even below the mutex.
For eight-cell counters the 8-writer / 16-writer rates were **128.7 / 92.8**
with the collector *off*, versus **130.2 / 91.7** with it on. The reader
does not explain the drop. Nor are 16 distinct cells a route to 2× the
8-writer throughput: this machine has ten physical cores, not sixteen,
and the 16-writer runs with 16 cells averaged about 8.3 CPUs in use.

**Did the writers actually collide?** At 16 writers on eight cells we observed
exactly two writers per cell. The bound-row diagnostic counted a median
**1.84 extra atomic-update attempts per 100 completed adds**, versus **zero**
at 16 writers on 16 cells. Eight writers on just one cell needed **143 extra
attempts per 100**. A writer can pay cache-coherence costs even on a successful
first attempt; the retry rate alone isn't a breakdown of the timing loss.

**Crossover on this fixture:** two writers already favor eight cells over
the mutex (33.7 vs 12.9M/s, all seven blocks). This is continuous recording
to one warmed series, not just two threads existing in a service. Keep the
default mutex for general instrumentation. For a known hot series with stable
labels, a bound handle is a better next prototype than changing all counters
to sixteen cells. Retest on the target machine before selecting stripe width.

[All timing rounds](counter-factors.csv) · [separate retry counts](counter-retries.csv).

## Method and controls

- One real app-owned registry, one `requests_total` with two warmed sorted
  labels (`route=/checkout,status=200`), unit delta, exemplars off. The
  baseline is the ordinary public counter; **full** calls the actual public
  striped `Counter::add`. Three optimized builds of the same source vary only
  the compile-time array size and thread-hint modulus (1, 8, 16). The driver
  builds and copies all binaries *before* timing and checks the cell count
  reported by each process. Non-benchmark builds still use eight cells.
- Seven blocks of all 41 timing conditions (287 fresh processes), each block
  independently shuffled with a reproducible seed. Each writer warms up for
  80 ms, then waits for a common start and 600 ms deadline. Count completed
  batches of 256 until that deadline; divide by actual wall time through the
  last writer's finish. No per-add timer or sampling allocation. Inputs pass
  through `black_box`. After each run, check the exact increase of the real
  registry point against all writers' counts. The CSV includes per-run process
  CPU seconds per wall second and slowest/fastest writer counts.
- With collection enabled, the reader takes and OTLP-encodes a real registry
  snapshot between 10 ms waits; nothing is sent. The on/off controls are the
  full mutex and eight-cell counters at 1/8/16 writers. **Bound** retains
  the actual series row before timing but still uses TLS and the same
  saturating atomic add; the collector reads that row. **Live** and **pinned**
  use the same normalized labels, hash, equality check and update function.
  Live acquires the currently published bucket; pinned holds the preselected
  immutable bucket during the run. Both omit the public dispatch, exemplar
  capture and insertion fallback. These are diagnostic handles, not APIs.
- The separate retry experiment runs five shuffled blocks of 1/8/16 cells ×
  1/8/16 writers on a bound row. Each thread counts extra evaluations of the
  relaxed saturating atomic update closure locally; record actual occupied
  cells, maximum occupants, updates and retries. No collector, and no retry
  counters in the throughput benchmark. This is evidence of conflicting
  updates, **not** a hardware cache-miss count or an exact stall-time profile.
- Timings from `f1c68fb`, retry probe from `de1eef9`. Rust 1.99.1, workspace
  lockfile, release profile, aarch64-apple-darwin, Apple M1 Max (8 performance
  and 2 efficiency cores), macOS 15.7.7, AC power. No pinning, thermal/frequency
  or background load controls. Chart shows medians and interquartile ranges,
  not confidence intervals. Small inter-build differences may be code layout
  or scheduling; results apply to this hot series and this machine.

## Reproduce

From the repository root:

```sh
git worktree add --detach ../rolly-factors f1c68fb
git worktree add --detach ../rolly-retries de1eef9
(cd ../rolly-factors && PYTHONDONTWRITEBYTECODE=1 python3 docs/benchmarks/run_counter_factors.py) > /tmp/counter-factors.csv
(cd ../rolly-retries && PYTHONDONTWRITEBYTECODE=1 python3 docs/benchmarks/run_counter_retries.py) > /tmp/counter-retries.csv
git worktree remove ../rolly-factors
git worktree remove ../rolly-retries
```

The timing driver takes about four minutes here. Run the scripts sequentially,
not under concurrent builds. They require Python 3 (stdlib only) and the project
Rust toolchain. Each trial runs a single binary; compilation, binding, warmup
and final verification are outside the timed interval.
