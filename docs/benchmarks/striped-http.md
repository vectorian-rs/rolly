# Writer stripes on the real counter: faster adds, not faster HTTP

**Historical baseline:** timings at `769ac59`, heap at `49e25f7`. These numbers are not measurements of the current bound-counter implementation. See [current binding policies](binding-paths.md).

This experiment replaces the frozen directory in [#89](https://github.com/vectorian-rs/rolly/pull/89)
with a growable registry instrument. **Eight writers recorded 11.7× as many
updates/s in a tight loop. One update per HTTP request did not improve request
p99.** Even disabling the counter did not consistently improve the HTTP result.

![Direct throughput and HTTP p99, medians with full run ranges](striped-http.svg)

| Workers | Direct M adds/s: mutex → stripes | Sampled add p99 µs: mutex → stripes | HTTP p99 µs: off / mutex / stripes | HTTP k requests/s: off / mutex / stripes |
|---:|---:|---:|---:|---:|
| 1 | 23.2 → 18.1 | 0.084 → 0.084 | 48 / 47 / 50 | 61 / 60 / 58 |
| 8 | 10.5 → 122.9 | 34.50 → 0.167 | 116 / 104 / 124 | 128 / 132 / 125 |
| 16 | 10.6 → 90.9 | 68.88 → 0.417 | 183 / 184 / 193 | 133 / 132 / 131 |

The direct-loop timer sampled one add per 256; that column is not an all-add p99 (see the [timer control](binding-paths.md#exemplars-and-the-latency-observer)). The HTTP client timed every request.

At eight clients the observed per-round HTTP p99 ranges were 103–142 µs
(mutex) and 104–285 µs (stripes). These short runs do not establish an HTTP
regression either. At eight workers the HTTP service handled about 0.13M
requests/s, each with a single add, far below the direct counter-loop rates.
A service doing more metric work per request or running at a different load
can behave differently.

**Actual retained heap, not the model:** one series used 908 B (mutex) vs
3,900 B (stripes). At 256 warmed series it was 78,792 B vs 386,672 B: **301
KiB extra per instrument**. Each series has eight 128-byte value cells plus
its exemplar lock, label storage and directory entry. The heap binary
excludes input fixtures, previously initialized thread-local state, stack,
in-flight snapshots and allocator overhead. This is neither peak memory nor RSS.

For a controlled test of *why* the counter loop changes speed, see [stripe width, lookup cost and writer collisions](counter-factors.md).

## Try it on a service

Enable `rolly/experimental-striped-counter` on this branch. Only change the
*first registration* of the instrument being tested; no name is special and
all other instruments keep their storage. In this example all series of the
opted-in counter default to stripes, not just its busiest route.

```rust
use rolly::{InstrumentOptions, MetricsRegistry};

let registry = MetricsRegistry::new();
let requests = registry.bindable_counter(
    "requests_total", "Completed requests",
    InstrumentOptions::default().with_max_cardinality(256), rolly::metrics::RowStorage::Striped,
);
requests.add(1, &[("route", "/checkout"), ("status", "200")]);
```

A thread receives a stripe hint once; a task can migrate and continue to
increment the same logical series. Concurrent writers sharing a stripe use a
saturating atomic update. The collector sums the eight cells without resets.
A miss checks and publishes under one instrument-wide admission lock, rechecking
labels and cardinality; a hit reads an immutable bucket via the optional
`arc-swap` dependency. Only the affected directory bucket is copied on insert.
Exemplar-bearing updates synchronize with collection; the unsampled update path
does not take the exemplar lock. Concurrent snapshots are not simultaneous
reads of every stripe. No cell belongs to a departing thread.

## Reproduce

```sh
# Historical harnesses, in disposable worktrees; leave the caller's checkout alone.
git worktree add --detach ../rolly-http-timing 769ac59
git worktree add --detach ../rolly-http-heap 49e25f7
(cd ../rolly-http-timing && cargo bench --locked -p rolly --features experimental-striped-counter,_bench --bench striped_http) > /tmp/striped-http.csv
(cd ../rolly-http-heap && cargo bench --locked -p rolly --features experimental-striped-counter --bench striped_heap) > /tmp/striped-heap.csv
git worktree remove ../rolly-http-timing
git worktree remove ../rolly-http-heap
```

[Raw timing CSV](striped-http.csv) · [Raw heap CSV](striped-heap.csv).
Timing harness `769ac59`, heap harness `49e25f7`, rustc 1.99.1, optimized
profile, Apple M1 Max (32 GiB), macOS 15.7.7 arm64, AC power. No CPU pinning
or control over background load. Ordinary counters measured in the same binary.

- One persistent loopback TCP connection per client, one service thread per
  connection. Fixed HTTP/1.1 GET, complete two-byte HTTP 200 response, no
  pipelining, TLS, DB or application work. Client times write to receipt and
  validation of the whole response. A closed-loop client starts its next
  request after receiving the previous response; not an open-loop overload test.
- Each worker warms up for 512 operations, then measures for one second.
  Store order rotates across six HTTP or four direct rounds per worker count.
  Report medians of round statistics, not pooled across independent runs.
  HTTP times every request; direct workers time one add per 256.
- Reader collects and OTLP-encodes the app-owned registry between 10 ms
  sleeps. No transport. Exemplars off during timing. Each counted run checks
  the exact final total including warmup after workers exit.
- Correctness tests decode OTLP points and cover concurrent first inserts
  at the cardinality limit, real label hash collisions, duplicate keys,
  saturation, consuming exemplars, concurrent snapshots, and writer churn
  with more writers than stripes.

**Recommendation:** leave the feature off unless profiling shows hot counter
updates on the service's critical path. Next compare the off/mutex/striped
modes under that service's actual request mix, fixed arrival rates, worker
count, cardinality churn and exemplar sampling rate before proposing a default.
