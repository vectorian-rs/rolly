"""Render throughput vs retained heap from measured medians. Python stdlib only."""
import csv
from collections import defaultdict
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parent


def read(name):
    with (ROOT/name).open() as f:
        return list(csv.DictReader(f))


def main():
    timings = defaultdict(list)
    for r in read("binding-paths.csv"):
        if (r["traffic"], r["writers"], r["sample_pct"]) == ("skew", "8", "0"):
            timings[r["mode"]].append(float(r["million_adds_s"]))
    heap = {r["mode"]: int(r["retained_bytes"])/1024 for r in read("binding-heap.csv")
            if r["series"] == "256"}
    layout = defaultdict(list)
    for r in read("binding-layout.csv"):
        if (r["traffic"], r["writers"], r["cells"], r["mode"]) == ("hot","8","8","bs"):
            layout[int(r["align_bytes"])].append(float(r["million_adds_s"]))
    assert all(len(g)==5 for g in [*timings.values(),*layout.values()])
    svg = ['<svg xmlns="http://www.w3.org/2000/svg" width="1040" height="526" viewBox="0 0 1040 526" role="img" aria-labelledby="title">',
           '<title id="title">Bound counter policies: recording speed vs retained heap with 80% of adds on one route</title>',
           '<rect width="100%" height="100%" fill="white"/><g font-family="system-ui,sans-serif" fill="#192a40">']

    def label(x,y,msg,size=14):
        svg.append(f'<text x="{x:.2f}" y="{y}" font-size="{size}">{msg}</text>')

    def bar(x,y,v,scale,color):
        svg.append(f'<rect x="{x:.2f}" y="{y-11}" height="12" width="{v*scale:.2f}" fill="{color}"/>')
        label(x+v*scale+6,y,f"{v:.1f}")

    label(22,35,"Bind a route once. Which routes need stripes?",27)
    label(22,61,"Apple M1 Max  ·  8 writers  ·  80% on one route, 20% on 255 others  ·  periodic OTLP encode  ·  medians of five rounds")
    label(22,107,"Policy",18)
    label(315,107,"M adds/s ↑",18)
    label(690,107,"Retained heap, KiB ↓",18)
    names = [("ordinary","Ordinary add"),("bm","Bind all: mutex"),("ba","Bind all: compact atomic"),
             ("select-hot","Bind + stripe hot route only"),("stripe-hot","Bind hot only; stripe every route"),
             ("select-all","Bind all; stripe hot route only"),("bs","Bind + stripe all routes")]
    for j,(key,name) in enumerate(names):
        y = 142 + j*33
        label(22,y,name)
        bar(315,y,median(timings[key]),280/max(map(median,timings.values())),"#087970")
        bar(690,y,heap[key],240/max(heap.values()),"#975018")
    label(22,400,"Separate test: same eight writers on one bound route, eight cells, changing only cell alignment",17)
    for i,align in enumerate((8,64,128)):
        x=22+335*i
        label(x,435,f"{align}-byte cells")
        bar(x,461,median(layout[align]),230/max(map(median,layout.values())),"#355891")
    label(22,503,"These are counter-loop updates/s, not HTTP requests/s. Heap includes retained handles, not process RSS.")
    (ROOT/"binding-paths.svg").write_text("\n".join([*svg,"</g></svg>",""]),encoding="utf-8")


if __name__ == "__main__":
    main()
