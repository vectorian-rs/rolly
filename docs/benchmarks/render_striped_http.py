"""Render median and full round-to-round range; requires only Python 3."""
import csv
from pathlib import Path
from statistics import median

root = Path(__file__).resolve().parent
with (root / "striped-http.csv").open() as f:
    rows = list(csv.DictReader(f))

svg = ['<svg xmlns="http://www.w3.org/2000/svg" width="850" height="415" viewBox="0 0 850 415" role="img" aria-labelledby="title">',
       '<title id="title">Striping improves hot-counter throughput, but not loopback HTTP request p99</title>',
       '<rect width="100%" height="100%" fill="white"/><g fill="#20354b" font-family="system-ui,sans-serif">']


def text(x, y, msg, size=13):
    svg.append(f'<text x="{x}" y="{y}" font-size="{size}">{msg}</text>')


def line(x1, y1, x2, y2, color, width=1):
    svg.append(f'<line x1="{x1:.2f}" x2="{x2:.2f}" y1="{y1}" y2="{y2}" stroke="{color}" stroke-width="{width}"/>')


text(20, 34, "Does a faster requests_total make GET /checkout faster?", 24)
text(20, 62, "Apple M1 Max  ·  one hot series  ·  markers: round medians  ·  lines: min–max")
colors = {"none": "#758494", "mutex": "#ae420c", "stripes": "#007977"}
for i, (k, name) in enumerate(zip(colors, ["No counter", "Current mutex", "8 writer stripes"])):
    x = 26 + i*168
    line(x-4, 87, x+8, 87, colors[k], 4)
    text(x+16, 92, name)
for path, metric, scale, left, ticks, heading in [
    ("direct", "ops_per_s", 1e6, 20, [0, 40, 80, 120, 160], "Direct counter throughput (M adds/s) ↑"),
    ("http", "p99_ns", 1e3, 440, [0, 100, 200, 300, 400], "Client HTTP round-trip p99 (µs) ↓"),
]:
    text(left, 134, heading, 17)
    offset = left + 40
    transform = lambda v: offset + 320*v/ticks[-1]
    for tick in ticks:
        x = transform(tick)
        line(x, 151, x, 350, "#dde2e8")
        text(x-6, 373, tick)
    for i, writers in enumerate([1, 8, 16]):
        y = 172 + i*75
        text(left, y+5, writers)
        for j,k in enumerate(colors):
            if k == "none" and path == "direct":
                continue
            g = [float(r[metric])/scale for r in rows if r["path"] == path and
                 r["mode"] == k and int(r["workers"]) == writers]
            assert len(g) == (6 if path == "http" else 4)
            yy = y + (j-1)*11
            line(transform(min(g)), yy, transform(max(g)), yy, colors[k], 2)
            svg.append(f'<circle cx="{transform(median(g)):.2f}" cy="{yy}" r="4" fill="{colors[k]}"/>')
text(20, 402, "Rows: 1, 8 and 16 concurrent connections/writers. Collection and OTLP encoding active; no export.")
(root / "striped-http.svg").write_text("\n".join([*svg, "</g></svg>", ""]), encoding="utf-8")
