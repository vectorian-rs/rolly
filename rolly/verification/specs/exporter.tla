--------------------------- MODULE exporter ---------------------------
(*
 * Current Tokio exporter memory/control model (not the test MPSC transport).
 * Source correspondence and abstraction boundaries: exporter-model.md.
 * Costs are charged-byte units (body length + PAYLOAD_OVERHEAD), not counts.
 * Disk appends are terminal handoffs here; spool_replay.tla models their
 * retention, recovery, and replay separately. There is no claim of refinement
 * or end-to-end/exactly-once delivery. This is hand-written TLA+, not PlusCal.
 *)
EXTENDS Integers, Sequences, FiniteSets, TLC

CONSTANTS SignalCount, PayloadCosts, SnapshotCosts, ByteLimit,
          SnapshotLimit, BatchSize, MaxConcurrent, DiskEnabled

SmallPayloadCosts == <<1, 2, 1>>
SmallSnapshotCosts == <<1, 1>>
BoundarySnapshotCosts == <<1, 2, 1>>
BoundaryPayloadCosts == <<3, 1, 2, 1>>
EvictionPayloadCosts == <<1, 2, 2>>
NoSnapshots == <<>>
NoPayloads == <<>>
Signals == 1..SignalCount
Payloads == 1..Len(PayloadCosts)
Snapshots == 1..Len(SnapshotCosts)
Slots == 1..MaxConcurrent
Verdicts == {"Taken", "Refused", "Unanswered", "Down", "Failed"}
ASSUME /\ SignalCount > 0 /\ ByteLimit >= 2 /\ SnapshotLimit > 0
       /\ BatchSize > 0 /\ MaxConcurrent > 0
       /\ \A p \in Payloads : PayloadCosts[p] > 0
       /\ \A p \in Snapshots : SnapshotCosts[p] >= 0
       /\ DiskEnabled \in BOOLEAN

SeqSet(xs) == {xs[i] : i \in 1..Len(xs)}
RECURSIVE Cost(_)
Cost(xs) == IF xs = <<>> THEN 0
            ELSE PayloadCosts[Head(xs)] + Cost(Tail(xs))
RECURSIVE SumQueues(_, _)
SumQueues(qs, n) == IF n = 0 THEN 0
                   ELSE Cost(qs[n]) + SumQueues(qs, n - 1)
QueueBytes(qs) == SumQueues(qs, SignalCount)
QueueIds(qs) == UNION {SeqSet(qs[s]) : s \in Signals}

(* Exactly Buffer::push's largest-queued-byte choice, including Rust's
 * max_by_key last-index tie break after preferring the incoming signal. *)
Largest(qs, incoming) ==
    LET biggest == {s \in Signals : \A t \in Signals : Cost(qs[s]) >= Cost(qs[t])}
    IN IF incoming \in biggest THEN incoming
       ELSE CHOOSE s \in biggest : \A t \in biggest : s >= t
RECURSIVE Trim(_, _, _)
Trim(qs, incoming, flight) ==
    IF QueueBytes(qs) + flight <= ByteLimit THEN qs
    ELSE LET s == Largest(qs, incoming)
         IN Trim([qs EXCEPT ![s] = Tail(@)], incoming, flight)

(* Prefixes, not arbitrary subsets: batching preserves per-signal FIFO. *)
Prefix(xs, n) == SubSeq(xs, 1, n)
Suffix(xs, n) == SubSeq(xs, n + 1, Len(xs))
Idle == [kind |-> "idle", data |-> <<>>, signal |-> 1,
         phase |-> "idle", verdict |-> "Unknown"]
Active(j) == j.phase \in {"upload", "append"}
DataIds(js) == UNION {IF js[k].kind = "data" /\ Active(js[k])
                         THEN SeqSet(js[k].data) ELSE {} : k \in Slots}
SnapIds(js) == UNION {IF js[k].kind = "snapshot" /\ Active(js[k])
                         THEN SeqSet(js[k].data) ELSE {} : k \in Slots}
