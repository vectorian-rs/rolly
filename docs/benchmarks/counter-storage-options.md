# Does one hot counter need per-writer storage?

For the follow-up with real attribute lookup, mixed traffic and a concurrent encoder, see the [distribution results and chart](counter-distribution.md).

## Problem

Clones of a Rolly counter share the same instrument. In `Series::record`
(`rolly/src/metrics/instruments.rs`), even a warmed series takes the instrument's
mutex to find and update the value. Different label sets on that instrument
also share the mutex; unrelated instruments do not. This matters when many
request threads update a few popular counters. It is not a reason to run the
application single-threaded.

## How to verify

From the workspace root, run these separately:

```sh
# Actual Counter::add: includes attribute handling and series lookup.
cargo bench --locked -p rolly --bench mutex_contention
# Candidate storage only.
cargo bench --locked -p rolly --bench counter_storage_options
```

On main `19425a3`, the "2 attrs" table of the public-API benchmark (one
warmed counter, same two labels, no exemplars or collection; fixed operations
divided by the slowest thread's time) measured **18.1M updates/s with one
writer and 9.0M/s with eight writers combined** in one run.
[#87](https://github.com/vectorian-rs/rolly/pull/87) rewrites that benchmark
as same-series vs distinct-series with concurrent registry collection, so after
it merges the first command measures a different workload.

The second command times only the update on an already-bound series. Each
writer adds one for 250 ms, checking the clock every 1,024 adds. A reader takes
a cumulative snapshot about every 10 ms. The harness asserts that samples never
decrease and that the final snapshot after all writers join equals the number
of updates. It prints each round; no pass/fail timing threshold.

| Writers | Bound mutex | Shared saturating atomic | One padded slot per writer |
|---:|---:|---:|---:|
| 1 | 89.2 | 254.0 | 605.2 |
| 4 | 45.0 | 13.9 | 2,435.5 |
| 8 | 43.4 | 8.2 | 4,805.1 |

**Aggregate millions of updates/s**, median of three rounds with rotating
option order. [Raw output, including snapshot counts](counter-storage-options.csv).
Benchmark revision `1025261`, Apple M1 Max, macOS 15.7.7 arm64, rustc 1.99.1,
default features, workspace lockfile, release profile. CPU affinity, power
mode and background load were not controlled.

The shared atomic won over the bound mutex with one writer but lost with eight:
a saturating compare-and-update still competes for one word. Separate slots
avoid that write sharing. The slot loop just increments a local total and
publishes it to an already selected word. **These are not rates for
`Counter::add`**: all three alternatives omit binding, hashing, cardinality,
exemplars and OTLP encoding. The reader sums at most eight words. Do not divide
these rates by the public-API baseline to predict an application speedup.

## Suggested solution options

| Option | Helps when | Cost or limitation |
|---|---|---|
| Keep the current counter | Request p99 is already within budget | No new storage or API; writers on a hot instrument still serialize. |
| Bind a series once; keep a mutex or saturating atomic per series | Many calls reuse labels, especially when writers update different series | Avoids lookup on repeated updates. Writers on the *same* series still compete. A wrapping atomic add would change counter semantics. |
| Shard the series map by normalized labels | Traffic is spread across many series and labels are dynamic | Transparent to callers; cannot split updates to one popular series. The cardinality limit must still apply across all shards. |
| Offer opt-in, bound per-writer slots | Many workers hit the *same* series and contention shows up in request latency | No writer-to-writer lock or shared write on the warmed path. Storage and collection work grow with active (series, writer) pairs; the experiment uses 128 bytes per slot. |

**Decision before implementation:** run the bound shared-atomic and slot
candidates through the real registry, alongside today's counter and the OTel SDK
on the same workload. Compare request p99, single-writer cost, memory per active
series, and collect/encode time at the target writer count and cardinality.
Prefer the simpler option if it meets the service budget.

For slots, bind to a physical writer (not every async request), preserve
saturating cumulative totals and sampled exemplars, and retire departed writers
without losing or double-counting their totals or leaking slots. Exercise those
cases during concurrent collection, including idle writers and thread churn.
This experiment does not solve retirement or define a public handle. It applies
to **counters only**: a gauge needs last-value semantics and a histogram needs a
consistent set of counts, buckets and summary values.
