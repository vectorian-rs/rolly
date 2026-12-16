----------------------- MODULE metrics_registry -----------------------
(* One ordinary counter name and two attribute sets. Each writer first calls
 * get_or_register; the read miss and write-locked entry recheck can race.
 * Insertion and cloning under the write lock are one atomic action. Cached
 * handles use only the series mutex. Collection holds a registry read lock
 * while snapshotting this counter, NOT across a global point-in-time cut.
 * Each accepted unit increment supplies a fresh exemplar, identified by
 * its per-key cumulative count. No overflow, reset or striped storage. *)
EXTENDS Naturals, FiniteSets
CONSTANTS WriterCount, Rounds, Limit, Collections
ASSUME /\ WriterCount > 0 /\ Rounds > 0 /\ Limit \in 1..2 /\ Collections > 0
Writers == 1..WriterCount
Keys == 1..2
Collector == WriterCount + 1
Zero == [k \in Keys |-> 0]

VARIABLES registered, handle, pc, completed, mutex, counts, pending,
          warned, warnings, collecting, remaining, snapshot, emitted,
          accepted, badDrop, badSample
vars == <<registered, handle, pc, completed, mutex, counts, pending,
          warned, warnings, collecting, remaining, snapshot, emitted,
          accepted, badDrop, badSample>>
Admitted == {k \in Keys : counts[k] > 0}

Init ==
    /\ registered = 0 /\ handle = [w \in Writers |-> 0]
    /\ pc = [w \in Writers |-> "lookup"] /\ completed = [w \in Writers |-> 0]
    /\ mutex = 0 /\ counts = Zero /\ pending = Zero
    /\ warned = FALSE /\ warnings = 0
    /\ collecting = "start" /\ remaining = Collections
    /\ snapshot = Zero /\ emitted = Zero
    /\ accepted = Zero /\ badDrop = FALSE /\ badSample = FALSE

Lookup(w) ==
    /\ pc[w] = "lookup"
    /\ handle' = [handle EXCEPT ![w] = registered]
    /\ pc' = [pc EXCEPT ![w] = IF registered = 0 THEN "entry" ELSE "ready"]
    /\ UNCHANGED <<registered, completed, mutex, counts, pending, warned, warnings,
                    collecting, remaining, snapshot, emitted, accepted, badDrop, badSample>>
Entry(w) ==
    /\ pc[w] = "entry" /\ collecting = "start"
    /\ registered' = IF registered = 0 THEN w ELSE registered
    /\ handle' = [handle EXCEPT ![w] = registered']
    /\ pc' = [pc EXCEPT ![w] = "ready"]
    /\ UNCHANGED <<completed, mutex, counts, pending, warned, warnings, collecting,
                    remaining, snapshot, emitted, accepted, badDrop, badSample>>
Acquire(w) ==
    /\ pc[w] = "ready" /\ completed[w] < Rounds /\ mutex = 0
    /\ mutex' = w /\ pc' = [pc EXCEPT ![w] = "record"]
    /\ UNCHANGED <<registered, handle, completed, counts, pending, warned, warnings,
                    collecting, remaining, snapshot, emitted, accepted, badDrop, badSample>>
Record(w,k) ==
    /\ pc[w] = "record"
    /\ LET admit == counts[k] > 0 \/ Cardinality(Admitted) < Limit
       IN /\ counts' = IF admit THEN [counts EXCEPT ![k] = @ + 1] ELSE counts
          /\ pending' = IF admit THEN [pending EXCEPT ![k] = counts'[k]] ELSE pending
          /\ pc' = [pc EXCEPT ![w] = IF admit THEN "ready" ELSE "warn"]
          /\ accepted' = IF admit THEN [accepted EXCEPT ![k] = @ + 1] ELSE accepted
          /\ badDrop' = (badDrop \/ (~admit /\ (k \in Admitted \/ Cardinality(Admitted) # Limit)))
    /\ completed' = [completed EXCEPT ![w] = @ + 1]
    /\ mutex' = 0
    /\ UNCHANGED <<registered, handle, warned, warnings, collecting, remaining,
                    snapshot, emitted, badSample>>