RECURSIVE FlightCost(_, _)
FlightCost(js, n) == IF n = 0 THEN 0
    ELSE (IF js[n].kind = "data" /\ Active(js[n]) THEN Cost(js[n].data) ELSE 0)
         + FlightCost(js, n - 1)

VARIABLES queues, jobs, nextPayload, nextSnapshot, pending,
          dropped, failed, taken, stored, snapRetired,
          holdBack, ready, control, barrier, takeSnapshot, closed, flushDone,
          flushWitness, shutdownWitness
vars == <<queues, jobs, nextPayload, nextSnapshot, pending,
          dropped, failed, taken, stored, snapRetired,
          holdBack, ready, control, barrier, takeSnapshot, closed, flushDone,
          flushWitness, shutdownWitness>>

FlightBytes == FlightCost(jobs, MaxConcurrent)
Busy == {k \in Slots : jobs[k].kind # "idle"}
Draining == control \in {"flushDrain", "shutdownDrain"}
Running == control # "stopped"
PendingIds == IF pending = 0 THEN {} ELSE {pending}
BeforeBarrier == {p \in QueueIds(queues) : p < barrier}
SnapFlight == SnapIds(jobs)

Init ==
    /\ queues = [s \in Signals |-> <<>>]
    /\ jobs = [k \in Slots |-> Idle]
    /\ nextPayload = 1 /\ nextSnapshot = 1 /\ pending = 0
    /\ dropped = {} /\ failed = {} /\ taken = {} /\ stored = {}
    /\ snapRetired = {}
    /\ holdBack = [s \in Signals |-> FALSE]
    /\ ready = [s \in Signals |-> FALSE]
    /\ control = "none" /\ barrier = 1 /\ takeSnapshot = TRUE
    /\ closed = FALSE /\ flushDone = FALSE
    /\ flushWitness = {} /\ shutdownWitness = {}

Push(s) ==
    /\ nextPayload \in Payloads
    /\ LET p == nextPayload
           accepted == ~closed /\ PayloadCosts[p] <= ByteLimit \div 2
           added == [queues EXCEPT ![s] = Append(@, p)]
           trimmed == IF accepted THEN Trim(added, s, FlightBytes) ELSE queues
       IN /\ queues' = trimmed
          /\ dropped' = dropped \cup
                (IF accepted THEN QueueIds(added) \ QueueIds(trimmed) ELSE {p})
    /\ nextPayload' = nextPayload + 1
    /\ UNCHANGED <<jobs, nextSnapshot, pending, failed, taken, stored,
          snapRetired, holdBack, ready, control, barrier, takeSnapshot, closed,
          flushDone, flushWitness, shutdownWitness>>

ReplaceSnapshot ==
    /\ nextSnapshot \in Snapshots
    /\ LET accept == ~closed /\ SnapshotCosts[nextSnapshot] <= SnapshotLimit
       IN /\ pending' = IF accept THEN nextSnapshot ELSE pending
          /\ snapRetired' = snapRetired \cup
               (IF accept THEN PendingIds ELSE {nextSnapshot})
    /\ nextSnapshot' = nextSnapshot + 1
    /\ UNCHANGED <<queues, jobs, nextPayload, dropped, failed, taken, stored,
          holdBack, ready, control, barrier, takeSnapshot, closed,
          flushDone, flushWitness, shutdownWitness>>

Tick ==
    /\ Running /\ ~Draining
    /\ ready' = [s \in Signals |-> queues[s] # <<>>]
    /\ UNCHANGED <<queues, jobs, nextPayload, nextSnapshot, pending,
          dropped, failed, taken, stored, snapRetired, holdBack,
          control, barrier, takeSnapshot, closed, flushDone,
          flushWitness, shutdownWitness>>

Eligible(s, n) ==
    /\ n \in 1..BatchSize /\ n <= Len(queues[s])
    /\ Draining \/ ready[s] \/ Len(queues[s]) >= BatchSize
    /\ ~Draining \/ \A p \in SeqSet(Prefix(queues[s], n)) : p < barrier
    /\ Cost(Prefix(queues[s], n)) + FlightBytes <= ByteLimit \div 2
TakeData(s, k) ==
    /\ Running /\ k \notin Busy
    /\ \E n \in 1..BatchSize :
         /\ Eligible(s, n)
         /\ ~Eligible(s, n + 1)
         /\ jobs' = [jobs EXCEPT ![k] =
              [kind |-> "data", data |-> Prefix(queues[s], n), signal |-> s,
               phase |-> IF DiskEnabled /\ holdBack[s] THEN "append" ELSE "upload",
               verdict |-> "Unknown"]]
         /\ queues' = [queues EXCEPT ![s] = Suffix(@, n)]
         /\ ready' = [ready EXCEPT ![s] = @ /\ Len(queues'[s]) > 0]
    /\ UNCHANGED <<nextPayload, nextSnapshot, pending, dropped, failed, taken,
          stored, snapRetired, holdBack, control, barrier, takeSnapshot,
          closed, flushDone, flushWitness, shutdownWitness>>

