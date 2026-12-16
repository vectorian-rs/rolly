------------------------- MODULE spool_replay -------------------------
(*
 * Current spool/worker replay protocol, at completed disk-operation boundaries.
 * One record is one failed/held-back live batch, NOT one telemetry item.
 * Segments retain their full byte cost until deleted, even after partial
 * consume. A read closes the active segment; only that segment is merged.
 * See exporter-model.md for correspondence, fairness, and exclusions.
 *)
EXTENDS Integers, Sequences, FiniteSets, TLC
CONSTANTS SignalCount, RecordBytes, DiskLimit, HeaderBytes, RecordsPerSegment,
          ReplayBytes, ProbeMax, WaitMax, RestartBudget, Faults, Healthy, EnableDrain
SmallRecordBytes == <<1, 1, 1>>
TwoRecordBytes == <<1, 1>>
BoundaryRecordBytes == <<0, 3, 1>>
Signals == 1..SignalCount
Records == 1..Len(RecordBytes)
Verdicts == {"Taken", "Refused", "Unanswered", "Down", "Failed"}
Results == IF Healthy THEN {"Taken"} ELSE Verdicts
ASSUME /\ SignalCount > 0 /\ DiskLimit > 0 /\ HeaderBytes > 0
       /\ RecordsPerSegment > 0 /\ ReplayBytes >= 0 /\ ProbeMax > 0
       /\ WaitMax >= ProbeMax /\ RestartBudget >= 0 /\ Faults \in BOOLEAN /\ Healthy \in BOOLEAN
       /\ EnableDrain \in BOOLEAN
       /\ \A r \in Records : RecordBytes[r] >= 0
