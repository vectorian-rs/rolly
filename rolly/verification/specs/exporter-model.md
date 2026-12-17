# Current exporter models: correspondence and limits

`exporter.tla` replaces the historical bounded MPSC data-channel model. The production exporter uses a shared byte-budgeted buffer plus a separate MPSC **control** channel; the benchmark/test transport still has a data channel, but is not modeled here.

Two bounded state machines cover the current protocol at complementary abstraction levels. **They are checked separately, not a proved composition or a mechanically checked refinement of the Rust code.** A passing check establishes the configured properties of these models, not lossless delivery or arbitrary-size implementation correctness.

## Source correspondence

Paths below are relative to the workspace root. Source correspondence reviewed against `6b8d363` (Rolly 1.0.0 implementation). These are models, not generated from the source.

| Model action/state | Implementation | Modeled behavior |
|--------------------|----------------|------------------|
| `Push`, `Largest`, `Trim` | `rolly-tokio/src/buffer.rs`: `Buffer::push` | Charge body bytes plus fixed overhead; reject a single charge over half the budget or a closed buffer; evict the oldest entry from the signal with the largest queued-byte total. Ties prefer the incoming signal, then the largest signal index, matching `max_by_key`. |
| `TakeData`, `Eligible`, `FlightBytes` | `Buffer::take`, `Reservation::drop` | Take a FIFO prefix, bounded by batch size, optional barrier, and remaining half-budget flight room. Keep the reservation through upload **and** a possible disk append. Release it on completion, before a finished JoinSet job is reaped. |
| `Tick`, `ready`, job slots, `Reap` | `rolly-tokio/src/exporter/worker.rs`: `run`, `dispatch`, `dispatch_one`, `finished`; `exporter/worker/upload.rs`: `spawn_upload` | Timer enables partial batches; full batches need no timer. Ordinary jobs, including snapshots and held-back appends, use the configured concurrency slots; completed-but-unjoined jobs still occupy a slot. |
| `ReplaceSnapshot`, `TakeSnap`, `snapRetired` | `rolly-tokio/src/exporter/shared.rs`: `SnapshotSlot::replace`, `Shared::take_snapshot`, `SnapshotHold::drop` | Separate per-snapshot byte limit; at most one pending and one uploading. Replacement intentionally coalesces the old pending snapshot. Snapshots share the metrics endpoint, use ordinary job slots, and are never spooled. |
| `RequestFlush`, `Receive`, `barrier`, `takeSnapshot`, `Acknowledge` | `Exporter::flush`, `Worker::run`, `Worker::drain` | Capture the barrier when the worker receives a command, not when the caller requests it. A flush can overlap later producer sends but only dispatches pre-barrier ordinary payloads. Take at most one additional snapshot per drain. Close ingress on shutdown; wait for jobs before acknowledging. |
| `Upload`, `AppendDone`, `holdBack` | `Worker::dispatch_one`, `rolly-tokio/src/delivery/outcome.rs`: `Outcome::verdict`, `Verdict::spillable` | Live `Down`/`Unanswered` can spill; held-back batches go to disk without HTTP. Keep the memory reservation until the append ends. Losing a held-back batch is a drop, whereas a failed append after a failed HTTP request is a failed delivery. |
| `AppendRecord`, `Trim`, `DiscardSegment` | `rolly/src/spool.rs`: `append`, `expire`, `delete`, rotation | Append batch records to per-signal segments, including writes already in progress when a drain starts. Size retention deletes the globally oldest segment, including one used by an in-flight replay. Consumed prefixes still occupy disk bytes until the whole segment is deleted. |
| `StartReplay`, `chunkSegment`, `chunkStart` | `Spool::read`, `exporter/worker/replay.rs`: `DiskReplay::start_due` | Read the oldest segment of a signal, close it for future appends, merge a prefix within the replay body limit. Always return at least one record; limit zero means exactly one. Each signal has its own replay slot, outside ordinary concurrency and the live buffer budget. |
| `Split`, `Settled`, `Upload`, `Consume`, `Report` | `exporter/worker/replay.rs`: `replay`, `Spool::consume` | `Taken` settles the chunk. A single-record `Refused` settles it, but a merged `Refused` or `Unanswered` keeps it and halves the body merge limit. Other failures retain it. Consume checks segment identity and starting offset, so a segment evicted during upload makes consume a no-op, not another drop. |
| `wait`, `delay`, `holdBack`, `LiveReport`, `ResetEmpty` | `Endpoint::back_off`, `DiskReplay::finished` | Replay failure doubles a bounded probe delay and honors a bounded abstract `Retry-After`. A concurrent live failure does not double it again. `Down`/`Unanswered` hold live batches back; replay-only `Failed` waits without holding live sends. A live answer clears an outage but not an independent replay-failure backoff. Empty spools reset probes/merge limits. |
| `DiskError`, `Restart` | `rolly-tokio/src/spooler.rs`: disabling I/O; `Spool::open`, `Spool::recover` | Disabled disk stops new appends/reads but retained files can recover after a restart. Volatile replay/probe state is reset. **Partial consume offsets are in memory only:** recovery resets retained segment offsets to zero and can replay previously consumed prefixes. |
| `BeginDrain`, `EndDrain` | `Worker::drain` | Do not start new replay during a drain; finish existing replay jobs. Acknowledgment does not require the durable spool to be empty. |