TakeSnap(k) ==
    /\ Running /\ k \notin Busy /\ pending # 0 /\ SnapFlight = {}
    /\ ~Draining \/ takeSnapshot
    /\ jobs' = [jobs EXCEPT ![k] =
          [kind |-> "snapshot", data |-> <<pending>>, signal |-> SignalCount,
           phase |-> "upload", verdict |-> "Unknown"]]
    /\ pending' = 0
    /\ takeSnapshot' = IF Draining THEN FALSE ELSE takeSnapshot
    /\ UNCHANGED <<queues, nextPayload, nextSnapshot, dropped, failed, taken,
          stored, snapRetired, holdBack, ready, control, barrier, closed,
          flushDone, flushWitness, shutdownWitness>>

(* HTTP retries and deadlines collapse to the actual delivery::Verdict.
 * Taken includes partial/invalid ACKs: it is NOT a delivered-item count. *)
Upload(k, v) ==
    /\ jobs[k].phase = "upload"
    /\ LET j == jobs[k]
           spill == j.kind = "data" /\ DiskEnabled /\ v \in {"Down", "Unanswered"}
           ids == IF j.kind = "data" THEN SeqSet(j.data) ELSE {}
       IN /\ jobs' = [jobs EXCEPT ![k].verdict = v,
                         ![k].phase = IF spill THEN "append" ELSE "done"]
          /\ taken' = taken \cup (IF v = "Taken" THEN ids ELSE {})
          /\ failed' = failed \cup (IF ~spill /\ v # "Taken" THEN ids ELSE {})
          /\ snapRetired' = snapRetired \cup
               (IF j.kind = "snapshot" THEN SeqSet(j.data) ELSE {})
    /\ UNCHANGED <<queues, nextPayload, nextSnapshot, pending, dropped, stored,
          holdBack, ready, control, barrier, takeSnapshot, closed, flushDone,
          flushWitness, shutdownWitness>>

(* Reservation is retained across the append, released even on failure.
 * Unknown means held back: losing an untried batch counts as dropped,
 * unlike losing one whose upload already failed. *)