SeqSet(xs) == {xs[i] : i \in 1..Len(xs)}
Prefix(xs, n) == SubSeq(xs, 1, n)
Suffix(xs, n) == SubSeq(xs, n + 1, Len(xs))
RECURSIVE BodyBytes(_)
BodyBytes(xs) == IF xs = <<>> THEN 0 ELSE RecordBytes[Head(xs)] + BodyBytes(Tail(xs))
Framed(xs) == BodyBytes(xs) + Len(xs) * HeaderBytes
RECURSIVE DiskBytes(_, _)
DiskBytes(ss, n) == IF n = 0 THEN 0 ELSE Framed(ss[n]) + DiskBytes(ss, n - 1)
Usage(ss) == DiskBytes(ss, Len(RecordBytes))
Present(ss) == {i \in Records : ss[i] # <<>>}
Oldest(ss) == CHOOSE i \in Present(ss) : \A j \in Present(ss) : i <= j
Remaining(ss, os) == UNION {SeqSet(Suffix(ss[i], os[i])) : i \in Present(ss)}
RECURSIVE Trim(_, _)
Trim(ss, room) == IF Usage(ss) <= room THEN ss
                 ELSE Trim([ss EXCEPT ![Oldest(ss)] = <<>>], room)

VARIABLES segments, offsets, owners, active, nextRecord, discarded, consumed,
          phase, chunk, chunkSegment, chunkStart, result,
          mergeLimit, wait, delay, holdBack, diskOn, mode, restarts,
          observedTaken, duplicateSeen, authorized, badConsume,
          badRead, badSplit, badBackoff, badDrain
vars == <<segments, offsets, owners, active, nextRecord, discarded, consumed,
          phase, chunk, chunkSegment, chunkStart, result,
          mergeLimit, wait, delay, holdBack, diskOn, mode, restarts,
          observedTaken, duplicateSeen, authorized, badConsume,
          badRead, badSplit, badBackoff, badDrain>>
OnDisk == Remaining(segments, offsets)
ForSignal(s) == {i \in Present(segments) : owners[i] = s}
OldestSignal(s) == CHOOSE i \in ForSignal(s) : \A j \in ForSignal(s) : i <= j
InReplay == {s \in Signals : phase[s] # "idle"}

Init ==
    /\ segments = [i \in Records |-> <<>>]
    /\ offsets = [i \in Records |-> 0]
    /\ owners = [i \in Records |-> 1]
    /\ active = [s \in Signals |-> 0]
    /\ nextRecord = 1 /\ discarded = {} /\ consumed = {}
    /\ phase = [s \in Signals |-> "idle"]
    /\ chunk = [s \in Signals |-> <<>>]
    /\ chunkSegment = [s \in Signals |-> 0]
    /\ chunkStart = [s \in Signals |-> 0]
    /\ result = [s \in Signals |-> "Unknown"]
    /\ mergeLimit = [s \in Signals |-> ReplayBytes]
    /\ wait = [s \in Signals |-> 0] /\ delay = [s \in Signals |-> 0]
    /\ holdBack = [s \in Signals |-> FALSE]
    /\ diskOn = TRUE /\ mode = "running" /\ restarts = 0
    /\ observedTaken = {} /\ duplicateSeen = FALSE /\ authorized = {}
    /\ badConsume = FALSE /\ badRead = FALSE /\ badSplit = FALSE
    /\ badBackoff = FALSE /\ badDrain = FALSE

(* Spool::append: evict oldest segments globally, then append to the active
 * segment or open a new one. Record id also supplies a fresh segment seq.
 * Rotation at a small record count abstracts rotation's size/time trigger. *)
AppendRecord(s) ==
    /\ mode # "stopped" /\ diskOn /\ nextRecord \in Records
    /\ LET r == nextRecord
           fits == RecordBytes[r] + HeaderBytes <= DiskLimit
           trimmed == IF fits THEN Trim(segments, DiskLimit - RecordBytes[r] - HeaderBytes)
                      ELSE segments
           reuse == IF active[s] = 0 THEN FALSE
                    ELSE trimmed[active[s]] # <<>> /\ Len(trimmed[active[s]]) < RecordsPerSegment
           seg == IF reuse THEN active[s] ELSE r
           added == IF fits THEN [trimmed EXCEPT ![seg] = Append(@, r)] ELSE segments
       IN /\ segments' = added
          /\ offsets' = IF fits /\ ~reuse THEN [offsets EXCEPT ![seg] = 0] ELSE offsets
          /\ owners' = IF fits THEN [owners EXCEPT ![seg] = s] ELSE owners
          /\ active' = [t \in Signals |->
                IF fits /\ t = s THEN seg
                ELSE IF active[t] = 0 THEN 0
                ELSE IF added[active[t]] = <<>> THEN 0 ELSE active[t]]
          /\ discarded' = discarded \cup (OnDisk \ Remaining(added, offsets'))
                          \cup (IF fits THEN {} ELSE {r})
    /\ nextRecord' = nextRecord + 1
    /\ UNCHANGED <<consumed, phase, chunk, chunkSegment, chunkStart, result,
          mergeLimit, wait, delay, holdBack, diskOn, mode, restarts,
          observedTaken, duplicateSeen, authorized, badConsume,
          badRead, badSplit, badBackoff, badDrain>>

(* Age/corruption retention may delete a segment even while replay owns a
 * copy. Physical pathname/permission/framing checks are not modeled. *)
DiscardSegment(i) ==
    /\ Faults /\ diskOn /\ i \in Present(segments)
    /\ discarded' = discarded \cup SeqSet(Suffix(segments[i], offsets[i]))
    /\ segments' = [segments EXCEPT ![i] = <<>>]
    /\ active' = [s \in Signals |-> IF active[s] = i THEN 0 ELSE active[s]]
    /\ UNCHANGED <<offsets, owners, nextRecord, consumed,
          phase, chunk, chunkSegment, chunkStart, result,
          mergeLimit, wait, delay, holdBack, diskOn, mode, restarts,
          observedTaken, duplicateSeen, authorized, badConsume,
          badRead, badSplit, badBackoff, badDrain>>

(* At least one record is read even if it exceeds the merge limit. A zero
 * limit means exactly one, including for zero-length records. *)
CanRead(xs, n, limit) ==
    /\ n \in 1..Len(xs)
    /\ n = 1 \/ (limit > 0 /\ BodyBytes(Prefix(xs, n)) <= limit)
