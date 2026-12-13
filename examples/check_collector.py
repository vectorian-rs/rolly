"""Run the example binaries and assert what a local Collector received.

Uses the same OTLP receiver and JSON file exporter as the collector-roundtrip CI job.
Run from the workspace root with the Collector already listening on 127.0.0.1:14318.
Optional arguments: [output_directory] [http_port].
"""

from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

OUTPUT = Path(sys.argv[1] if len(sys.argv) > 1 else "target/collector-output")
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 14318
ENDPOINT = f"http://127.0.0.1:{PORT}"
RUN_ID = uuid.uuid4().hex


def run(package, name, args=(), cargo_flags=(), status=0, **settings):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "ROLLY_DEMO_"))}
    env.update(RUST_LOG="warn", ROLLY_DEMO_RUN_ID=f"{RUN_ID}-{name}", **settings)
    result = subprocess.run(
        ["cargo", "run", "--locked", "-p", f"rolly-example-{package}", *cargo_flags, "--", *args],
        env=env,
        check=False,
        text=True,
        stdout=subprocess.PIPE,
    )
    print(result.stdout, end="")
    assert result.returncode == status, (name, result.returncode)
    return result.stdout


def attrs(row):
    return {entry["key"]: next(iter(entry["value"].values()))
            for entry in row.get("attributes", [])}


def records(name, filename, group, scope, items):
    path = OUTPUT / f"{filename}.json"
    if not path.exists():
        return []
    marker = f"{RUN_ID}-{name}"
    result = []
    # Ignore a trailing partial line if the Collector is still writing.
    for line in path.read_bytes().split(b"\n")[:-1]:
        if marker.encode() not in line:
            continue
        for resource in json.loads(line).get(group, []):
            attributes = attrs(resource["resource"])
            if attributes.get("demo.run_id") == marker:
                assert attributes["deployment.environment.name"] == "rolly-demo"
                for batch in resource.get(scope, []):
                    result.extend(batch.get(items, []))
    return result


def verify(name, count, *, traces=True, logs=True, periodic=False):
    spans = records(name, "traces", "resourceSpans", "scopeSpans", "spans")
    logs_received = records(name, "logs", "resourceLogs", "scopeLogs", "logRecords")
    jobs = {
        (span["traceId"], span["spanId"]): span
        for span in spans
        if span["name"] == "process_job"
    }
    assert len(spans) == (count * 2 if traces else 0), (name, "span count", len(spans))
    if traces:
        assert len(jobs) == count
        assert all(span["kind"] == 5 for span in jobs.values())  # consumer
        assert any(span["status"].get("code") == 2 for span in jobs.values())  # error
        children = [span for span in spans if span["name"] == "validate_job"]
        assert len(children) == count
        for child in children:
            assert (child["traceId"], child["parentSpanId"]) in jobs
            assert child["events"][0]["name"] == "validated job input"

    job_logs = [log for log in logs_received if log.get("spanId")]
    assert len(job_logs) == (count if logs else 0), (name, "correlated log count", len(job_logs))
    assert all(log["severityText"] in ("INFO", "WARN") for log in logs_received)
    for log in job_logs:
        assert log.get("traceId")
        if traces:
            assert (log["traceId"], log["spanId"]) in jobs
        if log["body"]["stringValue"] == "job completed":
            detail = attrs(log)["demo.detail"]
            assert detail == "é" * 32  # 65-byte cap rounds down to a character boundary
    if not logs:
        assert not logs_received

    metrics = records(name, "metrics", "resourceMetrics", "scopeMetrics", "metrics")
    histograms = [m for m in metrics if m["name"] == "demo.job.duration"]
    assert histograms, (name, "duration histogram missing")
    totals = []
    exemplar_ids = set()
    for metric in histograms:
        assert metric["unit"] == "s"
        points = metric["histogram"]["dataPoints"]
        totals.append(sum(int(point["count"]) for point in points))
        for point in points:
            assert point["explicitBounds"] == [0.01, 0.05, 0.1, 0.25, 1]
            for exemplar in point.get("exemplars", []):
                exemplar_ids.add((exemplar["traceId"], exemplar["spanId"]))
    assert max(totals) == count, (name, "final metric total", totals)
    if periodic:
        assert any(0 < total < count for total in totals), (name, "missing periodic snapshot")
    if traces:
        assert exemplar_ids and exemplar_ids <= jobs.keys(), (name, "missing or unlinked exemplar")
    else:
        assert not exemplar_ids
    names = {m["name"] for m in metrics}
    assert {"demo.jobs.completed", "demo.queue.depth"}.issubset(names)
    if sys.platform.startswith("linux") and name in ("cli", "tokio"):
        assert {"process.cpu.utilization", "process.memory.usage"}.issubset(names)


