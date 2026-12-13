# Producer contention: candidate observations

Single optimized runs on an Apple M1 Max, aarch64-apple-darwin, Rust 1.99.1, workspace lockfile, default features. Power mode and background load were not controlled. These numbers characterize the workloads; repeat alternating builds on the target machine before making a speedup claim.

## Shared instrument

`cargo bench --locked -p rolly --bench mutex_contention` at `9cb5adf`. Each writer warms its series and makes 2M updates to **the same counter instrument** with two labels. Distinct writers change one label value only. A separate thread collects and encodes the registry approximately every 10 ms; it does not upload it.

| Writers | Shared series, M updates/s | Distinct series, M updates/s | Snapshots (shared / distinct) |
|---:|---:|---:|---:|
| 1 | 22.4 | 24.7 | 8 / 7 |
| 2 | 12.9 | 15.7 | 26 / 22 |
| 4 | 7.5 | 8.4 | 89 / 80 |
| 8 | 8.8 | 9.4 | 150 / 143 |

Contention persists even when writers target different series in the same instrument. This is a reason to compare alternative synchronization designs, not evidence that a specific atomic or sharded implementation preserves collection and cardinality semantics.

## Production enqueue

`cargo bench --locked -p rolly-tokio --bench producer_admission`. Real HTTP exporter after startup, current-thread worker parked, 32,768 16-byte submissions per writer. No HTTP work occurs during measurement. A large budget admits every payload; the 1 KiB variant evicts old payloads. P99 samples one in 64 sends. The thread speed ratio and p99 are observations, not test thresholds.

| Writers | Successful sends/s before → after (M) | Sampled p99 before → after (µs) | Drops |
|---:|---:|---:|---:|
| 1 | 37.9 → 39.1 | 3.0 → 3.7 | 0 |
| 4 | 12.8 → 13.8 | 12.2 → 16.9 | 0 |
| 8 | 11.3 → 13.9 | 23.4 → 32.8 | 0 |

Before: `c064872`; after: `9cb5adf`, which skips the global counter write on zero drops. Aggregate throughput rose in this run; sampled tails **did not improve**. This does not measure end-to-end delivery. For worker-side follow-up, evaluate [#83](https://github.com/vectorian-rs/rolly/pull/83)'s same-envelope allocation reduction under representative batching before [#84](https://github.com/vectorian-rs/rolly/pull/84)'s log-body change. Neither experiment is part of the release gate.
