# Rolly vs OpenTelemetry SDK: fixed-label recording

**Key order changes the comparison.** At ten keys the SDK took less time for all three instruments in the original order, but Rolly took less time for all three with ascending keys, in both passes. If your keys are fixed and unique, put them in order once. Don't sort on every update. This is one writer updating one series, not a comparison of HTTP requests, concurrent recording or exporters.

## Warm recordings

Nanoseconds per recording, **forward / reverse** pass. Lower is better. Each cell shows both Criterion slope estimates, not a range or a latency percentile. Width is the number of keys on one series, **not** the number of series.

| Instrument | Keys | Rolly original | SDK original | Rolly ascending | SDK ascending |
|---|---:|---:|---:|---:|---:|
| counter | 3 | 102.2 / 101.3 | 104.7 / 112.1 | 81.3 / 80.3 | 108.5 / 106.3 |
| gauge | 3 | 101.0 / 99.6 | 106.7 / 106.1 | 77.9 / 77.8 | 108.0 / 110.4 |
| histogram | 3 | 103.5 / 106.0 | 136.0 / 148.5 | 81.9 / 84.2 | 134.2 / 137.0 |
| counter | 5 | 175.1 / 161.4 | 173.9 / 174.3 | 132.4 / 128.4 | 167.7 / 164.1 |
| gauge | 5 | 162.4 / 162.4 | 174.9 / 173.7 | 126.4 / 121.8 | 197.4 / 173.0 |
| histogram | 5 | 179.3 / 165.8 | 205.0 / 185.7 | 134.1 / 128.9 | 221.0 / 193.9 |
| counter | 8 | 272.7 / 262.6 | 313.0 / 275.4 | 205.6 / 203.4 | 282.1 / 287.6 |
| gauge | 8 | 294.7 / 264.7 | 290.5 / 284.4 | 194.0 / 195.7 | 296.1 / 287.0 |
| histogram | 8 | 297.0 / 279.0 | 310.2 / 280.4 | 228.5 / 199.9 | 294.6 / 289.1 |
| counter | 10 | 385.1 / 377.3 | 331.4 / 342.6 | 249.2 / 257.7 | 318.9 / 372.9 |
| gauge | 10 | 370.6 / 414.8 | 331.1 / 383.1 | 247.7 / 272.0 | 321.1 / 329.2 |
| histogram | 10 | 394.1 / 408.4 | 344.9 / 350.8 | 252.8 / 255.0 | 339.1 / 339.8 |
| counter | 16 | 771.2 / 736.9 | 526.2 / 547.1 | 411.4 / 413.5 | 517.7 / 517.7 |
| gauge | 16 | 664.8 / 677.5 | 533.3 / 536.1 | 407.6 / 407.2 | 591.6 / 512.8 |
| histogram | 16 | 701.8 / 703.1 | 538.4 / 1362.6 | 422.5 / 524.6 | 536.3 / 528.0 |
| counter | 17 | 794.8 / 757.2 | 555.5 / 592.3 | 415.0 / 442.7 | 567.0 / 581.6 |
| gauge | 17 | 928.1 / 758.1 | 631.4 / 566.2 | 441.7 / 414.4 | 618.1 / 545.0 |
| histogram | 17 | 781.3 / 759.1 | 616.0 / 566.6 | 434.2 / 428.7 | 591.4 / 552.7 |

- Within Rolly, ascending took less time in all 36 comparisons (three instruments × six widths × two passes). At 17 keys the original order exceeds [Rolly's 16-key stack scratch space](../../rolly/src/metrics/attributes.rs); ascending inputs still bypass normalization. The extra key also changes the bytes hashed, so this is not an isolated allocation measurement.
- Don't call small gaps wins. The five-key original-order counter changed rank. The SDK's 16-key original-order histogram varied **2.53×** between passes (reverse 95% interval: 1,011–1,849 ns). Treat that comparison as inconclusive. No samples were removed. The [earlier AC-power measurements](fixed-attributes.md) are separate, not a before/after comparison with this run.

## Cold counters

Nanoseconds for registry or provider creation, SDK meter and manual reader where applicable, instrument registration, one add and teardown. Labels are prebuilt. This is **not** the cost of admitting one new series on an existing instrument.

| Instrument | Keys | Rolly original | SDK original |
|---|---:|---:|---:|
| counter | 3 | 619.6 / 605.9 | 3754.2 / 3747.6 |
| counter | 5 | 817.7 / 804.8 | 3935.1 / 3739.4 |

## Method and reproduction

[Fixture at `3693635`](https://github.com/vectorian-rs/rolly/blob/3693635/rolly/benches/comparison_otel.rs), Rolly 0.16.0 with `_bench`, ordinary counters, OpenTelemetry SDK 0.31.0 with a manual reader. The same label prefixes supply both libraries. Each order gets fresh instruments, prebuilt inputs and a warmup write before measurement. Counters add 1, gauges set 42.0 and histograms record 42.5 against the same eight upper bounds (5, 10, 25, 50, 100, 250, 500, 1000). No exemplar source, subscriber, collection or export in the recording loop. The original 32 benchmark names still work. Start a fresh baseline: in particular the old three-key counter built SDK labels inside the loop and the SDK histograms used default bounds.

Apple M1 Max (8 performance and 2 efficiency cores), 32 GiB, macOS 15.7.7 arm64, rustc 1.99.1, optimized Cargo bench profile. Battery power, Low Power Mode reported on, shared machine with variable load, no CPU pinning or frequency control. One campaign with two passes, **not** 152 independent replications of a result. The [runner](run_otel_comparison.py) starts a separate process and Criterion directory for each case, reversing the entire case list on pass two. Each process warms up for 0.4 s and targets 1 s of measurement with 20 samples. The intervals describe variation within a process, not between passes or machines.

[152 estimates and 95% intervals](otel-comparison-estimates.csv) · [3,040 raw samples](otel-comparison-samples.csv). Join on `run`. Each sample measures a batch of `iterations`; the reported slope is `sum(iterations × elapsed_ns) / sum(iterations²)`.

From the workspace root with Cargo's default target directory:

```sh
# Quick correctness smoke: run each of the 76 cases once, without timing.
cargo bench --locked -p rolly --features _bench --bench comparison_otel -- --test

# Build and select the executable Cargo actually produced, not a stale glob.
binary=$(cargo build --locked --release -p rolly --features _bench \
  --bench comparison_otel --message-format=json | python3 -c '
import json, sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["target"]["name"] == "comparison_otel"]
assert len(paths) == 1, paths
print(paths[0])')
python3 docs/benchmarks/run_otel_comparison.py "$binary" target/otel-comparison
```

Choose a new output directory for each run. For longer, single-process Criterion runs use `cargo bench --locked -p rolly --features _bench --bench comparison_otel`. Run allocation tracking separately; see [methodology](../benchmark-methodology.md).
