"""Render the committed counter distribution CSVs. Python 3, no dependencies."""

import csv
import math
from pathlib import Path
from statistics import median
from xml.sax.saxutils import escape

HERE = Path(__file__).resolve().parent
KINDS = {"mutex": ("Current mutex", "#334155"),
         "labels8": ("8 label shards", "#b74708"),
         "stripes8": ("8 writer stripes", "#007779")}
TRAFFIC = {"hot": "One hot series", "skew80": "80% hot + 255 other routes",
          "uniform": "Uniform over 256 routes"}
WRITERS = [1, 4, 8]


def rows(name):
    with (HERE / name).open(newline="") as f:
        return list(csv.DictReader(f))


def main():
    timings = rows("counter-distribution.csv")
    samples = {(r["traffic"], int(r["writers"]), r["storage"], int(r["round"])): r
               for r in timings}
    all_kinds = [*KINDS, "frozen1"]
    expected = {(t, w, k, i) for t in TRAFFIC for w in WRITERS
                for k in all_kinds for i in range(len(all_kinds))}
    if set(samples) != expected or len(timings) != len(expected):
        raise ValueError("Incomplete or duplicated timing matrix")

    def result(t, w, k, field):
        return median(float(samples[t, w, k, i][field]) for i in range(len(all_kinds)))

    heap = {(int(r["series"]), r["storage"]): int(r["retained_heap_bytes"])
            for r in rows("counter-distribution-heap.csv")}
    svg = ['<svg xmlns="http://www.w3.org/2000/svg" width="1080" height="920" viewBox="0 0 1080 920" role="img" aria-labelledby="title desc">',
           '<title id="title">Counter contention: one hot route versus many routes</title>',
           '<desc id="desc">Throughput, sampled add p99, and collection time at one, four, and eight writers. Bottom bars show live allocated heap by series count.</desc>',
           '<rect width="100%" height="100%" fill="white"/>',
           '<g font-family="system-ui,sans-serif" fill="#192a40">']

    def label(x, y, msg, size=13, anchor="start", bold=False):
        weight = 700 if bold else 400
        svg.append(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-size="{size}" font-weight="{weight}">{escape(str(msg))}</text>')

    def line(x1, y1, x2, y2, color="#dbe2e8", width=1):
        svg.append(f'<line x1="{x1:.2f}" x2="{x2:.2f}" y1="{y1:.2f}" y2="{y2:.2f}" stroke="{color}" stroke-width="{width}"/>')

    def marker(x, y, k):
        color = KINDS[k][1]
        if k == "mutex":
            shape = f'<circle cx="{x:.2f}" cy="{y:.2f}" r="5"'
        elif k == "labels8":
            shape = f'<rect x="{x-3.5:.2f}" y="{y-3.5:.2f}" width="7" height="7"'
        else:
            shape = f'<path d="M {x:.2f} {y-4:.2f} l 4 7 h -8 Z"'
        svg.append(f'{shape} fill="{color}"/>')

    label(26, 42, "Where should a shared counter split its writes?", 29, bold=True)
    label(26, 71, "Rolly • Apple M1 Max • warmed two-label series • collection active • medians of four rounds", 16)
    for i, (k, (name, color)) in enumerate(KINDS.items()):
        x = 33 + 182 * i
        line(x-7, 103, x+12, 103, color, 2)
        marker(x+2, 103, k)
        label(x+20, 108, name, 15, bold=True)

    metrics = [("million_updates_s", "Aggregate writes", "M updates/s ↑", 1, False),
               ("record_p99_ns", "Sampled add p99", "µs ↓ • log scale", 1000, True),
               ("collect_encode_p50_us", "Collect + encode", "p50 µs ↓ • log scale", 1, True)]
    for j, (field, name, unit, divisor, log) in enumerate(metrics):
        y = 188 + j * 165
        label(22, y+45, name, 15, bold=True)
        label(22, y+67, unit, 13)
        data = [result(t, w, k, field)/divisor for t in TRAFFIC for w in WRITERS for k in KINDS]
        if log:
            low = math.floor(math.log10(min(data)))
            high = max(low+1, math.ceil(math.log10(max(data))))
            ticks = [10.0**e for e in range(low, high+1)]
            def frac(v):
                return (math.log10(v)-low)/(high-low)
        else:
            step = 10**math.floor(math.log10(max(data)))
            top = math.ceil(max(data)/step*2)*step/2
            ticks = [0, top/2, top]
            def frac(v):
                return v/top
        for col, (t, traffic_label) in enumerate(TRAFFIC.items()):
            x = 200 + col * 290
            if j == 0:
                label(x+101, y-24, traffic_label, 16, "middle", True)
            def ypos(v):
                return y+100-100*frac(v)
            for tick in ticks:
                ty = ypos(tick)
                line(x-5, ty, x+213, ty)
                label(x-10, ty+4, f"{tick:g}", 12, "end")
            for k, (_, color) in KINDS.items():
                points = [(x+104*i, ypos(result(t,w,k,field)/divisor))
                          for i,w in enumerate(WRITERS)]
                for a, b in zip(points, points[1:]):
                    line(*a, *b, color, 2)
                for px, py in points:
                    marker(px, py, k)
            for i, w in enumerate(WRITERS):
                label(x+104*i, y+121, w, 12, "middle")
            if j == 2:
                label(x+104, y+142, "concurrent writers", 12, "middle")

    line(24, 682, 1055, 682)
    label(24, 716, "Retained heap after warming", 21, bold=True)
    label(24, 740, "KiB requested, not RSS. Each panel has its own scale.", 14)
    for i, n in enumerate((1, 256)):
        x = 28+i*523
        label(x, 773, f"{n} series", 15, bold=True)
        peak = max(heap[n,k] for k in KINDS)
        for j, (k, (name, color)) in enumerate(KINDS.items()):
            y = 795+j*25
            width = 222*heap[n,k]/peak
            label(x, y+4, name)
            line(x+120, y, x+120+width, y, color, 8)
            label(x+131+width, y+4, f"{heap[n,k]/1024:.2f}")
    label(24, 896, "Striped writes use a frozen label directory and distinct stripes in these runs; see the CSV for the one-cell control.", 14)
    (HERE / "counter-distribution.svg").write_text("\n".join([*svg, "</g></svg>", ""]), encoding="utf-8")


if __name__ == "__main__":
    main()
