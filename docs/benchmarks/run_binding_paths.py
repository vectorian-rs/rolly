"""Run one fresh process per condition; hash seed/traffic identical within a block."""
import csv
from pathlib import Path
import random
import subprocess
import sys
import tempfile

from run_counter_factors import binary


def matrix():
    cases = {(mode, "hot", w, 0) for w in [1, 2, 8, 16]
             for mode in ["ordinary", "lookup", "bm", "ba", "bs", "rebind"]}
    cases.update((mode, mix, w, 0) for mix in ["skew", "uniform"] for w in [1, 8, 16]
                 for mode in ["ordinary", "lookup", "bm", "ba", "bs", "select-all", "select-hot", "stripe-hot"])
    cases.update((mode, "hot", 8, rate) for rate in [1, 100]
                 for mode in ["ordinary", "bm", "ba", "bs"])
    return sorted(cases)


if __name__ == "__main__":
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["round","order","mode","traffic","writers","sample_pct","adds","wall_s",
                     "million_adds_s","samples","add_p99_ns","collections","collect_encode_p50_ns"])
    with tempfile.TemporaryDirectory() as tmp:
        exe = binary(8, Path(tmp), "binding_paths")
        for block in range(5):
            cases = matrix()
            random.Random(90190 + block).shuffle(cases)
            for order,(mode,mix,w,rate) in enumerate(cases):
                result = subprocess.check_output([exe,mode,mix,str(w),str(rate),str(block)], text=True, timeout=30)
                values = result.strip().split(",")
                assert len(values)==7 and int(values[-2])>0, values
                writer.writerow([block,order,mode,mix,w,rate,*values])
                sys.stdout.flush()
