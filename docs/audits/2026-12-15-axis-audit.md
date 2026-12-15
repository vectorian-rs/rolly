# Rolly architecture axis audit — 2026-12-15

**Scope:** whole workspace, freshly fetched `origin/main` at `965ff6339a83e2a05123021706d59c85c89db941` (`git fetch origin main`, `git rev-parse origin/main`). Inspected and tested a temporary `git archive origin/main` extraction, not the checkout. Host: macOS/Darwin arm64, Cargo 1.99.1. No branch switch, implementation edits or CI result assumptions. The supplemental probe below was added only to the temporary copy after the stock suites.

**Decision:** Dependency direction is sound in all four builds. One public composition loses the distinction between cumulative snapshots and arbitrary metrics. Block an unconditional **“cumulative snapshots never reach disk”** claim until the supported paths are distinguished. No evidence that core needs splitting or that the managed snapshot path is broken. These results do not qualify a deployment for durability or bounded process exit.

## Findings and order of work

1. **High — composed periodic metrics can persist despite the no-spool promise.** `README.md:420,480` describes separate snapshot limits and no cumulative replay. `rolly-tokio/src/metrics_export.rs:192–209` (`spawn_metrics_loop`) produces full cumulative snapshots but calls `TelemetrySink::send_metrics`. In `exporter.rs:388–422` that means ordinary `send_data(METRICS, …)`, not `send_metrics_snapshot`. This is not just a hypothetical custom sink: `examples/tokio/src/main.rs::run_composed` passes a disk-capable exporter to the helper and uses ordinary `send_metrics` again on final collection. During an outage successive full snapshots can compete with logs/traces for space and survive restart; old points can then arrive after newer data. **Observed:** scratch test P reopened a nonempty metrics chunk. It did not measure downstream reordering or eviction. `exporter/test_replay.rs::rejected_batches_and_snapshots_are_never_spooled` instead calls the private snapshot method directly. **First:** scope README and helper docs to `init`/`start_metrics`, warn at the composed example, and add a paired outage test. If parity is intended, route the example's periodic and final metrics through a managed metrics guard with the same registry. Do not silently coalesce arbitrary sink bytes; they may be deltas or unrelated requests.
2. **Medium — replay can precede a long server-requested pause.** `README.md:480` says replay honors `Retry-After`. `rolly-tokio/src/delivery.rs:23,264–278` uses the full delay to decide whether another live attempt fits, but exports only `min(delay, 1 h)` to `exporter/worker/replay.rs::Endpoint::back_off`. A 503 requesting 7200 seconds can therefore permit probing after 3600 seconds in an otherwise quiet outage. `huge_retry_after_values_are_capped_not_overflowed` passed; the replay timing is a code trace, not a two-hour observation. **Next:** document the cap and test the handoff with a synthetic clock, or preserve representable long delays if the unconditional guarantee is required. Keep overflow protection.
3. **Low — a recording diagnostic holds a series lock across stderr I/O.** `rolly/src/metrics/instruments.rs:153–170`, `Series::record`, prints the first cardinality warning before releasing `data`. A full stderr pipe can stall unrelated existing-series updates and collection on that instrument. This weakens hot-path isolation, not the narrower promise of no HTTP or spool wait. Source evidence only; no blocked-pipe benchmark. **Follow-up:** drop the guard before the once-only warning; retain the admission decision and test concurrent overflow with an existing series.

**Qualification work:** exercise partial and invalid acknowledgments during replay, add ordinary-counter concurrent collection alongside the experimental test, then run the Collector job and measure signal-to-exit, reopen and loss under stalled I/O on each intended volume. Keep the current ownership split, sampled-out context, terminal 200 policy, per-open spool identity and separate managed snapshot slot. No file moves are warranted.

## Owners and execution traces

Paths below are relative to each crate's `src/` unless otherwise indicated. `docs/source-layout-plan.md`, workspace manifests and crate roots were the starting map. In particular, core owns *record selection and storage*, not replay timing.

### Recording → wire → scheduling

