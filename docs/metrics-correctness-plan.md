# Metrics correctness follow-up

Status: implemented in [#62](https://github.com/vectorian-rs/rolly/pull/62), on top of the refactor re-landed in [#64](https://github.com/vectorian-rs/rolly/pull/64). Each section keeps its finding, plan and regression criteria; the regression tests live in [`rolly/src/metrics/test_*.rs`](../rolly/src/metrics/) and [`rolly/tests/wire_compat/metrics.rs`](../rolly/tests/wire_compat/metrics.rs), and the bucket proofs in `rolly/src/metrics/kani_proofs.rs`. Public metric types and OTLP compatibility are unchanged apart from the behavior changes below.

## 1. Don’t attach exemplars to locally unsampled spans

**Finding:** `rolly/src/metrics/exemplars.rs` extracts trace/span IDs without looking at `SpanFields.sampled`. In `rolly/src/otlp_layer.rs`, `on_close` does check that flag before sending the span. With sampling set to zero, a metric recorded inside a rolly span can contain an exemplar even though the span is not submitted for export.

**Plan:** Gate exemplar capture on the selected span's sampling decision, for both direct lookup and ancestor lookup. When the nearest span with rolly context is unsampled, do not attach its sample to a different ancestor instead. Keep recording the metric. Preserve the existing metrics-only setup for sampled context; this change does not promise that any referenced trace was delivered or retained by the collector.

**Regression:** Install the rolly layer with sampling disabled and an exemplar-enabled registry; record a metric in a span and verify the metric has no exemplar. Repeat with sampling enabled and check that the exemplar has the expected nonzero IDs. Cover ancestor fallback and the existing metrics-only case.

## 2. Make the Kani proof exercise production bucket selection

**Finding:** `rolly/src/metrics/kani_proofs.rs` uses `partition_point(|&b| b <= value)`, but `Histogram::observe` in `metrics/instruments.rs` uses `b < value`. With boundaries `[1.0, 5.0]` and value `5.0`, they return 2 and 1 respectively. This is a verification gap, not an incorrect production bucket: equality belongs in the bucket with that inclusive upper bound.

**Plan:** Have the proof call the same bucket-index helper as `observe`. Check inclusive-bound placement as well as `index <= bounds.len()`. Keep the production comparison unchanged.

**Regression:** Pin an exact-boundary case and run the Kani harness. Keep coverage for empty bounds, values below the first boundary, and values above the last boundary.

## 3. Preserve distinct metric series that hash to the same key

**Finding:** `metrics/attributes.rs` sums pair hashes into a `u64`. For example, `[("a", "d"), ("e", "e")]` and `[("a", "e"), ("e", "d")]` are distinct sets with the same hash. In `metrics/instruments.rs`, counter, gauge, and histogram check the original attributes when the hash is already present, but return on mismatch without storing the second update or issuing a warning. A collision is not just theoretical and does not combine the two series: it loses the second one.

**Plan:** Retain the hash fast path, but resolve collisions by comparing full normalized attributes and keeping distinct series. Count actual series, not occupied hash keys, against the cardinality limit; only drop a distinct series when the limit is reached, using the existing bounded warning behavior. Preserve updates to existing series at the limit and avoid adding allocations to ordinary existing-series updates.

**Regression:** Use the confirmed colliding attribute sets for all three instruments. Check that each series survives and updates independently, reordered equivalent attributes still coalesce, and a collision cannot bypass the cardinality limit. Compare hot-path and allocation benchmarks before and after the change.

## 4. Don’t emit non-finite histogram sums in OTLP

**Finding:** `Histogram::observe` rejects non-finite inputs, but `existing.1.sum += value` can overflow with finite inputs. Two observations of `f64::MAX` produce `+∞`; `rolly/src/otlp_metrics.rs` writes its IEEE-754 bits into the optional OTLP `sum` field. The protobuf is valid, but the sum is no longer a usable finite aggregate.

**Plan:** Omit the optional wire `sum` when the accumulated value is non-finite rather than clamping it or dropping the observations. Keep count, buckets, min, and max; keep finite sums, including zero, present. Preserve the public `HistogramDataPoint` shape and document the overflow behavior. Recovering a finite sum after overflow would require a separate accumulator change and is out of scope here.

**Regression:** Decode a histogram with two `f64::MAX` observations using the reference protobuf decoder: `sum` should be absent, count should be 2, and the correct bucket, min, and max should survive. Check a finite sum and a zero sum as controls.
