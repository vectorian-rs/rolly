# Verification

Formal verification, fuzz testing, and property-based testing for rolly.

Run the commands below from `rolly/` unless a section changes directory. These artifacts cover bounded properties, not all behavior of the current implementation. The exporter models cover the current byte-budgeted buffer/control and spool/replay protocols, with explicit abstraction boundaries. A path-filtered Exporter Models workflow checks all three TLA+ modules. Fuzzing and Kani remain separate activities; do not infer that every change has been checked by all tools.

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
| `specs/spool_replay.tla` | `rolly/src/spool.rs`, `rolly-tokio/src/spooler.rs`, `src/exporter/worker/replay.rs`, `src/delivery/{outcome,retry}.rs` | Segment retention, oldest-first per-signal reads, merge/split/consume rules, independent probes and hold-back, disk disable, restart/duplicate replay |
| `specs/metrics_registry.tla` | `rolly/src/metrics/registry.rs`, `src/metrics/instruments.rs` | Registration races, cached writes, cardinality, warning safety, cumulative collection and exemplar consumption |

The exporter model replaces the old bounded MPSC data-channel model. Memory/control and spool/replay are checked separately, not as a proved composition. See [source mapping, assumptions, and limitations](specs/exporter-model.md) before interpreting a successful check.

#### exporter.tla

- **ByteBounded / FlightBounded:** queued charged bytes plus live reservations stay within the memory budget; reservations use at most half.
- **DataConservation:** each ordinary payload is queued, reserved, taken, failed, dropped, or handed to disk, without overlapping dispositions. `Taken` is the code's verdict, not a delivered-item count.
- **SnapshotBounded / SnapshotConservation / NoSnapshotSpill:** at most one bounded snapshot is pending and one uploading; superseded snapshots retire intentionally and never enter the spool.
- **WithinBarrier / DrainSafety:** no active ordinary payload during a drain is at or beyond the captured barrier; the flush acknowledgment has no pre-barrier queue remaining; graceful shutdown closes ingress and waits for jobs. Disk backlog need not be empty.
- **FlushCompletes / ShutdownTerminates:** checked for finite modeled inputs with weakly fair scheduling and eventual completion/deadline of each job, including failed I/O.

#### spool_replay.tla

- **DiskBounded / RecordConservation:** segment byte budget includes consumed prefixes until deletion; each input batch has a current disposition. Replay copies may overlap retained or evicted records.
- **NoPrematureConsume:** only `Taken`, or a single-record `Refused`, authorizes consume; a merged refused/unanswered request splits rather than discards.
- **ReplayProtocol / ReplayBounded:** FIFO segment reads, no replay start with an outstanding logical wait, one replay per signal, merge-limit halving, and replay-only backoff for `Failed` without holding back live sends.
- **DrainCompletes:** existing replay jobs finish without starting new replay during a drain; checked with no concurrent restart.
- **HealthyReplayProgress:** conditional eventual retirement with fair jobs, no disk errors/restarts/drain, and only `Taken` outcomes. No unconditional delivery liveness is claimed.
- **NoDuplicateDelivery is deliberately not an invariant.** Negative/witness checks require a counterexample: recovery can replay acknowledged data, including partially consumed segments whose in-memory offsets reset on restart.

#### metrics_registry.tla

Two writers race to get the same ordinary counter by name, then record through cached handles. A read miss can race another miss before the write-locked entry recheck. Recording takes only the series mutex; collection holds the registry read lock while obtaining that mutex. The warning step represents the once-only overflow diagnostic **after** releasing the series lock.

- **RegistrationUnique / SeriesExclusive:** returned handles agree with the winning entry. Each process's control state agrees with mutex ownership, including a collector blocked behind a writer.
- **CardinalityBounded / AdmissionCorrect / WarningSafety:** existing series remain writable at capacity; new series beyond the limit are rejected. Compare stored counts with accepted unit increments and check that warning attempts do not own the mutex or emit twice.
- **SnapshotCorrect:** each per-key cumulative snapshot matches accepted increments at copy time, does not decrease, and returns the latest fresh exemplar only once. Every modeled update supplies a fresh exemplar; this does not cover updates without exemplars.
- **AllComplete:** finite writers and scans finish under weak fairness. Only successful termination has an explicit self-loop. TLC deadlock checking stays enabled.

