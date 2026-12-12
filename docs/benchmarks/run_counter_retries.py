"""Run separately from timing. Stdlib only; redirect stdout to CSV."""
import csv
from pathlib import Path
import random
import subprocess
import sys
import tempfile

from run_counter_factors import binary

if __name__ == "__main__":
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["round","cells","writers","active_cells","max_writers_per_cell",
                     "updates","extra_closure_evaluations"])
    with tempfile.TemporaryDirectory() as tmp:
        bins = {c: binary(c, Path(tmp), "counter_retries") for c in [1,16,8]}
        for block in range(5):
            cases = [(c,n) for c in bins for n in (1,8,16)]
            random.Random(9016+block).shuffle(cases)
            for c,n in cases:
                row = subprocess.check_output([bins[c], str(n)], text=True).strip().split(",")
                assert list(map(int,row[:4])) == [c,n,min(c,n),-(-n//c)]
                writer.writerow([block,*row])
                sys.stdout.flush()