AppendDone(k, ok) ==
    /\ jobs[k].phase = "append"
    /\ LET ids == SeqSet(jobs[k].data)
       IN /\ stored' = stored \cup (IF ok THEN ids ELSE {})
          /\ dropped' = dropped \cup
               (IF ~ok /\ jobs[k].verdict = "Unknown" THEN ids ELSE {})
          /\ failed' = failed \cup
               (IF ~ok /\ jobs[k].verdict # "Unknown" THEN ids ELSE {})
    /\ jobs' = [jobs EXCEPT ![k].phase = "done"]
    /\ UNCHANGED <<queues, nextPayload, nextSnapshot, pending, taken,
          snapRetired, holdBack, ready, control, barrier, takeSnapshot, closed,
          flushDone, flushWitness, shutdownWitness>>

(* JoinSet slots remain occupied after the reservation has been released. *)
Reap(k) ==
    /\ jobs[k].phase = "done"
    /\ holdBack' = [holdBack EXCEPT ![jobs[k].signal] =
           CASE jobs[k].verdict \in {"Down", "Unanswered"} -> TRUE
             [] jobs[k].verdict \in {"Taken", "Refused"} -> FALSE
             [] OTHER -> @]
    /\ jobs' = [jobs EXCEPT ![k] = Idle]
    /\ UNCHANGED <<queues, nextPayload, nextSnapshot, pending, dropped, failed,
          taken, stored, snapRetired, ready, control, barrier, takeSnapshot,
          closed, flushDone, flushWitness, shutdownWitness>>

RequestFlush ==
    /\ control = "none" /\ ~flushDone /\ control' = "flushQueued"
    /\ UNCHANGED <<queues, jobs, nextPayload, nextSnapshot, pending,
          dropped, failed, taken, stored, snapRetired, holdBack, ready,
          barrier, takeSnapshot, closed, flushDone, flushWitness, shutdownWitness>>
RequestShutdown ==
    /\ control = "none" /\ flushDone /\ control' = "shutdownQueued"
    /\ UNCHANGED <<queues, jobs, nextPayload, nextSnapshot, pending,
          dropped, failed, taken, stored, snapRetired, holdBack, ready,
          barrier, takeSnapshot, closed, flushDone, flushWitness, shutdownWitness>>
Receive ==
    /\ control \in {"flushQueued", "shutdownQueued"}
    /\ control' = IF control = "flushQueued" THEN "flushDrain" ELSE "shutdownDrain"
    /\ barrier' = nextPayload
    /\ takeSnapshot' = TRUE
    /\ closed' = (control = "shutdownQueued")
    /\ UNCHANGED <<queues, jobs, nextPayload, nextSnapshot, pending,
          dropped, failed, taken, stored, snapRetired, holdBack, ready,
          flushDone, flushWitness, shutdownWitness>>