## What the bookkeeping means

- **Memory costs are charged-byte units**, including the fixed per-payload overhead. `PayloadCosts` can differ; this is not a renamed item-capacity channel. Sequence identities order accepted payloads. Rejected sends leave gaps in the abstract ordering; the resulting barrier cut is equivalent even though Rust increments its sequence only for accepted sends.
- `DataConservation` partitions ordinary payload identities into queue, active reservation, dropped, failed, `Taken`, or handed-to-disk. The disk handoff is terminal only in the memory model. In the replay model, **one record is one batch** from that handoff, potentially containing many payloads.
- `Taken` is the actual verdict category: it includes warnings, partial rejections, and unconfirmed HTTP-200 acknowledgments. It is not a count of successfully delivered items.
- `OnDisk` means **unconsumed** records, not all physical bytes. A partially consumed segment still occupies its full framed-byte cost. `consumed` records in a retained segment become unconsumed again on restart; deleted complete segments do not.
- Replay bodies are copies. They can overlap unconsumed records, records deleted for retention while replay runs, or data the collector already saw. Delivery and drop observations may overlap. The model intentionally does not assert delivery conservation or exactly-once delivery.
- `NoDuplicateDelivery` is a witness-only assertion: its required counterexample demonstrates a supported failure mode, not a defect in the model.

## Fairness and environment assumptions

The safety checks quantify over all reachable interleavings within each supplied finite configuration. No state constraints or symmetry reductions prune the graph. Configurations disable TLC's deadlock diagnostic because stopped/quiescent states are legitimate; temporal properties still require their explicit progress obligations.

The memory model uses weak fairness for timer wakeups, command receipt/acknowledgment, dispatch, upload completion, append completion, and reaping. HTTP and disk operations eventually return an outcome, including timeout/failure; the model does not require the collector or disk to succeed. Its input identities are finite, so the checked flush/shutdown properties are **not an unbounded live-producer theorem**. It models one non-cancelled flush followed by one graceful shutdown; receipt may race with sends.

The replay model uses weak fairness for probes/ticks and each replay's completion, consume, and report. Safety profiles allow arbitrary verdicts and disk failure. They do **not** promise eventual delivery during persistent outage, disk disable, authentication failure, or endless restarts. `HealthyReplayProgress` is checked separately with only `Taken` results, no disk errors, no restart, no drain, and finite input. `DrainCompletes` is checked in a profile without concurrent restart, since restart can abandon that worker's drain.

## Abstraction boundaries

These are intentional limits, not verification claims:

- The two models do not share a single global execution. The memory model checks live reservation ownership through disk handoff; the replay model checks retention and replay thereafter. The ordinary-concurrency bound excludes replay, and the replay model separately allows one replay per enabled signal. A future composition/refinement proof would have to connect these explicitly.
- All modeled signal endpoints are configured. URL/HTTP construction, retries within one deadline, ACK protobuf parsing, TLS, compression, authentication, and actual network buffers are abstracted to the implementation's five verdicts. HTTP 200's ambiguous acceptance and uncertain duplicate delivery are not made reliable by the abstraction.
- Scheduler selection overapproximates the worker's round-robin policy, using fairness rather than its exact cursor. Control-channel capacity, multiple queued callers, cancelled flush commands, oneshot cancellation, worker panic/runtime destruction, and abrupt in-memory loss are outside the graceful control model. The shutdown properties are eventual completion, **not an overall wall-clock drain deadline**.
- Memory limits are the documented accounting limits, not process RSS. Transient batch copies, Vec/Bytes allocator behavior, replay request bodies, and separately bounded snapshots are not charged to `ByteBounded`.
- Disk operations are atomic at completed-operation boundaries, matching serialized `Spooler` operations. Exact blocking-pool scheduling, timed-out operations that complete later, filesystem syscalls, symlink/ownership checks, lock exclusion, torn-record parsing, non-fsynced writes, and machine power loss are not modeled. `DiscardSegment` overapproximates age/corruption loss of a segment; it does not prove the byte-level recovery parser or permission enforcement.
- Rotation after a small record count abstracts the implementation's size/time trigger. Retention uses whole segments, not an item-count ring. Probe delays and `Retry-After` use scaled logical ticks, not production seconds; `WaitMax` bounds the environment in these profiles. Empty-spool resets are separately interleavable in the replay abstraction. The memory model overapproximates outage hold-back independently of replay feedback.
- Payload/record identities abstract successful input to these layers. Exact OTLP item counts, saturating counters, and the exported `telemetry_dropped_total` are not proved by identity conservation. Keep their Rust regression tests.

