# Borrow tracing log bodies and attributes during OTLP encoding

Draft experiment based on #80 (`60a27f8`); independent of the batch merger experiment.

Encode the message as `&str` and attributes as a slice; the visitor keeps ownership for any sampled span event. Message-less logs can borrow static metadata instead of allocating a String. Formatted messages still own their text. The attribute container remains Vec; SmallVec stays dev-only.

Run `cargo bench --locked -p rolly-tokio --bench production_path -- logs_only --sample-size 20`. The same added workload was run on the base before editing the encoder and then on the prototype. One iteration emits two INFO events (one message-less and one formatted) through the real subscriber, queue and exporter to the harness's loopback HTTP receiver. Time covers the application thread, not delivery latency. Allocations (including reallocations) are counted on that thread in a separate fixed run.

| Case | Time before | Time after | Allocations before | Allocations after |
|---|---:|---:|---:|---:|
| Two log events | 708 ns | 697 ns | 7 | 6 |

151 delivered body bytes per iteration in both fixed runs; no reported drops. Criterion did **not** detect a significant timing change (p=0.69). This demonstrates an allocation saving, not a latency improvement. No production Collector/load test was run.

Verified tracing tests, an exact owned-versus-borrowed wire test (empty, ASCII and UTF-8 bodies with attributes and IDs), and strict Clippy for the production-path benchmark.