Acknowledge ==
    /\ Draining /\ Busy = {} /\ BeforeBarrier = {}
    /\ pending = 0 \/ ~takeSnapshot
    /\ control' = IF control = "flushDrain" THEN "none" ELSE "stopped"
    /\ flushDone' = TRUE
    /\ flushWitness' = IF control = "flushDrain"
          THEN BeforeBarrier \cup DataIds(jobs)
               \cup (IF Busy # {} \/ (pending # 0 /\ takeSnapshot) THEN {0} ELSE {})
          ELSE flushWitness
    /\ shutdownWitness' = IF control = "shutdownDrain"
          THEN QueueIds(queues) \cup DataIds(jobs)
               \cup (IF Busy # {} \/ (pending # 0 /\ takeSnapshot) THEN {0} ELSE {})
          ELSE shutdownWitness
    (* Worker::drop discards a snapshot replaced after the one drain took. *)
    /\ snapRetired' = snapRetired \cup
         (IF control = "shutdownDrain" THEN PendingIds ELSE {})
    /\ pending' = IF control = "shutdownDrain" THEN 0 ELSE pending
    /\ UNCHANGED <<queues, jobs, nextPayload, nextSnapshot, dropped, failed,
          taken, stored, holdBack, ready, barrier, takeSnapshot, closed>>

Next == (\E s \in Signals : Push(s)) \/ ReplaceSnapshot \/ Tick
    \/ (\E s \in Signals, k \in Slots : TakeData(s, k))
    \/ (\E k \in Slots : TakeSnap(k) \/ Reap(k)
          \/ (\E v \in Verdicts : Upload(k, v))
          \/ (\E ok \in BOOLEAN : AppendDone(k, ok)))
    \/ RequestFlush \/ RequestShutdown \/ Receive \/ Acknowledge

Spec == Init /\ [][Next]_vars
    /\ WF_vars(Tick) /\ WF_vars(RequestFlush) /\ WF_vars(RequestShutdown)
    /\ WF_vars(Receive) /\ WF_vars(Acknowledge)
    /\ (\A s \in Signals : WF_vars(\E k \in Slots : TakeData(s, k)))
    /\ WF_vars(\E k \in Slots : TakeSnap(k))
    /\ (\A k \in Slots : WF_vars(Reap(k))
          /\ WF_vars(\E v \in Verdicts : Upload(k, v))
          /\ WF_vars(\E ok \in BOOLEAN : AppendDone(k, ok)))

TypeOK ==
    /\ queues \in [Signals -> Seq(Payloads)]
    /\ nextPayload \in 1..(Len(PayloadCosts) + 1)
    /\ nextSnapshot \in 1..(Len(SnapshotCosts) + 1)
    /\ pending \in Snapshots \cup {0}
    /\ dropped \subseteq Payloads /\ failed \subseteq Payloads
    /\ taken \subseteq Payloads /\ stored \subseteq Payloads
    /\ snapRetired \subseteq Snapshots
    /\ holdBack \in [Signals -> BOOLEAN] /\ ready \in [Signals -> BOOLEAN]
    /\ closed \in BOOLEAN /\ takeSnapshot \in BOOLEAN /\ flushDone \in BOOLEAN
    /\ control \in {"none", "flushQueued", "flushDrain", "shutdownQueued", "shutdownDrain", "stopped"}
    /\ \A k \in Slots :
          /\ jobs[k].kind \in {"idle", "data", "snapshot"}
          /\ jobs[k].phase \in {"idle", "upload", "append", "done"}
          /\ jobs[k].signal \in Signals
          /\ jobs[k].verdict \in Verdicts \cup {"Unknown"}
ByteBounded == QueueBytes(queues) + FlightBytes <= ByteLimit
FlightBounded == FlightBytes <= ByteLimit \div 2
SnapshotBounded ==
    /\ Cardinality(SnapFlight) <= 1
    /\ \A p \in PendingIds \cup SnapFlight : SnapshotCosts[p] <= SnapshotLimit
ConcurrencyBounded == Cardinality(Busy) <= MaxConcurrent
DataConservation ==
    LET parts == <<QueueIds(queues), DataIds(jobs), dropped, failed, taken, stored>>
    IN /\ UNION {parts[i] : i \in 1..Len(parts)} = 1..(nextPayload - 1)
       /\ \A i, j \in 1..Len(parts) : i # j => parts[i] \cap parts[j] = {}
       /\ \A s \in Signals : Cardinality(SeqSet(queues[s])) = Len(queues[s])
       /\ \A s, t \in Signals : s # t => SeqSet(queues[s]) \cap SeqSet(queues[t]) = {}
       /\ \A k, l \in Slots : k # l /\ jobs[k].kind = "data" /\ jobs[l].kind = "data"
             /\ Active(jobs[k]) /\ Active(jobs[l]) => SeqSet(jobs[k].data) \cap SeqSet(jobs[l].data) = {}
SnapshotConservation ==
    /\ PendingIds \cup SnapFlight \cup snapRetired = 1..(nextSnapshot - 1)
    /\ PendingIds \cap SnapFlight = {}
    /\ (PendingIds \cup SnapFlight) \cap snapRetired = {}
NoSnapshotSpill == \A k \in Slots : jobs[k].kind = "snapshot" => jobs[k].phase # "append"
(* A drain must not dispatch later arrivals, even if they finish before ack. *)
WithinBarrier == Draining => \A p \in DataIds(jobs) : p < barrier
DrainSafety ==
    /\ flushWitness = {} /\ shutdownWitness = {}
    /\ control = "stopped" => closed /\ Busy = {} /\ QueueIds(queues) = {} /\ pending = 0
FlushCompletes == (control = "flushQueued") ~> flushDone
ShutdownTerminates == (control = "shutdownQueued") ~> (control = "stopped")
=============================================================================
