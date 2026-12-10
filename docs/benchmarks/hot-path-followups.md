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

Same harness on `5e46d0e` and the adjacent-only merger, on one machine:

| Case | Input bytes | Old median | New median | New allocations / reallocations | New allocated bytes |
|---|---:|---:|---:|---:|---:|
| 512 spans, one resource and scope | 45,568 | 50.3 µs | 50.7 µs | 1,538 / 7 | 250,464 |
| 2,000 distinct resources | 37,872 | 6.49 ms | 0.047 ms | 4 / 25 | 201,712 |
| 4,000 distinct resources | 75,872 | 27.2 ms | 0.089 ms | 4 / 28 | 403,552 |
| 8,000 distinct resources | 151,872 | 112.9 ms | 0.177 ms | 4 / 31 | 807,232 |
| 16,000 distinct resources | 303,872 | 574.8 ms | 0.400 ms | 4 / 34 | 1,614,592 |
| 16,000 distinct scopes on one resource | 500,890 | 145.2 ms | 1.074 ms | 16,004 / 34 | 4,371,610 |

The one-resource batch still encodes to **30,242 bytes** with the same allocation
counts as before. Alternating resources intentionally stay separate: the 512-span
alternating case produces 45,568 bytes rather than the old 30,272. Only the
last group is compared, including for nested scopes; no earlier group is scanned.
Timing is a measurement, not a pass/fail threshold.

## Notes

5. Each poll of an upload future sets and restores a scoped
   `Dispatch::none`, which writes `tracing`'s global count of scoped
   dispatchers; every tracing call on every thread reads that count. The
   experiment removed the per-poll suppression and ran `full` and
   `full_global` back to back with and without it. With an upload every few
   hundred requests, the difference is within run-to-run noise, so the
   suppression stays: removing it would let the exporter's own HTTP events
   reach other layers, such as stderr, for no measured gain.
