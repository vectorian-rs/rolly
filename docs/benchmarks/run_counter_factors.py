"""Build all three binaries first, then run one isolated process per observation.
From any directory: python3 docs/benchmarks/run_counter_factors.py > results.csv
"""
import argparse
import csv
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SEED = 90317


def binary(cells, dest, target="counter_factors"):
    cmd = ["cargo", "build", "--locked", "--release", "-p", "rolly", "--bench",
           target, "--features", "_bench,experimental-striped-counter",
           "--message-format=json-render-diagnostics"]
    result = subprocess.run(cmd, check=True, stdout=subprocess.PIPE, text=True, cwd=ROOT,
                            env={**os.environ, "ROLLY_BENCH_COUNTER_CELLS": str(cells)})
    executable, = [a["executable"] for a in map(json.loads, result.stdout.splitlines())
                   if a["reason"] == "compiler-artifact" and a.get("executable")
                   and a["target"]["name"] == target]
    return shutil.copy2(executable, dest / f"cells-{cells}")


def matrix():
    cases = {(p, cells, w, True) for w in [1, 2, 4, 8, 10, 16]
             for p, cells in [("mutex", 8), ("full", 1), ("full", 8), ("full", 16)]}
    cases.update(("bound", c, w, True) for c in [1, 8, 16] for w in [1, 8, 16])
    cases.update((p, 8, 1, True) for p in ["live", "pinned"])
    cases.update((p, 8, w, False) for w in [1, 8, 16] for p in ["mutex", "full"])
    return sorted(cases)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--ms", type=int, default=600)
    args = parser.parse_args()
    if args.rounds < 1 or args.ms < 1:
        parser.error("rounds and window must be positive")
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["round", "order", "path", "writers", "collect", "build_cells",
                     "updates", "wall_s", "million_updates_s", "avg_cpu_cores",
                     "slowest_writer_updates", "fastest_writer_updates", "collections"])
    with tempfile.TemporaryDirectory() as tmp:
        bins = {c: binary(c, Path(tmp)) for c in [1, 16, 8]}
        for block in range(args.rounds):
            cases = matrix()
            random.Random(SEED+block).shuffle(cases)
            for order, (path, cells, workers, collect) in enumerate(cases):
                out = subprocess.check_output([bins[cells], path, str(workers),
                                               str(collect).lower(), str(args.ms)], text=True,
                                              timeout=(args.ms / 1000) + 60)
                values = out.strip().split(",")
                assert len(values) == 8 and int(values[0]) == cells, out
                assert (int(values[-1]) > 0) == collect or args.ms < 50, out
                writer.writerow([block, order, path, workers, int(collect), *values])
                sys.stdout.flush()


if __name__ == "__main__":
    main()
