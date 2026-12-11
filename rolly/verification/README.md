# Verification

Formal verification, fuzz testing, and property-based testing for rolly.

Run the commands below from `rolly/` unless a section changes directory. These artifacts cover bounded properties, not all behavior of the current implementation. The exporter models cover the current byte-budgeted buffer/control and spool/replay protocols, with explicit abstraction boundaries. A path-filtered Exporter Models workflow runs the current exporter TLC profiles. Fuzzing, Kani, and registry-model checking remain separate activities; do not infer that every change has been checked by all tools.

## Overview

| Tool | What it verifies | Artifacts |
|------|-----------------|-----------|
| TLA+ | Byte budgets, flush/shutdown, spool/replay, and registry locks | `specs/*.tla` |
| Kani | Protobuf encoding, trace IDs and sampling, metric hashing and buckets | [`proto`](../src/proto/kani_proofs.rs), [`trace_id`](../src/trace_id/kani_proofs.rs), [`metrics`](../src/metrics/kani_proofs.rs) |
| cargo-fuzz | Crash/panic freedom under arbitrary inputs | `fuzz/fuzz_targets/*.rs` |
| proptest | Protobuf field encoding, trace-ID parsing, and encoding/merging OTLP requests | [`proto/tests.rs`](../src/proto/tests.rs), [`trace_id/tests.rs`](../src/trace_id/tests.rs), [`envelope/test_properties.rs`](../src/envelope/test_properties.rs) |

## TLA+ Specifications

Bounded models of the current exporter protocols and the metrics registry. These are executable abstractions, not a mechanically checked refinement of the Rust implementation.

### Specifications and checked properties

| File | Current source correspondence | Properties |
|------|-------------------------------|------------|
| `specs/exporter.tla` | `rolly-tokio/src/buffer.rs`, `src/exporter/shared.rs`, `src/exporter/worker.rs` | Charged-byte budget including reservations, half-budget flight cap, largest-signal/FIFO eviction, batching, separate snapshot slot, flush barrier and graceful shutdown |
| `specs/spool_replay.tla` | `rolly/src/spool.rs`, `rolly-tokio/src/spooler.rs`, `src/exporter/worker/replay.rs`, `src/delivery.rs` | Segment retention, oldest-first per-signal reads, merge/split/consume rules, independent probes and hold-back, disk disable, restart/duplicate replay |
| `specs/metrics_registry.tla` | `rolly/src/metrics/registry.rs`, `src/metrics/instruments.rs` | RwLock/mutex hierarchy, concurrent read/write/collect |

The exporter model replaces the old bounded MPSC data-channel model. Memory/control and spool/replay are checked separately, not as a proved composition. See [source mapping, assumptions, and limitations](specs/exporter-model.md) before interpreting a successful check.

#### exporter.tla

- **ByteBounded / FlightBounded:** queued charged bytes plus live reservations stay within the memory budget; reservations use at most half.
- **DataConservation:** each ordinary payload is queued, reserved, taken, failed, dropped, or handed to disk, without overlapping dispositions. `Taken` is the code's verdict, not a delivered-item count.
- **SnapshotBounded / SnapshotConservation / NoSnapshotSpill:** at most one bounded snapshot is pending and one uploading; superseded snapshots retire intentionally and never enter the spool.
- **DrainSafety:** the flush acknowledgment has no pre-barrier queue remaining; graceful shutdown closes ingress and waits for jobs. Disk backlog need not be empty.
- **FlushCompletes / ShutdownTerminates:** checked for finite modeled inputs with weakly fair scheduling and eventual completion/deadline of each job, including failed I/O.

#### spool_replay.tla

- **DiskBounded / RecordConservation:** segment byte budget includes consumed prefixes until deletion; each input batch has a current disposition. Replay copies may overlap retained or evicted records.
- **NoPrematureConsume:** only `Taken`, or a single-record `Refused`, authorizes consume; a merged refused/unanswered request splits rather than discards.
- **ReplayProtocol / ReplayBounded:** FIFO segment reads, one replay per signal, merge-limit halving, and replay-only backoff for `Failed` without holding back live sends.
- **DrainCompletes:** existing replay jobs finish without starting new replay during a drain; checked with no concurrent restart.
- **HealthyReplayProgress:** conditional eventual retirement with fair jobs, no disk errors/restarts/drain, and only `Taken` outcomes. No unconditional delivery liveness is claimed.
- **NoDuplicateDelivery is deliberately not an invariant.** Negative/witness checks require a counterexample: recovery can replay acknowledged data, including partially consumed segments whose in-memory offsets reset on restart.

#### metrics_registry.tla

- **RwLockInvariant:** write-lock excludes all readers; readers coexist.
- **LockOrdering:** instrument mutexes only held while registry read-lock is held.
- **CollectorCompletes / WritersComplete:** collect and writers eventually finish under the model's fairness assumptions.

### Prerequisites and repeatable exporter checks

Use Java, Python 3, and `tla2tools.jar` (validated with TLC 2.19, release `v1.7.4`). Download once; no network access is needed during checking:

