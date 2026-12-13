# Fixed metric attributes: order the keys once

**Use ascending, unique keys for a fixed label set.** For example, write `method, path, status` directly rather than sorting them inside a handler. Values can change. This uses the existing [normalization fast path](../../rolly/src/metrics/attributes.rs); there is no feature flag or new recording API. Other orders produce the same series for unique keys. With duplicates the last value wins, so don't reorder them blindly.

## What ordering alone buys

One writer, one warmed ordinary Rolly counter, no exemplars, no collection. Median ns per `add(1, attrs)`; lower is better. Both sessions used [main at 3de8c7a](https://github.com/vectorian-rs/rolly/commit/3de8c7a). No library code changed between conditions.

| Fixed keys | Session | Original → ascending | Median paired change |
|---:|---|---:|---:|
| 5 | Overlapped container tests | 124.4 → 93.7 | −24.7% |
| 5 | Isolated | 122.0 → 92.4 | −24.5% |
| 16 | Overlapped container tests | 518.9 → 310.8 | −40.0% |
| 16 | Isolated | 504.6 → 302.2 | −39.8% |

[32 raw pairs](fixed-attributes.csv). Each session used eight alternating pairs per width, original first on even pairs, fresh process per condition. Each process used the corresponding `comparison_otel` labels, optionally sorted once before warmup, then 100,000 warmup adds and one elapsed-time measurement around 1,500,000 adds (five keys) or 500,000 (sixteen). Inputs went through `black_box`. Ascending was faster in every pair, including the noisy first session. These are **two sessions**, not 32 independent campaigns.

## Comparing both orders with the SDK

The [Criterion fixture at `2849593`](https://github.com/vectorian-rs/rolly/blob/2849593/rolly/benches/comparison_otel.rs) measures both orders for both libraries with prebuilt inputs and warmed instruments. Same implementation as that revision; subsequent documentation edits do not affect recording. One run, 20 samples per case. Central estimates in ns/add, **not** per-request latencies.

| Keys | Rolly original | SDK original | Rolly ascending | SDK ascending |
|---:|---:|---:|---:|---:|
| 5 | 122.0 | 130.7 | 92.7 | 123.3 |
| 16 | 509.6 | 401.1 | 306.6 | 388.1 |

[Raw Criterion samples](fixed-attributes-criterion.csv). The SDK is OpenTelemetry Rust `0.31.0` with a manual reader. The earlier original-order-only run on `3de8c7a` was 123.7 vs 131.9 ns (five) and 515.8 vs 406.0 ns (sixteen). The SDK was faster for sixteen unsorted keys; Rolly was faster for these ordered fixtures. No conclusion about other key distributions, concurrent SDK recording, export or service throughput follows. The [hot counter experiment](binding-paths.md) is a different workload.

**Allocations:** the warmed unsorted three-key counter, gauge and histogram each used zero allocations and zero bytes at 100, 1,000 and 10,000 recordings. The [regression test](../../rolly/tests/metric_attribute_allocations.rs) also checks ordered keys at 5, 16 and 32. First admissions can allocate; unsorted or duplicate inputs above 16 keys require heap scratch space. Zero allocation does not mean zero normalization time.

## Reproduce the permanent checks

For the exact historical timing fixture use `2849593`. The same filter also works on the [consolidated comparison](otel-comparison.md), which uses separate fresh instruments for each order and covers all three instrument types.

Apple M1 Max (8 performance and 2 efficiency cores), 32 GiB, macOS 15.7.7 arm64, rustc 1.99.1, AC power, no pinning or fixed frequency. Optimized Cargo bench profile, `_bench` enabled, striped counters disabled. Run sequentially without competing builds:

```sh
cargo bench --locked -p rolly --features _bench --bench comparison_otel -- \
  'comparison_counter_(5|16)_attrs/' --warm-up-time 1 --measurement-time 2 --sample-size 20 --noplot
cargo bench --locked -p rolly --features _bench --bench allocation_scaling
cargo test --locked -p rolly --test metric_attribute_allocations
```
