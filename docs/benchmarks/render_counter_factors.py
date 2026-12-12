"""Read run_counter_factors.py output. Draw medians and interquartile ranges."""
import csv
from collections import defaultdict
from pathlib import Path
from statistics import median, quantiles

HERE = Path(__file__).resolve().parent


def grouped():
    groups = defaultdict(list)
    with (HERE / "counter-factors.csv").open() as f:
        for r in csv.DictReader(f):
            key = r["path"], int(r["build_cells"]), int(r["writers"]), int(r["collect"])
            groups[key].append(float(r["million_updates_s"]))
    return groups


def summary(seq):
    q1, _, q3 = quantiles(seq, method="inclusive")
    return q1, median(seq), q3


def main():
    g = grouped()
    svg = ['<svg xmlns="http://www.w3.org/2000/svg" width="1060" height="395" viewBox="0 0 1060 395" role="img" aria-labelledby="title">',
           '<title id="title">Same counter series: aggregate throughput by writer count and single-writer lookup costs</title>',
           '<rect width="100%" height="100%" fill="white"/><g font-family="system-ui,sans-serif" fill="#192a40">']

    def txt(x, y, msg, size=13, anchor="start"):
        svg.append(f'<text x="{x:.2f}" y="{y:.2f}" font-size="{size}" text-anchor="{anchor}">{msg}</text>')

    def line(x1, y1, x2, y2, color, width=1):
        svg.append(f'<line x1="{x1:.2f}" y1="{y1:.2f}" x2="{x2:.2f}" y2="{y2:.2f}" stroke="{color}" stroke-width="{width}"/>')

    def dot(x, y, color):
        svg.append(f'<circle cx="{x:.2f}" cy="{y:.2f}" r="3.5" fill="{color}"/>')

    txt(24, 35, "One hot series: what changes when writers share a cell?", 25)
    txt(24, 60, "Apple M1 Max (8 performance + 2 efficiency cores)  ·  periodic OTLP encode  ·  seven randomized blocks")
    colors = ["#334155", "#a24012", "#007779", "#5849a5"]
    left = [("mutex", 8, "Mutex"), ("full", 1, "1 cell"), ("full", 8, "8 cells"), ("full", 16, "16 cells")]
    ws = [1, 2, 4, 8, 10, 16]
    top = 25 * (int(max(max(g[path,c,w,1]) for path,c,_ in left for w in ws) / 25) + 1)
    x = lambda w: 60 + (w-1)*31
    y = lambda rate: 301 - rate * 172/top
    txt(25, 99, "Aggregate M adds/s (higher is better)", 17)
    for tick in range(0, top+1, 25):
        line(60, y(tick), x(16), y(tick), "#d8dfe4")
        txt(53, y(tick)+4, tick, 11, "end")
    for w in ws:
        txt(x(w), 319, w, 12, "middle")
    txt(269, 338, "Concurrent writers", 12, "middle")
    for i, (path, cells, label) in enumerate(left):
        prev = None
        for w in ws:
            lo,m,hi = summary(g[path,cells,w,1])
            pos = x(w), y(m)
            if prev:
                line(*prev, *pos, colors[i], 2)
            line(x(w), y(lo), x(w), y(hi), colors[i], 2)
            dot(*pos, colors[i])
            prev = pos
        lx = 60+102*i
        line(lx, 361, lx+13, 361, colors[i], 3)
        txt(lx+18, 365, label)
    txt(572, 99, "Single writer: amortized ns/add (lower is better)", 17)
    controls = [("mutex", "Full mutex"), ("full", "Full 8-cell counter"),
                ("live", "Live bucket"), ("pinned", "Pinned bucket"), ("bound", "Bound row")]
    ns = [[1000/v for v in g[path,8,1,1]] for path,_ in controls]
    scale = 220/max(max(vals) for vals in ns)
    for i, ((_, label), vals) in enumerate(zip(controls, ns)):
        lo,m,hi = summary(vals)
        yy = 141+i*37
        txt(572, yy+4, label)
        color = colors[0] if i == 0 else colors[2]
        line(716, yy, 716+m*scale, yy, color, 7)
        line(716+lo*scale, yy-5, 716+lo*scale, yy+5, color)
        line(716+hi*scale, yy-5, 716+hi*scale, yy+5, color)
        txt(730+max(m,hi)*scale, yy+4, f"{m:.1f}")
    txt(572, 337, "Bars/points: medians. Whiskers: interquartile range.")
    txt(572, 361, "The last three controls update the same production row.")
    (HERE/"counter-factors.svg").write_text("\n".join([*svg, "</g></svg>", ""]), encoding="utf-8")


if __name__ == "__main__":
    main()