The standard registry profile uses two writers × two operations, two keys, a one-series limit and two scans. The extended profile increases to three operations per writer and admits both keys. These bounds do not check arbitrary numbers of readers, multiple metric kinds, global snapshot atomicity, overflow arithmetic, striped storage, actual stderr behavior or OS scheduling.

### Running TLC

All three modules are handwritten TLA+, not PlusCal. Run **from the workspace root** with mise (Bun 1.3.10, Temurin 21) and the pinned TLC 2.19 jar. Download once, or set `TLA2TOOLS_JAR` to an existing copy. The Bun runner verifies the SHA-256 before launching Java.

```bash
mkdir -p ~/bin
curl -fL -o ~/bin/tla2tools.jar \
  https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar

mise run tla:verify                    # 10 positive profiles + mutations + witnesses
mise run tla:check                     # positive profiles only
mise run tla:check -- exporter_snapshot # single profile, no .cfg suffix
mise run tla:mutations                 # named invariant failures required
mise run tla:witnesses                 # reachability via negated invariants
mise run tla:extended                  # additional registry bounds
mise run tla:report                    # latest default verify report for HEAD
```

Without mise, use `bun rolly/verification/check_models.ts verify --jar ~/bin/tla2tools.jar --workers 2` with Java on PATH. The runner isolates TLC state and mutations in temporary directories. It requires successful exit and TLC completion for positives, or invariant-violation exit 12 **and the named invariant** for negatives. Only negatives omit temporal properties. A witness counterexample shows reachability, not a bug. See the [case definitions](model_cases.ts) and [exporter profile matrix](specs/exporter-model.md#checked-profiles).

Evidence goes to `target/verification/<HEAD>/<timestamp>-<mode>/` or an explicit `--log-dir DIR`. Preserve the logs, `report.md` and `summary.json` together. The summary records the revision, dirty flag, tool versions, jar hash, applied configuration, model hash, outcome, duration and state counts. Use a clean checkout for revision-specific release evidence; do not aggregate partial negative searches into positive state totals.

### Coverage matrix

| Contract | Checked property | Mutation or witness | Related Rust test (not run by TLC) |
|---|---|---|---|
| Drain only earlier ordinary payloads | WithinBarrier | flush-barrier, post-barrier | a_barrier_limits_a_drain_to_earlier_payloads |
| One uploading snapshot even with two slots | SnapshotBounded | snapshot-parallel, snapshot-overlap | a_panicking_snapshot_upload_releases_the_slot (release path) |
| Failed snapshots bypass disk | NoSnapshotSpill | snapshot-spill, snapshot-outage | rejected_batches_and_snapshots_are_never_spooled |
| Replay cannot start during the modeled wait | ReplayProtocol | early-replay, waiting-backlog | replay_honors_long_retry_after_without_overflowing (deadline calculation) |
| Racing registration and collection | RegistrationUnique, SeriesExclusive | registration-race, bypass-mutex, collector-contention | separate implementation stress coverage needed |
| Admission and once-only warning | CardinalityBounded, AdmissionCorrect, WarningSafety | over-admit, drop-existing, lost-update, repeat-warning | concurrent_overflow_preserves_existing_series |
| Per-series cumulative counts and fresh exemplars | SnapshotCorrect | repeat-exemplar, exemplar-consumed | exemplar_resets_on_collect |

The [Exporter Models workflow](../../.github/workflows/exporter-models.yml) runs the standard suite on changes to metrics, Tokio, spool or verification paths and preserves evidence even on failure. Scheduled and manual runs also exercise the extended bounds. For release review run both `tla:verify` and `tla:extended` on the release revision. This is separate from publication, Kani, fuzzing and Rust CI.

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

The metric hash harnesses call the production `attrs_hash_unordered`. The no-panic proof covers 0–3 pairs with independently chosen ASCII keys and values of 0–3 bytes. The order-independence proof checks that swapping two pairs leaves the hash unchanged for all two-byte ASCII keys and values. Neither proof covers arbitrary-length strings or claims that the hash is collision-free.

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