* **`rolly` alone:** `metrics/registry.rs::MetricsRegistry::counter` registers a reusable handle. `metrics/instruments.rs::Counter::add` clamps the input and dispatches to ordinary `Series::record`: deduplicate attributes, unordered hash, exact equality including collisions, update an existing entry even at the limit, otherwise admit or drop a new set. Addition saturates. `Histogram::observe` uses the same series machinery with bucket state. `metrics/striped.rs` under `experimental-striped-counter` uses a published directory, serialized admission and shared rows for bound/dynamic updates. Compare canonical identity, limits and totals after writers finish, not a simultaneous cut across writers.
* `metrics_export.rs::collect_and_encode_registry` calls `MetricsRegistry::collect` → per-instrument `snapshot` → `otlp_metrics` bytes or `None`. Totals persist from registry start; pending exemplars are consumed. No timer, subscriber or transport required. The optional exemplar hook supplies IDs, not scheduling policy.
* **Managed Tokio:** `metrics_export.rs::MetricsFlushState::spawn` → `spawn_periodic` → `collect(false)`; `guard.rs::drain` requests `collect(true)` on the blocking pool. A mutex and stopped flag prevent an older tick publishing after final collection. `send_metrics_snapshot` → `exporter/shared.rs::replace_snapshot` → `worker.rs::dispatch_one` snapshot slot: one in flight plus newest pending, separate cap, oversized replacement rejected. The next cumulative point covers earlier counts, not necessarily every gauge or exemplar. Snapshots share the metrics URL but bypass disk; `start_metrics` also removes disk configuration. The generic loop is different (finding 1).
* **Wire owner:** `rolly/{proto,otlp_common,otlp_trace,otlp_log,otlp_metrics,envelope}.rs` encode primitives, resources/scopes and signal requests. Tokio `buffer.rs::take` uses `merge_requests` for multiple payloads; core `ack.rs::parse` interprets response bytes. No HTTP, retry or consume decision here. Generated OpenTelemetry protobuf messages decoded with prost in `tests/wire_compat/` and prost comparisons in `ack::tests` provide independent checks, not just encoder round trips.

### Carrier → span → log and outbound attempts

`rolly/src/trace_context.rs::TraceContext::extract` parses W3C values, not peer trust. The application chooses headers and trusted ingress. In `rolly-tracing/src/propagation.rs`, `with_remote_parent` scopes thread-local `PENDING` to a synchronous constructor, restoring it on unwind. `otlp_layer.rs::on_new_span` → `otlp_layer/trace_context.rs::resolve_context`: a visible local parent wins; an eligible root consumes the handoff. Use `parent: None` to detach from ambient middleware. Otherwise a new root uses an explicit or generated trace ID and local sampling. Children inherit trace ID, parent edge, sampled decision and optional vendor state, with a new span ID. A missing-context marker stops attribution.

Exported sampled spans retain fields; unsampled or non-exported spans retain `SpanContext` or `Stateful`. `on_event` resolves explicit, detached or current parent; log severity/export gates can emit correlated `envelope.logs` → `send_logs` even when unsampled. Span events require trace export, event threshold and sampled span state. `on_close` converts captured data including locality flags and state to `envelope.traces` → `send_traces`; context alone produces no span.

`exemplars.rs::with_current` walks registry ancestors past filtered spans; an unsampled context stops exemplar attribution but remains valid for `current_trace_context`. `rolly-tokio/examples/async_propagation.rs` clears stale carrier fields and injects current context inside the outbound attempt. `rolly-tracing/tests/distributed_trace.rs` exercises distinct attempt parents over local TCP with opposite local sampling rates, captured sink bytes and decoded correlations, not a Collector. OTLP upload retries are separate from application attempts.

### Admission → HTTP → recovery

`rolly::TelemetrySink` returns no receipt. Tokio `exporter.rs::send_data` → `Shared::push` → `buffer.rs::push` charges queued/in-flight bytes, enforces request limits, evicts from large queues and wakes the worker. Producers take short locks, not network or disk waits; this is not lock-free and custom sinks own their behavior. `exporter/worker.rs::run` → `dispatch`/`dispatch_one` → buffer `take` and reservation → uploader → `delivery.rs::upload`. Compression, jittered retries, response and backoff share one upload deadline. Retryable cases include 429/502/503/504, selected connect failures and disconnects. Not every connect failure is immediately retried. After HTTP 200, `read_acknowledgment` bounds the body at 64 KiB and calls `parse_ack`; a stalled body is unconfirmed, not a reason to resend.

| Outcome | Live ordinary payload | Existing disk chunk |
|---|---|---|
| 200 accepted, warning or partial rejection | Terminal; accepted request stats, diagnostics for warning/partial | `Taken`: consume, including partial |
| 200 malformed, oversized or incomplete | Terminal, failed stats, no spill | `Taken` for replay policy only: consume |
| 400/413 | `Refused`, no spill | Reduce merged limit and retry; consume refused singleton |
| Deadline/disconnect before response | `Unanswered`, eligible to spill | Keep, shrink merged request, back off |
| Unavailable/transient after attempts | `Down`, spill if enabled; later held-back batches can go straight to disk | Keep; per-signal probe/backoff |
| Other failure e.g. 401/TLS | No spill, not evidence of outage | Keep and back off without suppressing new live traffic |

