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

## Notes

5. Each poll of an upload future sets and restores a scoped
   `Dispatch::none`, which writes `tracing`'s global count of scoped
   dispatchers; every tracing call on every thread reads that count. The
   experiment removed the per-poll suppression and ran `full` and
   `full_global` back to back with and without it. With an upload every few
   hundred requests, the difference is within run-to-run noise, so the
   suppression stays: removing it would let the exporter's own HTTP events
   reach other layers, such as stderr, for no measured gain.
