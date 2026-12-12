"""Are sparsely timed adds representative? Run separately from the other drivers."""
import csv
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile

from run_counter_factors import binary

if __name__ == "__main__":
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["round","order","mode","timer","adds","wall_s","million_adds_s",
                     "retained_timings","sample_p99_ns","collections","collect_encode_p50_ns"])
    with tempfile.TemporaryDirectory() as tmp:
        exe = binary(8, Path(tmp), "binding_paths")
        for block in range(5):
            cases = [(m,t) for m in ["ordinary","bm","ba","bs"] for t in ["off","sparse","every"]]
            random.Random(90192+block).shuffle(cases)
            for i,(m,t) in enumerate(cases):
                row = subprocess.check_output([exe,m,"hot","8","0",str(block)], text=True,
                                              timeout=30,env={**os.environ,"ROLLY_BINDING_TIMER":t}).strip().split(",")
                assert len(row) == 7 and (int(row[3]) == 0) == (t == "off")
                writer.writerow([block,i,m,t,*row])
                sys.stdout.flush()