`spooler.rs::Spooler` serializes blocking `Spool::open`/append/read/consume work; waiting for its permit is outside the operation timeout. `exporter/worker/replay.rs::start_due` schedules per-signal oldest-first replay; `replay` derives settlement from verdict and record count; `finished` adjusts pacing/hold-back. Core `rolly/src/spool.rs` and `spool/fs.rs` own directory locking, segments, rotation, retention and recovery. `Spool::consume` checks open-spool identity, sequence lookup, signal and current start offset before advancing. Stale chunks cannot advance reopened or already advanced data. Recovery may repeat a partially consumed segment; disconnects can duplicate, and retention, corruption, failed writes or abrupt exit can lose data. No fsync guarantee. Failure counts, payload drops and successful durable writes are not interchangeable.

### Startup, global state and lifetime

* `rolly-tokio/src/exporter.rs::start_checked` validates `Prepared` configuration then `probe.rs::check_all` checks configured URLs with empty exports. Startup defaults to 10 s for probing; HTTP 200 is a status check, not an acknowledgment, nonempty smoke test or disk-readiness test. Worker spool open is separate. Uploads default to 10 s each; shutdown defaults to **5 s total async drain** (`rolly/src/config.rs`).
* `init.rs::init` builds the sink/layer, sets the global subscriber and attempts `LogTracer` without replacing an existing logger. Shutdown does not uninstall it. Alternatively `rolly_tracing::build_layer` leaves installation to the caller. `examples/cli` supplies a sink; `examples/tokio` chooses global or composed startup and reads demo settings. Credentials, trust, readiness/fallback and process lifetime belong to the application.
* `Exporter::flush` waits for control capacity and a worker sequence barrier, already running jobs and at most one additional snapshot; it does not force backlog replay, guarantee acceptance or bound the caller's wait by shutdown timeout. `TelemetryGuard::shutdown` aborts periodic tasks, attempts final collection and calls `shutdown_at` with the same deadline. Inside Tokio, Drop schedules only; outside, a helper thread drives a bounded attempt. Await shutdown before runtime teardown. Started blocking jobs can outlive cancellation and hold the directory lock; process exit has no equivalent bound.
* Production searches (`rg` over `rolly*/src` for `env::`, `static`, `cfg`, `__private`, blocking and global installation calls, excluding test modules) found `subscriber.rs::build_layer` reads `RUST_LOG` for stderr, not OTLP thresholds. Core globals: registry and exemplar source `OnceLock`s, atomic drop count, thread-local ID RNG and envelope scratch; experimental stripe assignment uses an atomic and TLS. Tracing adds scoped parent TLS and a once-only ID failure warning. `OtlpLayer::new` registers the exemplar callback even in composed use. No claim about transitive environment reads. Linux-only USE polling reads `/proc/self/stat{,m}` synchronously; periodic collection also runs inline. Spool filesystem lock retries sleep; Tokio offloads spool operations, gzip and final collection. These are distinct from admission.
* `rolly::__private` bridges resource identity, value types, envelopes, context/ID helpers, acknowledgment parsing, merge and drop accounting to version-pinned sibling crates. Not a stable extension surface. `_bench` exposes test/benchmark internals, not production admission. Default Tokio `tracing` gates `init` and layer re-exports; transport still uses tracing diagnostics and suppression. Tokio re-exports selected core types and `spool::SpoolConfig`, not the complete storage API.

## Evidence and compatibility matrix

All local rows refer to the SHA and platform above. `cargo tree -e normal -p <package> --prefix depth` for `rolly`, `rolly-tracing`, `rolly-tokio`, and `rolly-tokio --no-default-features` showed:

| Build | Normal dependency evidence |
|---|---|
| Core | Direct crc32c, libc (Unix), rand, url; no Tokio, tracing subscriber, reqwest or prost |
| Composed tracing | Core, serde_json, tracing, tracing-subscriber; no Tokio/HTTP client |
| Default Tokio | Core, reqwest/hyper, Tokio, bytes, flate2, httpdate, rand, tracing plus rolly-tracing, tracing-log and subscriber |
| Transport only | Retains HTTP, Tokio and tracing; no rolly-tracing, tracing-log or tracing-subscriber in observed normal tree |

Commands run in the archive; IDs identify evidence below. Counts are per invocation/target, not unique tests. Defaults unless indicated. Dev dependencies can enable `_bench` on core; normal trees and checks, not test graphs, establish shipping boundaries.