```bash
mkdir -p ~/bin
curl -fL -o ~/bin/tla2tools.jar \
  https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar

# From rolly/; all eight profiles, mutations, and reachable-behavior checks:
python3 verification/check_exporter_models.py \
  --jar ~/bin/tla2tools.jar --negative-checks --log-dir /tmp/rolly-tlc-logs

# Optional focused rerun:
python3 verification/check_exporter_models.py \
  --jar ~/bin/tla2tools.jar --case exporter --case spool_replay
```

The runner uses temporary directories for TLC state, fails on unexpected results, and retains logs when requested. Its negative checks must detect deliberately removed flight caps, early drain acknowledgment, premature merged consume, and live hold-back after a replay-only failure. Witness checks must reach memory eviction, overlapping pending/uploading snapshots, splitting, eviction while replay is in flight, partial consumption, and duplicate delivery. An expected counterexample is a successful *test of the model*, not a passing safety invariant.

For direct TLC invocation:

```bash
cd verification/specs
java -cp ~/bin/tla2tools.jar tlc2.TLC exporter.tla -config exporter.cfg -workers auto
java -cp ~/bin/tla2tools.jar tlc2.TLC spool_replay.tla -config spool_replay.cfg -workers auto
java -cp ~/bin/tla2tools.jar tlc2.TLC metrics_registry.tla -config metrics_registry.cfg -workers auto
```

The VS Code "TLA+ Nightly" extension can also run TLC. The Rust `tla-checker` is an alternative for the registry model; the new exporter profiles and temporal properties have been validated with TLC, not that alternative engine.

### Translation and model sizes

`exporter.tla` and `spool_replay.tla` are hand-written TLA+; do **not** run the PlusCal translator on them. Only the registry file retains a PlusCal algorithm:

```bash
java -cp ~/bin/tla2tools.jar pcal.trans metrics_registry.tla
```

The eight exporter/replay configurations cover small, explicit bounds: 1–3 signals, 3–4 ordinary payloads or 2–3 spool records, up to 3 snapshots, 1–2 ordinary job slots, and 0–1 restarts. Costs are scaled byte units, not production capacities. Boundary profiles exercise oversized/empty bodies and a zero replay merge limit. See [the profile matrix](specs/exporter-model.md#checked-profiles) for exact scope. The registry configuration remains two writers and two instruments.

The dedicated [Exporter Models workflow](../../.github/workflows/exporter-models.yml) runs all eight profiles and negative checks for changes to exporter source, spool source, or verification artifacts. It pins the TLC jar by release and SHA-256 and uploads logs, including expected counterexamples. Ordinary Rust workspace CI does not run Kani, fuzzing, or the registry model. Keep source correspondence and model configurations current when changing these protocols, and retain implementation tests for details abstracted away.

## Fuzz Testing

3 fuzz targets using `cargo-fuzz` / `libfuzzer`:

| Target | What it tests |
|--------|--------------|
| `fuzz_encode_trace` | OTLP trace protobuf encoding with arbitrary spans/attributes |
| `fuzz_encode_logs` | OTLP log protobuf encoding with arbitrary log records |
| `fuzz_hex_to_bytes_16` | Hex decoding with arbitrary 32-char inputs |

### Running

```bash
# List targets
cargo fuzz list --fuzz-dir verification/fuzz

# Run a target (runs until interrupted)
cargo fuzz run --fuzz-dir verification/fuzz fuzz_encode_trace

# Run with a time limit
cargo fuzz run --fuzz-dir verification/fuzz fuzz_encode_trace -- -max_total_time=60
```

## Kani Model Checking

Each module declares `#[cfg(kani)] mod kani_proofs;`. Its harnesses use CBMC to check bounded properties of the implementation. The optional mise task pins Kani 0.68.0, whose Rust 1.100 nightly supports the workspace minimum of 1.99.1. Kani sets up its own toolchain on first use; ordinary builds and `mise run verify` do not require it.

At `ce2282e` on macOS arm64, Kani 0.68.0 verified all 15 protobuf and trace-ID harnesses and 3 of 5 metrics harnesses. `attrs_hash_no_panic` and `attrs_hash_order_independent` failed unwinding assertions in the harnesses’ ASCII-input setup loops: the loops traverse 18 and 8 bytes respectively, but both harnesses specify `#[kani::unwind(5)]`. The hash properties remain unproved; these failures are not counterexamples to the hash implementation.

### Running

```bash
# From the workspace root: install the verifier on first use and run all proofs.
mise run kani

# Run a single harness with the same verifier.
mise run kani -- --harness encode_varint_no_panic
```

## Property-Based Tests (proptest)

The property tests belong to the library unit-test target; no extra Cargo feature or integration target is needed.

### Running

```bash
# Run the modules containing property tests (including their ordinary unit tests):
cargo test -p rolly --lib -- proto::tests:: trace_id::tests:: envelope::test_properties::
# Or run the entire core unit suite:
cargo test -p rolly --lib
```
