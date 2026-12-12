"""Run one fresh process per condition; hash seed/traffic identical within a block."""
import argparse
import csv
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile

from run_binding_layout import ROOT, build


def matrix():
    cases = {(mode, "hot", w, 0) for w in [1, 2, 8, 16]
             for mode in ["ordinary", "lookup", "bm", "ba", "bs", "rebind"]}
    cases.update((mode, mix, w, 0) for mix in ["skew", "uniform"] for w in [1, 8, 16]
                 for mode in ["ordinary", "lookup", "bm", "ba", "bs", "select-all", "select-hot", "stripe-hot"])
    cases.update((mode, "hot", 8, rate) for rate in [1, 100]
                 for mode in ["ordinary", "bm", "ba", "bs"])
    return sorted(cases)


def run_policy(exe):
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["round","order","mode","traffic","writers","sample_pct","adds","wall_s",
                     "million_adds_s","samples","add_p99_ns","collections","collect_encode_p50_ns"])
    for block in range(5):
        cases = matrix()
        random.Random(90190 + block).shuffle(cases)
        for order,(mode,mix,w,rate) in enumerate(cases):
            result = subprocess.check_output([exe,mode,mix,str(w),str(rate),str(block)], text=True, timeout=30)
            values = result.strip().split(",")
            assert len(values)==7 and int(values[-2])>0, values
            writer.writerow([block,order,mode,mix,w,rate,*values])
            sys.stdout.flush()


def run_observer(exe):
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["round","order","mode","timer","adds","wall_s","million_adds_s",
                     "retained_timings","sample_p99_ns","collections","collect_encode_p50_ns"])
    for block in range(5):
        cases = [(m,t) for m in ["ordinary","bm","ba","bs"] for t in ["off","sparse","every"]]
        random.Random(90192+block).shuffle(cases)
        for i,(m,t) in enumerate(cases):
            row = subprocess.check_output([exe,m,"hot","8","0",str(block)], text=True,
                                          timeout=30,env={**os.environ,"ROLLY_BINDING_TIMER":t}).strip().split(",")
            assert len(row) == 7 and (int(row[3]) == 0) == (t == "off")
            writer.writerow([block,i,m,t,*row])
            sys.stdout.flush()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--observer", action="store_true", help="compare timer policies instead")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        exe = build(ROOT, Path(tmp)/"binding_paths", os.environ, "binding_paths")
        (run_observer if args.observer else run_policy)(exe)
