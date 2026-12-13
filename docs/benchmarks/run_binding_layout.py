"""Second iteration: isolate cell size/width WITHOUT adding library switches.
Build HEAD in a temporary local clone. Never edit the caller's tree. Produces
two CSVs (timings and retained heap) in the output directory.
"""
import argparse
import csv
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]


def build(repo, dest, env, target):
    raw = subprocess.check_output(
        ["cargo", "build", "--release", "--locked", "-p", "rolly", "--bench", target,
         "--features", "_bench,experimental-striped-counter", "--message-format=json-render-diagnostics"],
        cwd=repo, env=env, text=True)
    artifact, = [a["executable"] for a in map(json.loads, raw.splitlines())
                 if a["reason"] == "compiler-artifact" and a["target"]["name"] == target
                 and a.get("executable")]
    return shutil.copy2(artifact, dest)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "docs/benchmarks")
    parser.add_argument("--rev", default="HEAD")
    args = parser.parse_args()
    rev = subprocess.check_output(["git","rev-parse","--verify",f"{args.rev}^{{commit}}"],cwd=ROOT,text=True).strip()
    args.out.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        repo = tmp/"repo"
        subprocess.run(["git","clone","-q","--local","--no-checkout",str(ROOT),str(repo)],check=True)
        subprocess.run(["git","checkout","-q","--detach",rev],cwd=repo,check=True)
        src = repo/"rolly/src/metrics/striped/row.rs"
        width_src = repo/"rolly/src/metrics/striped.rs"
        width_original = width_src.read_text()
        assert width_original.count("const STRIPES: usize = 8;") == 1, "unexpected stripe count"
        original = src.read_text()
        assert original.count("#[repr(align(128))]")==1, "unexpected Cell declaration"
        bins = {}
        # Build everything before collecting times. Prefer the normal target
        # cache when available; the experimental sources live only in tmp.
        env = {**os.environ,"CARGO_TARGET_DIR":os.environ.get("CARGO_TARGET_DIR",str(ROOT/"target"))}
        with (args.out/"binding-layout-heap.csv").open("w") as f:
            writer=csv.writer(f,lineterminator="\n")
            writer.writerow(["cells","align_bytes","series","mode","handles","retained_bytes"])
            for width,pad in [(8,8),(8,64),(8,128),(16,128)]:
                src.write_text(original.replace("#[repr(align(128))]",f"#[repr(align({pad}))]"))
                width_src.write_text(width_original.replace("const STRIPES: usize = 8;", f"const STRIPES: usize = {width};"))
                key=f"{width}-{pad}"
                bins[width,pad]=build(repo,tmp/f"time-{key}",env,"binding_paths")
                exe=build(repo,tmp/f"heap-{key}",env,"binding_heap")
                out=subprocess.check_output([exe],text=True)
                for r in csv.DictReader(out.splitlines()):
                    writer.writerow([width,pad,r["series"],r["mode"],r["handles"],r["retained_bytes"]])
        cases=[(w,p,m,t,n) for w,p in bins for m,t,n in
               [("bs","hot",1),("bs","hot",8),("bs","hot",16),("bs","skew",8),
                ("select-hot","skew",8),("bs","uniform",8)]]
        with (args.out/"binding-layout.csv").open("w") as f:
            writer=csv.writer(f,lineterminator="\n")
            writer.writerow(["round","order","cells","align_bytes","mode","traffic","writers",
                             "adds","wall_s","million_adds_s","samples","add_p99_ns","collections","collect_encode_p50_ns"])
            for block in range(5):
                order=cases.copy()
                random.Random(90191+block).shuffle(order)
                for i,(w,p,m,t,n) in enumerate(order):
                    out=subprocess.check_output([bins[w,p],m,t,str(n),"0",str(block)],text=True,timeout=30)
                    vals=out.strip().split(",")
                    assert len(vals)==7 and int(vals[-2])>0
                    writer.writerow([block,i,w,p,m,t,n,*vals])
                    f.flush()


if __name__=="__main__":
    main()