```text
B  cargo check --workspace                                             pass
   cargo check -p rolly-tokio --no-default-features                     pass
W  cargo test -p rolly --features _bench --test wire_compat --test w3c_interop   16 + 1 pass
C  cargo test -p rolly --lib                                            188 pass
   cargo test -p rolly --lib --features experimental-striped-counter     188 pass
S  cargo test -p rolly --features experimental-striped-counter --test striped_counter   8 pass
D  cargo test -p rolly-tracing --test distributed_trace                  2 pass
F  cargo test -p rolly-tracing --lib --test remote_scope --test otlp_filter   37 + 2 + 6 pass
   cargo test -p rolly-tracing --test sampling_zero_rate --test remote_event_interest   1 + 1 pass
T  cargo test -p rolly-tokio --lib                                      87 pass
   cargo test -p rolly-tokio --lib --no-default-features                87 pass
L  cargo test -p rolly-tokio --test shutdown_flush --test init_and_guard 10 + 7 pass
R  cargo test -p rolly-tokio --test collector_roundtrip                  3 ignored
P  cargo test -p rolly-tokio --test audit_probe --test propagation       1 scratch + 1 stock pass
```

P is supplemental, not a checked-in target. Reproduce `generic_loop_spools`: bind loopback, return 200 for the empty startup probe then close listener; `start_with_limits` with metrics URL only, fresh absolute spool directory and 1 s export timeout. Increment a global counter, run `spawn_metrics_loop` at 20 ms with an `Arc` of the exporter clone for 130 ms, abort the loop, await exporter shutdown, reopen `Spool`, assert `read(Signal::Metrics, 1048576)?.0` contains nonempty bytes. Initial scratch attempts used the wrong read tuple and a disallowed `..` path; corrected before the passing run. This checks persistence, not receiver semantics.

**I** implemented, **B** built, **T** behavior exercised, **Q** qualified on a representative deployment. Y = yes; NT = not tested/observed at that level; N/A = not applicable. A build of shared branches does not imply a scenario ran. No external qualification inferred.

| Combination | I | B | T | Q | Evidence and limits |
|---|---|---|---|---|---|
| Core only / composed layer | Y | Y | Y | N/A | B,C,W / D,F; W also exchanges headers with OpenTelemetry SDK |
| Default / transport-only Tokio | Y | Y | Y | NT | B,T both; L default only; global init N/A without tracing |
| Local parent, sampled / unsampled, no vendor state | Y | Y | Y | N/A | F nested spans, exemplars, zero-rate logs; not every assertion in one exchange |
| Remote and subsequent local parent, sampled / unsampled, state present | Y | Y | Y | N/A | D opposite-rate retries, logs, edges, exemplar gating; P interleaving |
| Remote sampled, state absent | Y | Y | Y | N/A | F remote event interest only |
| Remote unsampled, state absent | Y | Y | NT | N/A | No isolated end-to-end case credited |
| Filtered ancestors and nested handoff | Y | Y | Y | N/A | F `otlp_filter`, `remote_scope`, exemplar fallback |
| Ordinary metrics, serial recording/collection | Y | Y | Y | N/A | C,W cardinality, identity, aggregation and wire |
| Ordinary counter, racing recording/collection | Y | Y | NT | N/A | No focused racing snapshot test credited |
| Experimental counter, racing recording/collection | Y | Y | Y | N/A | S concurrent snapshots, writer exit, binding/admission; no instantaneous equivalence claim |
| Live healthy / rejected / unavailable | Y | Y | Y | NT | T local HTTP stubs, startup and admission tests |
| Live warning / partial / unconfirmed | Y | Y | Y | NT | T `sends_once_whatever_the_acknowledgment_says`, stalled body and stats tests |
| Disk healthy / 400,413 / unavailable / 401 | Y | Y | Y | NT | T `test_replay` split, hold-back, restart, retention of refused credentials; temp disk |
| Disk partial / unconfirmed 200 | Y | Y | NT | NT | Shared verdict traced; no direct replay-to-consume test credited |
| Managed snapshot / generic loop during outage | Y | Y | Y | NT | T private slot vs P public loop; different outcomes |
| macOS storage and lifecycle | Y | Y | Y | NT | C open identity/recovery; T stuck disk simulations; L lifecycle on local host |
| Linux storage and lifecycle | Y | NT | NT | NT | CI `test` configured; Linux USE path not run here |
| Windows core storage / Tokio lifecycle | Y | NT | NT | NT | CI `spool-windows` runs only core `--lib spool`; no Windows lifecycle evidence |
| Real Collector / production volume and process exit | Y | Y | NT | NT | R compiled only; no deployment run |

`.github/workflows/ci.yml` defines Ubuntu `check`, `test`, `wire-compat` and `collector-roundtrip` (Collector contrib 0.147.0, `--ignored` plus example validation), and Windows spool coverage. No macOS job observed. `deny.yml` checks dependencies; `exporter-models.yml` runs model checks, not the Rust worker. Workflows inspected, not executed or verified green. No fuzz campaign, formal proof, full workspace test sweep, live external Collector, or real termination-grace measurement claimed.