StartReplay(s) ==
    /\ mode = "running" /\ diskOn /\ phase[s] = "idle" /\ wait[s] = 0
    /\ ForSignal(s) # {}
    /\ LET seg == OldestSignal(s)
           xs == Suffix(segments[seg], offsets[seg])
       IN \E n \in 1..Len(xs) :
          /\ CanRead(xs, n, mergeLimit[s]) /\ ~CanRead(xs, n + 1, mergeLimit[s])
          /\ chunk' = [chunk EXCEPT ![s] = Prefix(xs, n)]
          /\ chunkSegment' = [chunkSegment EXCEPT ![s] = seg]
          /\ chunkStart' = [chunkStart EXCEPT ![s] = offsets[seg]]
          /\ active' = [active EXCEPT ![s] = IF @ = seg THEN 0 ELSE @]
          (* Check the pre-state: live feedback can change wait during upload. *)
          /\ badRead' = (badRead \/ wait[s] > 0 \/ seg # OldestSignal(s)
                \/ chunk'[s] # Prefix(xs, n))
    /\ phase' = [phase EXCEPT ![s] = "upload"]
    /\ badDrain' = (badDrain \/ mode # "running")
    /\ UNCHANGED <<segments, offsets, owners, nextRecord, discarded, consumed,
          result, mergeLimit, wait, delay, holdBack, diskOn, mode, restarts,
          observedTaken, duplicateSeen, authorized, badConsume, badSplit, badBackoff>>

Split(s, v) == Len(chunk[s]) > 1 /\ v \in {"Refused", "Unanswered"}
Settled(s, v) == ~Split(s, v) /\ v \in {"Taken", "Refused"}
Upload(s, v) ==
    /\ phase[s] = "upload"
    /\ result' = [result EXCEPT ![s] = v]
    /\ phase' = [phase EXCEPT ![s] = IF Settled(s, v) THEN "consume" ELSE "report"]
    /\ authorized' = authorized \cup (IF Settled(s, v) THEN SeqSet(chunk[s]) ELSE {})
    /\ observedTaken' = observedTaken \cup (IF v = "Taken" THEN SeqSet(chunk[s]) ELSE {})
    /\ duplicateSeen' = (duplicateSeen \/ (v = "Taken" /\ observedTaken \cap SeqSet(chunk[s]) # {}))
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, chunk, chunkSegment, chunkStart, mergeLimit, wait, delay,
          holdBack, diskOn, mode, restarts, badConsume, badRead, badSplit,
          badBackoff, badDrain>>

(* consume is conditional on the segment identity AND its starting offset.
 * Eviction during upload makes it a no-op, not another discard. *)
Consume(s) ==
    /\ phase[s] = "consume"
    /\ LET seg == chunkSegment[s]
           valid == diskOn /\ segments[seg] # <<>> /\ offsets[seg] = chunkStart[s]
           end == chunkStart[s] + Len(chunk[s])
           complete == end >= Len(segments[seg])
       IN /\ segments' = IF valid /\ complete
                         THEN [segments EXCEPT ![seg] = <<>>] ELSE segments
          /\ offsets' = IF valid THEN [offsets EXCEPT ![seg] = end] ELSE offsets
          /\ consumed' = consumed \cup (IF valid THEN SeqSet(chunk[s]) ELSE {})
          /\ badConsume' = (badConsume \/ ~Settled(s, result[s])
                \/ (valid /\ ~(SeqSet(chunk[s]) \subseteq authorized)))
    /\ phase' = [phase EXCEPT ![s] = "report"]
    /\ UNCHANGED <<owners, active, nextRecord, discarded, chunk, chunkSegment,
          chunkStart, result, mergeLimit, wait, delay, holdBack, diskOn,
          mode, restarts, observedTaken, duplicateSeen, authorized,
          badRead, badSplit, badBackoff, badDrain>>

NextDelay(d) == IF d = 0 THEN 1 ELSE IF 2 * d > ProbeMax THEN ProbeMax ELSE 2 * d
(* Reports, not HTTP completion, update per-endpoint scheduling state.
 * Failed replay backs off WITHOUT holding back new live batches. *)