## Checked profiles

Run from the workspace root:

```sh
mise run tla:verify
```

The [Exporter Models workflow](../../../.github/workflows/exporter-models.yml) runs this suite on exporter/spool/model changes, pins the jar by release and SHA-256, and preserves raw logs as an artifact. Its Java 21/Linux environment is separate from the local run recorded below; consult the workflow result for CI evidence.

The runner executes every profile to completion, checks successful exit and TLC's completion marker, and uses temporary state directories. It does not silently substitute simulation or skip temporal checks. See the [verification guide](../README.md) for the pinned jar, Bun and Java setup, registry profiles and evidence format.

| Config | Bounds and focus | Distinct reachable states |
|--------|------------------|---------------------------|
| `exporter.cfg` | 2 signals, charges `1,2,1`, budget 4, two valid snapshots, batch 2, one live slot, disk on; safety and flush/shutdown liveness | 454,868 |
| `exporter_buffer.cfg` | 3 signals, charges `1,2,1`, budget 4, no snapshots, two live slots, disk off; safety and flush/shutdown liveness | 173,734 |
| `exporter_eviction.cfg` | 3 signals, charges `1,2,2` exceed budget 4, no snapshots, one live slot; largest-signal/FIFO eviction plus flush/shutdown liveness | 38,126 |
| `exporter_boundary.cfg` | 1 signal, charges `3,1,2,1`, budget 4, snapshot sizes `1,2,1` with limit 1, one live slot; rejection/coalescing/closure plus liveness | 109,953 |
| `exporter_snapshot.cfg` | 1 signal, no ordinary input, two valid snapshots and **two** available slots, disk on; single-upload guard and no snapshot spill | 1,144 |
| `spool_replay.cfg` | 1 signal, 3 one-byte records, disk budget 5 with 1-byte headers, segments up to 2 records, merge limit 2, probe cap 2/wait cap 3, one restart, disk faults; safety | 334,576 |
| `spool_replay_endpoints.cfg` | 2 signals, 2 records, independent probes, no restart/disk faults; safety and drain liveness without emptying disk | 38,134 |
| `spool_replay_healthy.cfg` | 2 signals, 3 records, healthy outcomes only, no faults/restart/drain; safety and conditional eventual retirement | 527 |
| `spool_replay_boundary.cfg` | 1 signal, body sizes `0,3,1`, disk budget 3, merge limit 0, one restart and faults; empty/oversized/single-record boundaries | 18,080 |

Local reference: TLC 2.19 (tla2tools v1.7.4), Temurin 21, Darwin arm64, four workers. These nine exporter/replay profiles checked **1,169,142 distinct states** in total. The registry is separate. State counts describe these exact bounds, not production workload scale. TLC uses probabilistic state fingerprints; retain raw logs for release review.

### Negative controls

The Bun [case list](../model_cases.ts) requires each deliberate fault to trip a named invariant. Existing controls cover the half-budget take cap, premature acknowledgment, consuming a refused merged replay and suppressing live traffic on replay-only failure. The following controls check scheduling separately from the transition guards:

- Remove the ordinary dispatch barrier: `WithinBarrier` checks active data throughout a drain, not just at acknowledgment. A later arrival can otherwise be dispatched and finish before acknowledgment.
- Remove snapshot exclusion: `SnapshotBounded` must fail with two available job slots. One slot would enforce the property by construction. Allowing a failed snapshot to spill must separately violate `NoSnapshotSpill`.
- Ignore a pending wait: `ReplayProtocol` checks the wait **at replay start**. A concurrent live failure can install a wait during an otherwise legitimate upload, so checking every in-flight state would be too strong. This does not verify HTTP-date parsing, clock arithmetic or how the delay was calculated.

Witnesses require actual eviction, overlapping pending/uploading snapshots, a failed snapshot, a post-barrier arrival, a waiting backlog, splitting, retention while replay holds a copy, a partially consumed retained segment and duplicate delivery after recovery. They test reachability, not delivery guarantees.
