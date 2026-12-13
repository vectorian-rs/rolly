"""Run each comparison_otel case twice in fresh processes, in opposite orders."""

import argparse
import csv
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "binary", type=Path, help="optimized comparison_otel executable"
    )
    parser.add_argument("output", type=Path, help="new results directory")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    listing = subprocess.check_output([binary, "--list"], text=True)
    cases = [
        line.split(":")[0]
        for line in listing.splitlines()
        if line.endswith(": benchmark")
    ]
    if not cases or len(cases) != len(set(cases)):
        raise ValueError("Missing or duplicate Criterion cases")
    args.output.mkdir(parents=True)
    with (
        (args.output / "estimates.csv").open("w", newline="") as estimates,
        (args.output / "samples.csv").open("w", newline="") as raw,
    ):
        summary = csv.writer(estimates, lineterminator="\n")
        samples = csv.writer(raw, lineterminator="\n")
        summary.writerow(["run", "case", "slope_ns", "lower_95_ns", "upper_95_ns"])
        samples.writerow(["run", "sample", "iterations", "elapsed_ns"])
        # Keep the two libraries adjacent and reverse the case order on pass two.
        for order, names in [("forward", cases), ("reverse", cases[::-1])]:
            for i, case in enumerate(names, 1):
                run = f"{order}-{i:02}"
                print(run, case, flush=True)
                with tempfile.TemporaryDirectory() as home:
                    subprocess.run(
                        [
                            binary,
                            "--bench",
                            "--exact",
                            case,
                            "--noplot",
                            "--warm-up-time",
                            "0.4",
                            "--measurement-time",
                            "1",
                            "--sample-size",
                            "20",
                        ],
                        check=True,
                        env=dict(os.environ, CRITERION_HOME=home),
                    )
                    result = Path(home) / case / "new"
                    data = json.loads((result / "sample.json").read_text())
                    slope = json.loads((result / "estimates.json").read_text())["slope"]
                    ci = slope["confidence_interval"]
                    if len(data["iters"]) != 20 or len(data["times"]) != 20:
                        raise ValueError(f"Incomplete samples: {case}")
                    summary.writerow(
                        [
                            run,
                            case,
                            slope["point_estimate"],
                            ci["lower_bound"],
                            ci["upper_bound"],
                        ]
                    )
                    for j, (n, t) in enumerate(zip(data["iters"], data["times"]), 1):
                        samples.writerow([run, j, int(n), t])


if __name__ == "__main__":
    main()
