#!/usr/bin/env python3
"""Run bounded current-exporter TLC profiles, with optional negative checks.

Uses only Python's standard library and Java. All TLC files/state live in a
scratch directory; --log-dir preserves logs, including expected counterexamples.
No network access or changes to the checkout are required.
"""

import argparse
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


SPECS = Path(__file__).resolve().parent / "specs"
CASES = {
    "exporter": "exporter",
    "exporter_buffer": "exporter",
    "exporter_eviction": "exporter",
    "exporter_boundary": "exporter",
    "spool_replay": "spool_replay",
    "spool_replay_endpoints": "spool_replay",
    "spool_replay_healthy": "spool_replay",
    "spool_replay_boundary": "spool_replay",
}


def run(jar, workers, name, model, config, source, logs, expected=None):
    with tempfile.TemporaryDirectory(prefix="rolly-tlc-") as temporary:
        work = Path(temporary)
        (work / f"{model}.tla").write_text(source)
        (work / "case.cfg").write_text(config)
        result = subprocess.run(
            ["java", "-XX:+UseParallelGC", "-Xmx2g", "-cp", str(jar),
             "tlc2.TLC", f"{model}.tla", "-config", "case.cfg",
             "-workers", str(workers), "-metadir", str(work / "states")],
            cwd=work, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True, timeout=600,
        )
        output = result.stdout
        if logs:
            (logs / f"{name}.log").write_text(output)
        if expected:
            ok = result.returncode != 0 and f"Error: Invariant {expected} is violated." in output
        else:
            ok = result.returncode == 0 and "Model checking completed. No error has been found." in output
        summary = [line for line in output.splitlines()
                   if re.search(r"states generated, .*distinct states found", line)]
        print(f"{'PASS' if ok else 'FAIL'} {name}"
              f"{' (expected counterexample: ' + expected + ')' if expected else ''}"
              f"{': ' + summary[-1] if summary else ''}", flush=True)
        if not ok:
            print(output, flush=True)
            raise SystemExit(1)


def safety_config(config):
    # Negative checks should fail a named invariant, not a liveness property.
    return re.sub(r"^PROPERT(?:Y|IES) .*$", "", config, flags=re.MULTILINE)


def replace_once(source, old, new):
    if source.count(old) != 1:
        raise ValueError(f"Mutation no longer has a unique target: {old!r}")
    return source.replace(old, new, 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jar", required=True, type=Path, help="Path to tla2tools.jar")
    parser.add_argument("--workers", default=4, type=int)
    parser.add_argument("--case", action="append", choices=CASES,
                        help="Only run these positive profiles (repeatable)")
    parser.add_argument("--negative-checks", action="store_true",
                        help="Also require mutation failures and reachable witnesses")
    parser.add_argument("--log-dir", type=Path)
    args = parser.parse_args()
    jar = args.jar.expanduser().resolve()
    if not jar.is_file() or not shutil.which("java") or args.workers < 1:
        parser.error("a readable jar, java on PATH, and positive worker count are required")
    logs = args.log_dir.resolve() if args.log_dir else None
    if logs:
        logs.mkdir(parents=True, exist_ok=True)

    def check(name, model, config, source, expected=None):
        run(jar, args.workers, name, model, config, source, logs, expected)

    for case in args.case or CASES:
        model = CASES[case]
        check(case, model, (SPECS / f"{case}.cfg").read_text(),
              (SPECS / f"{model}.tla").read_text())

    if not args.negative_checks:
        return
    exporter = (SPECS / "exporter.tla").read_text()
    replay = (SPECS / "spool_replay.tla").read_text()
    exporter_cfg = safety_config((SPECS / "exporter.cfg").read_text())
    replay_cfg = safety_config((SPECS / "spool_replay.cfg").read_text())
    # Removing the half-budget restriction must be detected.
    mutated = replace_once(exporter,
        "Cost(Prefix(queues[s], n)) + FlightBytes <= ByteLimit \\div 2",
        "Cost(Prefix(queues[s], n)) + FlightBytes <= ByteLimit")
    check("mutation-flight-cap", "exporter", exporter_cfg, mutated, "FlightBounded")
    # Acknowledging a barrier while a job is still held must be detected.
    mutated = replace_once(exporter,
        "/\\ Draining /\\ Busy = {} /\\ BeforeBarrier = {}",
        "/\\ Draining /\\ BeforeBarrier = {}")
    check("mutation-early-ack", "exporter", exporter_cfg, mutated, "DrainSafety")
    # Consuming a refused MERGED request loses potentially valid batches.
    mutated = replace_once(replay,
        'IF Settled(s, v) THEN "consume" ELSE "report"',
        'IF v \\in {"Taken", "Refused"} THEN "consume" ELSE "report"')
    check("mutation-merged-consume", "spool_replay", replay_cfg, mutated, "NoPrematureConsume")
    # Authentication/server replay failures must not hold back live traffic.
    mutated = replace_once(replay,
        "holdBack' = [holdBack EXCEPT ![s] = down]",
        "holdBack' = [holdBack EXCEPT ![s] = down \\/ failed]")
    check("mutation-failed-holdback", "spool_replay", replay_cfg, mutated, "ReplayProtocol")
    # At least one real eviction (not oversized/closed rejection) is reachable:
    # every charge in this profile fits individually and ingress is open.
    for name, cfg, expression in [
        ("eviction", "exporter_eviction", "~(dropped # {} /\\ ~closed)"),
        ("snapshot-overlap", "exporter", "~(pending # 0 /\\ SnapFlight # {})"),
    ]:
        witness = replace_once(exporter, "=============================================================================",
            f"WitnessAbsent == {expression}\n=============================================================================")
        check(f"witness-{name}", "exporter",
              safety_config((SPECS / f"{cfg}.cfg").read_text()) + "\nINVARIANT WitnessAbsent\n",
              witness, "WitnessAbsent")
    # Witness checks deliberately negate desired REACHABILITY, not safety.
    # Each must produce a counterexample; this guards against vacuous coverage.
    witnesses = {
        "split": '~(\\E s \\in Signals : phase[s] = "report" /\\ Split(s, result[s]))',
        "retention-race": '~(\\E s \\in InReplay : SeqSet(chunk[s]) \\cap discarded # {})',
        "partial-consume": '~(\\E i \\in Present(segments) : offsets[i] > 0 /\\ restarts < RestartBudget)',
        "duplicate": "NoDuplicateDelivery",
    }
    for name, expression in witnesses.items():
        witness = replace_once(replay, "=============================================================================",
            f"WitnessAbsent == {expression}\n=============================================================================")
        check(f"witness-{name}", "spool_replay",
              replay_cfg + "\nINVARIANT WitnessAbsent\n", witness, "WitnessAbsent")


if __name__ == "__main__":
    main()
