# Borrow contiguous item fields when merging live OTLP requests

Draft experiment based on #80 (`60a27f8`); not a release prerequisite.

Recognize one canonical resource and scope and validate all length-delimited item fields before retaining their contiguous wire slice. Unknown or differently shaped requests still go through the existing parser. Only adjacent groups coalesce. Disk replay is unchanged.

Run `cargo bench --locked -p rolly --bench merge_requests`. Below are medians of three alternating optimized runs per revision (each run reports its median of 21 merges). Allocation cells are allocation / reallocation calls per merge.

| Case | Time before | Time after | Allocations before | Allocations after |
|---|---:|---:|---:|---:|
| 512 same envelope | 50.46 µs | 17.21 µs | 1,538 / 7 | 4 / 8 |
| 512 alternating resources | 67.88 µs | 44.13 µs | 1,538 / 7 | 1,026 / 7 |
| 4,000 distinct scopes | 263.50 µs | 279.71 µs | 4,004 / 28 | 4,004 / 28 |
| 16,000 distinct scopes | 1.135 ms | 1.135 ms | 16,004 / 34 | 16,004 / 34 |
| 16,000 distinct resources | 432.42 µs | 371.33 µs | 4 / 34 | 4 / 34 |

Same-envelope allocated bytes fell from 250,464 to 53,960; output stayed at 30,242 bytes. The fast path is not a universal win: smaller pre-batched distinct-scope cases were up to ~6% slower. Repeat under a representative worker workload before adoption.

Verified core all-feature tests, focused multi-item exact-wire and envelope tests, and strict core Clippy.