def check_cli_acknowledgments():
    # The real Collector normally returns empty success. Exercise the other
    # HTTP 200 outcomes with the same CLI binary and a real second replay.
    responses = {
        "/v1/traces": b"\x0a\x06\x12\x04warn",
        "/v1/logs": b"\x0a\x02\x08\x01",
        "/v1/metrics": b"\x0a",  # truncated response
    }
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers["Content-Length"]))
            requests.append(self.path)
            body = responses[self.path]
            self.send_response(200)
            self.send_header("Content-Type", "application/x-protobuf")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(("127.0.0.1", 0), Handler) as server, ThreadPoolExecutor(1) as pool:
        pool.submit(server.serve_forever)
        try:
            with tempfile.TemporaryDirectory(dir=OUTPUT.resolve()) as spool:
                endpoint = f"http://127.0.0.1:{server.server_port}"
                run("cli", "acks", [spool])
                output = run("cli", "acks", ["--replay", spool], OTEL_EXPORTER_OTLP_ENDPOINT=endpoint)
                assert "accepted with warning" in output
                assert "rejected items: 1" in output
                assert "delivery unconfirmed" in output
                assert sorted(requests) == sorted(responses), requests
                requests.clear()
                run("cli", "acks", ["--replay", spool], OTEL_EXPORTER_OTLP_ENDPOINT=endpoint)
                assert not requests, requests
        finally:
            server.shutdown()


def check_cli_disconnects():
    # Drop the first merged trace request, then accept only smaller ones.
    # Drop even single log records until the next replay. Metrics must pass.
    traces = []
    logs = []
    metrics = []
    recovering = False

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.path == "/v1/traces":
                traces.append(body)
                if len(body) >= len(traces[0]):
                    return
            elif self.path == "/v1/logs":
                logs.append(body)
                if not recovering:
                    return
            else:
                assert self.path == "/v1/metrics"
                metrics.append(body)
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

    with HTTPServer(("127.0.0.1", 0), Handler) as server, ThreadPoolExecutor(1) as pool:
        pool.submit(server.serve_forever)
        try:
            with tempfile.TemporaryDirectory(dir=OUTPUT.resolve()) as spool:
                settings = dict(OTEL_EXPORTER_OTLP_ENDPOINT=f"http://127.0.0.1:{server.server_port}",
                                OTEL_EXPORTER_OTLP_COMPRESSION="none")
                run("cli", "disconnect", [spool])
                run("cli", "disconnect", ["--replay", spool], status=1, **settings)
                assert len(traces) >= 3 and b"".join(traces[1:]) == traces[0]
                assert len(logs) >= 2 and len(logs[-1]) < len(logs[0])
                assert len(metrics) == 1
                recovering = True
                original = logs[0]
                logs.clear()
                traces.clear()
                run("cli", "disconnect", ["--replay", spool], **settings)
                assert logs == [original] and not traces and len(metrics) == 1
        finally:
            server.shutdown()


def main():
    check_cli_disconnects()
    check_cli_acknowledgments()
    collector = {"OTEL_EXPORTER_OTLP_ENDPOINT": ENDPOINT,
                 "OTEL_EXPORTER_OTLP_HEADERS": "x-rolly-test=examples"}
    # On macOS, the spool refuses symlink components such as /tmp.
    with tempfile.TemporaryDirectory(dir=OUTPUT.resolve()) as spool:
        run("cli", "cli", [spool])
        # A failing signal keeps its data on disk without blocking the others.
        partial = run("cli", "cli", ["--replay", spool], status=1,
                      OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=f"{ENDPOINT}/not-an-otlp-route",
                      **collector)
        assert "Logs payloads" in partial and "Metrics payloads" in partial, "other signals blocked"
        assert any((Path(spool) / "traces").iterdir()), "failed traces were not kept"
        rest = run("cli", "cli", ["--replay", spool], **collector)
        assert "Traces payloads" in rest and "Logs payloads" not in rest, "replay re-sent delivered data"
        for signal in ("traces", "logs", "metrics"):
            assert not any((Path(spool) / signal).iterdir()), f"replay left {signal} segments behind"
        assert "Sent" not in run("cli", "cli", ["--replay", spool], **collector)
    run("tokio", "tokio", **collector)
    run("tokio", "composed", ["--composed"], ROLLY_DEMO_JOBS="3", **collector)
    run("tokio", "sampled-out", ROLLY_DEMO_SAMPLING="0", ROLLY_DEMO_JOBS="3", **collector)
    run("tokio", "metrics", cargo_flags=("--no-default-features", "--bin", "rolly-example-metrics"),
        OTEL_EXPORTER_OTLP_METRICS_ENDPOINT=f"{ENDPOINT}/v1/metrics",
        OTEL_EXPORTER_OTLP_COMPRESSION="none")

    with tempfile.TemporaryDirectory(dir=OUTPUT.resolve()) as spool:
        with ThreadPoolExecutor(max_workers=2) as pool:
            cli = pool.submit(run, "cli", "loop-cli", ["--loop", "2", spool], **collector)
            tokio = pool.submit(run, "tokio", "loop-tokio", ["--loop", "1"], **collector)
            assert "Run complete: jobs=20" in cli.result()
            assert "Run complete: jobs=10" in tokio.result()

    # The Collector's file exporter flushes periodically after responding.
    for attempt in range(50):
        try:
            verify("cli", 3)
            verify("tokio", 6, periodic=True)
            verify("composed", 3)
            verify("sampled-out", 3, traces=False)
            verify("metrics", 2, traces=False, logs=False, periodic=True)
            verify("loop-cli", 20, periodic=True)
            verify("loop-tokio", 10)
            break
        except AssertionError:
            if attempt == 49:
                raise
            time.sleep(0.1)
    print("Collector verified CLI replay, Tokio init/composition, sampling, standalone metrics, and paced loops")


if __name__ == "__main__":
    main()