Warn(w) ==
    /\ pc[w] = "warn" /\ pc' = [pc EXCEPT ![w] = "ready"]
    /\ warned' = TRUE /\ warnings' = IF warned THEN warnings ELSE warnings + 1
    /\ UNCHANGED <<registered, handle, completed, mutex, counts, pending, collecting,
                    remaining, snapshot, emitted, accepted, badDrop, badSample>>
Writer(w) == Lookup(w) \/ Entry(w) \/ Acquire(w) \/ (\E k \in Keys : Record(w,k)) \/ Warn(w)

(* Empty registry scans finish immediately. A nonempty scan holds the read
 * lock while waiting for the series mutex, then releases both after copying. *)
BeginScan ==
    /\ remaining > 0 /\ collecting = "start"
    /\ collecting' = IF registered = 0 THEN "start" ELSE "read"
    /\ remaining' = IF registered = 0 THEN remaining - 1 ELSE remaining
    /\ UNCHANGED <<registered, handle, pc, completed, mutex, counts, pending,
                    warned, warnings, snapshot, emitted, accepted, badDrop, badSample>>
LockSeries ==
    /\ collecting = "read" /\ mutex = 0
    /\ collecting' = "copy" /\ mutex' = Collector
    /\ UNCHANGED <<registered, handle, pc, completed, counts, pending, warned,
                    warnings, remaining, snapshot, emitted, accepted, badDrop, badSample>>
Copy ==
    /\ collecting = "copy"
    /\ snapshot' = counts /\ emitted' = pending /\ pending' = Zero
    /\ badSample' = (badSample \/ \E k \in Keys :
          \/ snapshot'[k] < snapshot[k]
          \/ snapshot'[k] # accepted[k]
          \/ emitted'[k] # (IF accepted[k] > snapshot[k] THEN accepted[k] ELSE 0))
    /\ mutex' = 0 /\ collecting' = "start" /\ remaining' = remaining - 1
    /\ UNCHANGED <<registered, handle, pc, completed, counts, warned, warnings,
                    accepted, badDrop>>
Collect == BeginScan \/ LockSeries \/ Copy
Done == /\ remaining = 0
        /\ \A w \in Writers : completed[w] = Rounds /\ pc[w] = "ready"
(* Only successful termination may stutter explicitly; TLC checks deadlock. *)
Next == (\E w \in Writers : Writer(w)) \/ Collect \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Collect) /\ (\A w \in Writers : WF_vars(Writer(w)))

TypeOK ==
    /\ registered \in Writers \cup {0} /\ handle \in [Writers -> Writers \cup {0}]
    /\ pc \in [Writers -> {"lookup", "entry", "ready", "record", "warn"}]
    /\ completed \in [Writers -> 0..Rounds] /\ mutex \in 0..Collector
    /\ collecting \in {"start", "read", "copy"} /\ remaining \in 0..Collections
    /\ \A data \in {counts, accepted, pending, snapshot, emitted} :
          data \in [Keys -> 0..(WriterCount * Rounds)]
RegistrationUnique == \A w \in Writers : pc[w] \notin {"lookup", "entry"} =>
    handle[w] = registered /\ handle[w] # 0
SeriesExclusive == /\ (collecting = "copy") <=> (mutex = Collector)
                   /\ \A w \in Writers : (pc[w] = "record") <=> (mutex = w)
CardinalityBounded == Cardinality(Admitted) <= Limit
AdmissionCorrect == ~badDrop /\ counts = accepted
WarningSafety == warnings <= 1 /\ (\A w \in Writers : pc[w] = "warn" => mutex # w)
SnapshotCorrect == ~badSample
AllComplete == <>Done
=======================================================================