Report(s) ==
    /\ phase[s] = "report"
    /\ LET v == result[s]
           down == v \in {"Down", "Unanswered"}
           failed == v = "Failed"
           d == NextDelay(delay[s])
       IN /\ mergeLimit' = [mergeLimit EXCEPT ![s] =
                    IF Split(s, v) THEN BodyBytes(chunk[s]) \div 2 ELSE @]
          /\ delay' = [delay EXCEPT ![s] = IF down \/ failed THEN d ELSE 0]
          /\ \E w \in d..WaitMax :
                wait' = [wait EXCEPT ![s] = IF down \/ failed THEN w ELSE 0]
          /\ holdBack' = [holdBack EXCEPT ![s] = down]
          /\ badSplit' = (badSplit \/
               (Split(s, v) /\ mergeLimit'[s] # BodyBytes(chunk[s]) \div 2))
          /\ badBackoff' = (badBackoff \/ (failed /\ holdBack'[s]))
    /\ phase' = [phase EXCEPT ![s] = "idle"]
    /\ chunk' = [chunk EXCEPT ![s] = <<>>]
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, chunkSegment, chunkStart, result, diskOn, mode, restarts,
          observedTaken, duplicateSeen, authorized, badConsume, badRead, badDrain>>

(* DiskReplay::finished clears probe/merge limits whenever has_data is false.
 * This can occur on ANY joined job, not just this signal's replay. *)
ResetEmpty(s) ==
    /\ diskOn /\ ForSignal(s) = {}
    /\ mergeLimit' = [mergeLimit EXCEPT ![s] = ReplayBytes]
    /\ wait' = [wait EXCEPT ![s] = 0] /\ delay' = [delay EXCEPT ![s] = 0]
    /\ holdBack' = [holdBack EXCEPT ![s] = FALSE]
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, phase, chunk, chunkSegment, chunkStart, result, diskOn,
          mode, restarts, observedTaken, duplicateSeen, authorized,
          badConsume, badRead, badSplit, badBackoff, badDrain>>

(* A live answer clears an outage, not an independent replay-failure backoff.
 * Live failures in the same outage do not double the probe delay. *)
LiveReport(s, v) ==
    /\ mode = "running" /\ diskOn
    /\ LET down == v \in {"Down", "Unanswered"}
           answered == v \in {"Taken", "Refused"}
           clear == answered /\ holdBack[s]
           d == IF delay[s] = 0 THEN 1 ELSE delay[s]
       IN /\ holdBack' = [holdBack EXCEPT ![s] = IF down THEN TRUE ELSE IF clear THEN FALSE ELSE @]
          /\ \E retryAfter \in 0..WaitMax :
                LET minimum == IF delay[s] = 0 THEN 1 ELSE wait[s]
                    until == IF minimum > retryAfter THEN minimum ELSE retryAfter
                IN wait' = [wait EXCEPT ![s] = IF down THEN until ELSE IF clear THEN 0 ELSE @]
          /\ delay' = [delay EXCEPT ![s] = IF down THEN d ELSE IF clear THEN 0 ELSE @]
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, phase, chunk, chunkSegment, chunkStart, result, mergeLimit,
          diskOn, mode, restarts, observedTaken, duplicateSeen, authorized,
          badConsume, badRead, badSplit, badBackoff, badDrain>>

Tick ==
    /\ wait' = [s \in Signals |-> IF wait[s] = 0 THEN 0 ELSE wait[s] - 1]
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, phase, chunk, chunkSegment, chunkStart, result, mergeLimit,
          delay, holdBack, diskOn, mode, restarts, observedTaken, duplicateSeen,
          authorized, badConsume, badRead, badSplit, badBackoff, badDrain>>
DiskError ==
    /\ Faults /\ diskOn /\ diskOn' = FALSE
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, phase, chunk, chunkSegment, chunkStart, result, mergeLimit,
          wait, delay, holdBack, mode, restarts, observedTaken, duplicateSeen,
          authorized, badConsume, badRead, badSplit, badBackoff, badDrain>>

(* Recovery starts retained segment files at offset zero (Spool::recover).
 * Partial consume offsets exist only in RAM: even a completed partial
 * consume can replay again after restart. Whole consumed segments are gone.
 * An ACK before consume also duplicates. This is NOT exactly-once.
 * Persistent corruption/torn writes are abstracted by DiscardSegment. *)
Restart ==
    /\ restarts < RestartBudget
    /\ restarts' = restarts + 1 /\ diskOn' = TRUE /\ mode' = "running"
    /\ offsets' = [i \in Records |-> 0]
    /\ consumed' = consumed \ UNION {SeqSet(segments[i]) : i \in Present(segments)}
    /\ active' = [s \in Signals |-> 0]
    /\ phase' = [s \in Signals |-> "idle"]
    /\ chunk' = [s \in Signals |-> <<>>]
    /\ mergeLimit' = [s \in Signals |-> ReplayBytes]
    /\ wait' = [s \in Signals |-> 0] /\ delay' = [s \in Signals |-> 0]
    /\ holdBack' = [s \in Signals |-> FALSE]
    /\ UNCHANGED <<segments, owners, nextRecord, discarded,
          chunkSegment, chunkStart, result, observedTaken, duplicateSeen,
          authorized, badConsume, badRead, badSplit, badBackoff, badDrain>>
BeginDrain ==
    /\ EnableDrain /\ mode = "running" /\ mode' = "draining"
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, phase, chunk, chunkSegment, chunkStart, result, mergeLimit,
          wait, delay, holdBack, diskOn, restarts, observedTaken, duplicateSeen,
          authorized, badConsume, badRead, badSplit, badBackoff, badDrain>>
EndDrain ==
    /\ mode = "draining" /\ InReplay = {} /\ mode' = "stopped"
    /\ UNCHANGED <<segments, offsets, owners, active, nextRecord, discarded,
          consumed, phase, chunk, chunkSegment, chunkStart, result, mergeLimit,
          wait, delay, holdBack, diskOn, restarts, observedTaken, duplicateSeen,
          authorized, badConsume, badRead, badSplit, badBackoff, badDrain>>

Next == (\E s \in Signals : AppendRecord(s) \/ StartReplay(s) \/ Consume(s) \/ Report(s)
          \/ ResetEmpty(s) \/ (\E v \in Results : Upload(s, v) \/ LiveReport(s, v)))
    \/ (\E i \in Records : DiscardSegment(i))
    \/ Tick \/ DiskError \/ Restart \/ BeginDrain \/ EndDrain
Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(EndDrain)
    /\ (\A s \in Signals : WF_vars(StartReplay(s)) /\ WF_vars(Consume(s))
          /\ WF_vars(Report(s)) /\ WF_vars(\E v \in Results : Upload(s, v)))

TypeOK ==
    /\ segments \in [Records -> Seq(Records)] /\ offsets \in [Records -> Nat]
    /\ owners \in [Records -> Signals] /\ active \in [Signals -> Records \cup {0}]
    /\ nextRecord \in 1..(Len(RecordBytes) + 1)
    /\ phase \in [Signals -> {"idle", "upload", "consume", "report"}]
    /\ result \in [Signals -> Verdicts \cup {"Unknown"}]
    /\ wait \in [Signals -> 0..WaitMax] /\ delay \in [Signals -> 0..ProbeMax]
    /\ holdBack \in [Signals -> BOOLEAN] /\ diskOn \in BOOLEAN
    /\ mode \in {"running", "draining", "stopped"}
    /\ restarts \in 0..RestartBudget /\ discarded \subseteq Records /\ consumed \subseteq Records
DiskBounded == Usage(segments) <= DiskLimit
RecordConservation ==
    /\ OnDisk \cup discarded \cup consumed = 1..(nextRecord - 1)
    /\ OnDisk \cap discarded = {} /\ OnDisk \cap consumed = {}
    /\ discarded \cap consumed = {}
    /\ \A i \in Present(segments) : offsets[i] < Len(segments[i])
    /\ \A i, j \in Present(segments) : i # j => SeqSet(segments[i]) \cap SeqSet(segments[j]) = {}
    /\ \A i \in Present(segments) : Cardinality(SeqSet(segments[i])) = Len(segments[i])
ReplayBounded ==
    /\ Cardinality(InReplay) <= SignalCount
    /\ \A s \in InReplay : chunk[s] # <<>> /\ Len(chunk[s]) <= RecordsPerSegment
    /\ \A s \in Signals : mergeLimit[s] \in 0..ReplayBytes
NoPrematureConsume == ~badConsume /\ consumed \subseteq authorized
ReplayProtocol == ~badRead /\ ~badSplit /\ ~badBackoff /\ ~badDrain
(* Deliberately excludes in-flight replay copies: they can overlap OnDisk,
 * discarded, consumed, or previously observedTaken. No delivery conservation. *)
DrainCompletes == (mode = "draining") ~> (mode = "stopped")
HealthyReplayProgress == \A r \in Records : (r \in OnDisk) ~> (r \in consumed \cup discarded)
NoDuplicateDelivery == ~duplicateSeen
=============================================================================
