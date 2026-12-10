# Hot-path follow-ups: measurements

Measurements for the hot-path follow-up changes, one row per change, each
taken right after the change's commit.

## How they were taken

- Benchmark: `cargo bench -p rolly-tokio --bench production_path -- --save-baseline <step>`.
  See the benchmark's header for the request it measures and its scenarios.
- Time: criterion's median per request.
- Allocations and bytes: the benchmark's fixed run of 10,000 requests after
  each scenario. Allocations are counted on the application thread only.
  Bytes are request bodies the local collector received (no compression).
- Machine: Apple M1 Max, rustc 1.99.1, release profile, nothing else running.
- `no_rolly` (the floor, about 0.5 µs) is noisy run to run and is left out
  of the tables.

## Time per request (ns, median)

| Step | metrics_only | sampled_1pct | full | full_global |
|---|---:|---:|---:|---:|
| 0. Baseline (#79) | 1228 | 1497 | 6313 | 6212 |
| 1. Resource and scope encoded once | 1254 | 1505 | 5268 | 5171 |
| 2. Static strings borrowed | 1249 | 1468 | 4637 | 4619 |
| 3. Scratch encode buffer, sized attribute lists | 1219 | 1453 | 4130 | 4119 |
| 4. No attribute clone for log + span event | 1212 | 1433 | 4098 | 4045 |
| 5. Experiment: no per-poll `Dispatch::none` (not kept) | – | – | 4123 | 4064 |
| 5. Same run, `Dispatch::none` kept | – | – | 4045 | 4032 |
| 6. Exemplar context read without `Span::current()` | 1154 | 1390 | 4014 | 3984 |

## Allocations and request bytes per request

| Step | metrics_only allocations | sampled_1pct allocations | full allocations | full bytes |
|---|---:|---:|---:|---:|
| 0. Baseline (#79) | 4.0 | 5.2 | 100.0 | 1384 |
| 1. Resource and scope encoded once | 4.0 | 4.9 | 85.0 | 766 |
| 2. Static strings borrowed | 4.0 | 4.6 | 62.0 | 766 |
| 3. Scratch encode buffer, sized attribute lists | 4.0 | 4.5 | 43.0 | 766 |
| 4. No attribute clone for log + span event | 4.0 | 4.4 | 38.0 | 766 |
| 6. Exemplar context read without `Span::current()` | 4.0 | 4.3 | 38.0 | 766 |

## Batch merger: elapsed time and allocations

Run `cargo bench --locked -p rolly --bench merge_requests`. This standalone,
single-threaded release benchmark prebuilds its inputs, reports the median wall
time of 21 merges (including output destruction), and measures allocation calls,
reallocations and bytes allocated for one separate merge. Both measurements use
the same instrumented system allocator. Allocated bytes are not peak RSS.

Same harness on `5e46d0e` (before) and `648de0b` (after), on one machine. Allocation cells show allocation calls / reallocation calls; the times are medians.

| Case | Time before | Time after | Allocations before | Allocations after |
|---|---:|---:|---:|---:|
| 512 spans, one resource and scope | 50.3 µs | 50.7 µs | 1,538 / 7 | 1,538 / 7 |
| 512 spans, alternating resources | 55.9 µs | 68.7 µs | 1,538 / 12 | 1,538 / 7 |
| 2,000 distinct resources | 6.49 ms | 0.047 ms | 4 / 25 | 4 / 25 |
| 4,000 distinct resources | 27.2 ms | 0.089 ms | 4 / 28 | 4 / 28 |
| 8,000 distinct resources | 112.9 ms | 0.177 ms | 4 / 31 | 4 / 31 |
| 16,000 distinct resources | 574.8 ms | 0.400 ms | 4 / 34 | 4 / 34 |
| 2,000 distinct scopes on one resource | 2.30 ms | 0.137 ms | 2,004 / 25 | 2,004 / 25 |
| 4,000 distinct scopes on one resource | 11.0 ms | 0.256 ms | 4,004 / 28 | 4,004 / 28 |
| 8,000 distinct scopes on one resource | 51.8 ms | 0.521 ms | 8,004 / 31 | 8,004 / 31 |
| 16,000 distinct scopes on one resource | 145.2 ms | 1.074 ms | 16,004 / 34 | 16,004 / 34 |

The one-resource batch still encodes to **30,242 bytes** with the same allocation
counts as before. Alternating resources intentionally stay separate: the 512-span
alternating case produces 45,568 bytes rather than the old 30,272. Only the
last group is compared, including for nested scopes; no earlier group is scanned.
Timing is a measurement, not a pass/fail threshold.

## Should event attributes use SmallVec?

Run `cargo bench --locked -p rolly-tracing --bench event_attributes`. This is a
microbenchmark of collecting `KeyValue`s and writing the real OTLP attribute
fields, **not** end-to-end subscriber or export latency. It compares the current
lazy `Vec` reservation with `SmallVec<[KeyValue; 4]>` in two usage patterns:
pass a slice to the encoder, or convert to the `Vec` that `LogData` and `SpanEvent`
currently own. All modes assert identical wire bytes. A warmed, reused output
buffer isolates attribute allocations. Timing includes destruction; it uses the
same instrumented allocator in all modes and rotates their order over 21 rounds
of 4,096 events. Allocation counts are measured separately for one event.

| Attributes | Vec time | SmallVec → slice time | Vec allocations | SmallVec → slice allocations |
|---|---:|---:|---:|---:|
| 0 | 4.1 ns | 5.1 ns | 0 | 0 |
| 1 numeric | 62.5 ns | 41.4 ns | 1 | 0 |
| 4 numeric | 184.8 ns | 137.7 ns | 1 | 0 |
| 5 numeric (first spill) | 191.1 ns | 192.0 ns | 1 | 1 |
| 8 numeric | 273.7 ns | 275.4 ns | 1 | 1 |
| 16 numeric | 494.2 ns | 494.9 ns | 1 | 1 |
| 1 owned string | 71.9 ns | 53.3 ns | 2 | 1 |
| 1 owned string + 3 numeric | 188.4 ns | 137.5 ns | 2 | 1 |

**Ownership matters.** With one numeric attribute, SmallVec **converted to Vec**
took 73.5 ns and allocated once (224 bytes), versus 62.5 ns and one allocation
(112 bytes) for Vec. With four it took 171.7 ns but still allocated once. Above
four both variants spill, and neither saves an allocation. SmallVec does not
remove an owned string's allocation. The list object itself measured 240 bytes
versus 24 for Vec on this machine, even when empty.

Keep this a benchmark-only dependency for now. A log-only encoder that can
consume an attribute slice immediately is a candidate for an end-to-end trial;
a blanket change to lists retained in span events isn't justified by these data.

## Notes

5. Each poll of an upload future sets and restores a scoped
   `Dispatch::none`, which writes `tracing`'s global count of scoped
   dispatchers; every tracing call on every thread reads that count. The
   experiment removed the per-poll suppression and ran `full` and
   `full_global` back to back with and without it. With an upload every few
   hundred requests, the difference is within run-to-run noise, so the
   suppression stays: removing it would let the exporter's own HTTP events
   reach other layers, such as stderr, for no measured gain.
