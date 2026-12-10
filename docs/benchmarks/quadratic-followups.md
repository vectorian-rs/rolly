# Scaling of disk replay, resource keys and span updates

Baseline: `4586d44` (PR #80). Both revisions used identical benchmark source,
release settings and lockfile, on an Apple M1 Max (macOS arm64, rustc 1.99.1).
The [raw results](quadratic-followups.csv) retain timings in nanoseconds.
Run `cargo bench --locked -p rolly-tracing --bench scaling`. To reproduce the
baseline, copy `rolly-tracing/benches/scaling.rs` into a worktree at that commit,
add `tempfile = "3"` to `rolly-tracing`'s dev-dependencies, register the `scaling`
bench with `harness = false`, and refresh the lockfile with `cargo tree --offline`
before running the same command.

| Case and N | Time before | Time after | Allocations before | Allocations after |
|---|---:|---:|---:|---:|
| Append to log backlog, 128 | 749.21 µs | 659.50 µs | 3 / 4 | 3 / 4 |
| Append to log backlog, 512 | 3.43 ms | 2.12 ms | 3 / 4 | 3 / 4 |
| Append to log backlog, 2048 | 30.29 ms | 6.88 ms | 5 / 4 | 7 / 4 |
| Check absent signal, 128 | 21.46 µs | 84 ns | 0 / 0 | 0 / 0 |
| Check absent signal, 512 | 328.92 µs | 250 ns | 0 / 0 | 0 / 0 |
| Check absent signal, 2048 | 6.77 ms | 875 ns | 0 / 0 | 0 / 0 |
| Drain log segments, 128 | 5.21 ms | 5.15 ms | 1024 / 1024 | 1024 / 1024 |
| Drain log segments, 512 | 24.71 ms | 24.76 ms | 4096 / 4096 | 4096 / 4096 |
| Drain log segments, 2048 | 105.01 ms | 99.82 ms | 16384 / 16384 | 16384 / 16384 |
| Metrics flush, unique keys, 8 | 1.54 µs | 1.58 µs | 30 / 7 | 30 / 7 |
| Metrics flush, unique keys, 512 | 340.38 µs | 48.83 µs | 1038 / 15 | 1039 / 15 |
| Metrics flush, unique keys, 2048 | 4.66 ms | 182.54 µs | 4110 / 17 | 4111 / 17 |
| Fill empty span fields, 8 | 292 ns | 292 ns | 2 / 1 | 2 / 1 |
| Fill empty span fields, 512 | 619.83 µs | 35.71 µs | 2 / 7 | 9 / 7 |
| Fill empty span fields, 2048 | 3.96 ms | 153.71 µs | 2 / 9 | 11 / 9 |
| Overwrite span fields, 8 | 250 ns | 250 ns | 1 / 0 | 1 / 0 |
| Overwrite span fields, 512 | 269.71 µs | 14.67 µs | 1 / 0 | 1 / 0 |
| Overwrite span fields, 2048 | 4.03 ms | 62.42 µs | 1 / 0 | 1 / 0 |

Time is the median of nine single-threaded samples after a warm-up, including
the instrumented system allocator. Allocation cells are **allocation calls /
reallocation calls** for one separate run. Setup, opening/recovering spools,
callsite registration, and dropping fixture state (including final span export)
are excluded. These are local measurements, not CI pass/fail thresholds.

- **Spool:** start with N fresh, closed, one-record log segments. Append N tiny
  records, query an absent signal N times, or read/consume all N segments.
  Append measures expiry without I/O for eviction; drain includes file open,
  read, checksum and unlink. Removing the scans is much more visible in the
  in-memory presence check than in end-to-end replay, which still pays for N
  filesystem operations. The two ordered indexes add memory per segment; their
  construction during recovery is outside the measurement.
- **Resources:** encode a nonempty metrics snapshot with a single counter and N
  distinct custom resource keys, including resource preparation and output
  destruction. The wide-key index costs one allocation and gives expected
  linear rather than quadratic key lookup. At 8 keys no extra allocation is
  needed. This is not a cache: caller changes to the config still take effect.
- **Span updates:** one sampled, export-enabled span with N numeric fields;
  a single `record_all` either fills them from empty or overwrites after one
  priming update. Fill includes index construction; overwrite reuses it.
  No index is allocated for small spans, events, or spans never updated.
