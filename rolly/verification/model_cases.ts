// Negative controls must reach the named violation, never merely fail TLC.
type Profile = { name: string; profile: string };
export type Case = Profile & (
  | { kind: "check" | "extended"; expected?: never }
  | { kind: "mutations"; expected: string; before: string; after: string }
  | { kind: "witnesses"; expected: "WitnessAbsent"; reachable: string }
);
const mutation = (name: string, profile: string, expected: string, before: string, after: string): Case =>
  ({ kind: "mutations", name: `mutation-${name}`, profile, expected, before, after });
const witness = (name: string, profile: string, reachable: string): Case =>
  ({ kind: "witnesses", name: `witness-${name}`, profile, expected: "WitnessAbsent", reachable });
const tla = String.raw;

export const cases: Case[] = [
  ...["exporter", "exporter_buffer", "exporter_eviction", "exporter_boundary", "exporter_snapshot",
    "spool_replay", "spool_replay_endpoints", "spool_replay_healthy", "spool_replay_boundary",
    "metrics_registry"].map((profile): Case => ({ kind: "check", name: profile, profile })),
  { kind: "extended", name: "metrics_registry_extended", profile: "metrics_registry_extended" },

  mutation("flight-cap", "exporter", "FlightBounded",
    tla`Cost(Prefix(queues[s], n)) + FlightBytes <= ByteLimit \div 2`,
    "Cost(Prefix(queues[s], n)) + FlightBytes <= ByteLimit"),
  mutation("early-ack", "exporter", "DrainSafety",
    tla`/\ Draining /\ Busy = {} /\ BeforeBarrier = {}`, tla`/\ Draining /\ BeforeBarrier = {}`),
  mutation("flush-barrier", "exporter_eviction", "WithinBarrier",
    tla`~Draining \/ \A p \in SeqSet(Prefix(queues[s], n)) : p < barrier`, "TRUE"),
  mutation("snapshot-parallel", "exporter_snapshot", "SnapshotBounded",
    "pending # 0 /\\ SnapFlight = {}", "pending # 0"),
  mutation("snapshot-spill", "exporter_snapshot", "NoSnapshotSpill",
    tla`spill == j.kind = "data" /\ DiskEnabled`, "spill == DiskEnabled"),
  mutation("merged-consume", "spool_replay", "NoPrematureConsume",
    'IF Settled(s, v) THEN "consume" ELSE "report"',
    tla`IF v \in {"Taken", "Refused"} THEN "consume" ELSE "report"`),
  mutation("failed-holdback", "spool_replay", "ReplayProtocol",
    "holdBack' = [holdBack EXCEPT ![s] = down]", tla`holdBack' = [holdBack EXCEPT ![s] = down \/ failed]`),
  mutation("early-replay", "spool_replay_endpoints", "ReplayProtocol",
    tla`phase[s] = "idle" /\ wait[s] = 0`, 'phase[s] = "idle"'),

  mutation("bypass-mutex", "metrics_registry", "SeriesExclusive",
    tla`completed[w] < Rounds /\ mutex = 0`, "completed[w] < Rounds"),
  mutation("registration-race", "metrics_registry", "RegistrationUnique",
    "registered' = IF registered = 0 THEN w ELSE registered", "registered' = w"),
  mutation("over-admit", "metrics_registry", "CardinalityBounded",
    "Cardinality(Admitted) < Limit", "Cardinality(Admitted) <= Limit"),
  mutation("drop-existing", "metrics_registry", "AdmissionCorrect",
    tla`counts[k] > 0 \/ Cardinality(Admitted) < Limit`, "Cardinality(Admitted) < Limit"),
  mutation("lost-update", "metrics_registry", "AdmissionCorrect",
    "[counts EXCEPT ![k] = @ + 1]", "[counts EXCEPT ![k] = 1]"),
  mutation("repeat-warning", "metrics_registry", "WarningSafety",
    "IF warned THEN warnings ELSE warnings + 1", "warnings + 1"),
  mutation("repeat-exemplar", "metrics_registry", "SnapshotCorrect",
    "emitted' = pending /\\ pending' = Zero", "emitted' = pending /\\ pending' = pending"),

  witness("registration-race", "metrics_registry", tla`\A w \in Writers : pc[w] = "entry"`),
  witness("collector-contention", "metrics_registry", tla`collecting = "read" /\ mutex \in Writers`),
  witness("overflow-and-update", "metrics_registry", tla`warned /\ \E k \in Keys : counts[k] > 1`),
  witness("exemplar-consumed", "metrics_registry", tla`remaining = 0 /\ snapshot # Zero /\ emitted = Zero`),
  // Each charge fits individually: an open-ingress drop here is a real eviction.
  witness("eviction", "exporter_eviction", tla`dropped # {} /\ ~closed`),
  witness("snapshot-overlap", "exporter_snapshot", tla`pending # 0 /\ SnapFlight # {}`),
  witness("snapshot-outage", "exporter_snapshot",
    tla`\E k \in Slots : jobs[k].kind = "snapshot" /\ jobs[k].verdict = "Down"`),
  witness("post-barrier", "exporter_eviction",
    tla`control = "flushDrain" /\ \E p \in QueueIds(queues) : p >= barrier`),
  witness("waiting-backlog", "spool_replay_endpoints",
    tla`\E s \in Signals : wait[s] > 0 /\ ForSignal(s) # {} /\ phase[s] = "idle"`),
  witness("split", "spool_replay", tla`\E s \in Signals : phase[s] = "report" /\ Split(s, result[s])`),
  witness("retention-race", "spool_replay", tla`\E s \in InReplay : SeqSet(chunk[s]) \cap discarded # {}`),
  witness("partial-consume", "spool_replay",
    tla`\E i \in Present(segments) : offsets[i] > 0 /\ restarts < RestartBudget`),
  witness("duplicate", "spool_replay", "~NoDuplicateDelivery"),
];
