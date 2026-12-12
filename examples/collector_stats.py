"""Summarize one demo Collector's /metrics endpoint or a saved scrape.

Use one Collector per workload for per-app counts. The totals cover that
Collector's lifetime, not a particular run ID (which is an OTLP resource field).
"""

import argparse
import json
from pathlib import Path
import re
from urllib.request import urlopen


SAMPLE = re.compile(r"^(\w+)(?:\{([^}]*)\})?\s+(\S+)")


def read(source):
    if source.startswith(("http://", "https://")):
        with urlopen(source, timeout=5) as response:
            return response.read().decode("utf-8")
    return Path(source).read_text(encoding="utf-8")


def summarize(text):
    samples = []
    for line in text.splitlines():
        if match := SAMPLE.match(line):
            metric, labels, value = match.groups()
            samples.append((metric, labels or "", float(value)))

    def total(metric, label=None):
        values = [value for name, labels, value in samples
                  if name == metric and (label is None or label in labels.split(","))]
        return sum(values) if values else None

    def byte_total(metric, label):
        value = total(metric, label)
        return int(value) if value is not None else None

    def http(side):
        post = 'http_request_method="POST"'
        prefix = f"http_{side}_request_"
        seconds = total(prefix + "duration_seconds_sum", post)
        count = total(prefix + "duration_seconds_count", post)
        return {
            "http_requests": int(count) if count is not None else None,
            "mean_http_ms": round(seconds * 1000 / count, 3) if seconds is not None and count else None,
            "request_body_bytes": byte_total(prefix + "body_size_bytes_sum", post),
            "response_body_bytes": byte_total(f"http_{side}_response_body_size_bytes_sum", post),
        }

    signals = {
        unit: {
            kind: int(total(f"otelcol_{name}_{unit}_total") or 0)
            for kind, name in [
                ("received", "receiver_accepted"),
                ("refused", "receiver_refused"),
                ("forwarded", "exporter_sent"),
                ("send_failed", "exporter_send_failed"),
            ]
        }
        for unit in ("spans", "log_records", "metric_points")
    }
    return {
        "signals": signals,
        "app_to_collector": http("server"),
        "collector_to_honeycomb": http("client"),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", nargs="?", default="http://127.0.0.1:18888/metrics",
                        help="local Collector metrics URL or saved Prometheus scrape")
    args = parser.parse_args()
    print(json.dumps(summarize(read(args.source)), indent=2))


if __name__ == "__main__":
    main()
