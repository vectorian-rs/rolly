# Rolly instrumentation examples

Both applications process synthetic jobs, including intentional failures. They emit parent/child spans, span events, correlated logs, and a counter, gauge, and histogram. The histogram sets its unit and a cardinality limit; sampled measurements can carry a trace/span exemplar. The demos also exercise resource attributes, OTLP log-level filtering, and UTF-8 attribute truncation. No application data or credentials are recorded in the workload.

| | [Synchronous CLI](cli/src/main.rs) | [Tokio app](tokio/src/main.rs) |
|---|---|---|
| Signal generation | `rolly` metrics and `rolly-tracing` spans/logs | Same instrumentation, with async spans entered via `.instrument()` |
| Delivery | Bounded app-owned queue, core disk spool, app-owned blocking HTTP/TLS | Built-in endpoint checks, batching, gzip, retry, acknowledgment handling, stats, and optional spill/replay |
| Scheduling | The app polls process metrics, takes a snapshot, then drains the queue | `init` runs periodic collection and a final snapshot on shutdown |

**Without Tokio:** Rolly can do everything needed to *produce* all three OTLP signals and spool the bytes. It does not provide a blocking exporter. The CLI uses `ureq` for HTTP and `flate2` for gzip; neither is pulled in by `rolly` or `rolly-tracing`. Rolly's layer calls a non-blocking `TelemetrySink`; in this CLI, disk and network work happens after the instrumented jobs finish. The CLI uses a five-second timeout per HTTP attempt. An HTTP 200 ends retries for that batch. The CLI reports warnings, rejected item counts and unconfirmed delivery (including unreadable responses) separately, without printing collector text. It shares the workspace's internal acknowledgment decoder with Tokio; `rolly::__private` is not a stable API for downstream applications.

The CLI retries smaller groups of records after HTTP 400 or 413, a timeout or a lost connection. Only an individual record explicitly refused with 400 or 413 is dropped and reported. Other failures leave unsent data on disk for the next replay or `--loop` window. The CLI tries each signal in turn, even if an earlier signal failed. Unlike the Tokio exporter it has no startup probe or background backoff. Several attempts can take longer than five seconds in total. Retrying after a lost response can duplicate data.

## Start here: capture offline, then use a local Collector

Run commands from the workspace root, in a shell without an existing OTLP configuration or Honeycomb key:

```sh
mkdir -p target/collector-output
spool=$(mktemp -d "$PWD/target/rolly-cli.XXXXXX")
ROLLY_DEMO_RUN_ID=local-cli cargo run --locked -p rolly-example-cli -- "$spool"

docker run -d --name rolly-example-collector --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:14318:4318 -p 127.0.0.1:13133:13133 \
  -v "$PWD/rolly-tokio/tests/fixtures/otel-config.yaml:/etc/otelcol-contrib/config.yaml:ro" \
  -v "$PWD/target/collector-output:/out" \
  otel/opentelemetry-collector-contrib:0.147.0
curl -fsS http://127.0.0.1:13133 # wait until healthy
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:14318

# Upload the existing CLI data without creating new jobs.
cargo run --locked -p rolly-example-cli -- --replay "$spool"

# Run six async jobs with integrated logging and periodic metrics.
ROLLY_DEMO_RUN_ID=local-tokio cargo run --locked -p rolly-example-tokio
```

Look at `target/collector-output/{traces,logs,metrics}.json`. For an automated check of CLI capture/replay (including failure and recovery), Tokio init and composed export, zero-rate sampling, standalone metrics, shutdown snapshots, and wire-level correlation:

```sh
python3 examples/check_collector.py
```

Other entry points, using the same OTLP configuration:

```sh
# Own your tracing subscriber and transport: build_layer, TokioExporter,
# spawn_metrics_loop, explicit flush and shutdown. Metrics go through the
# normal payload queue; this mode does not start the Linux process poller.
cargo run --locked -p rolly-example-tokio -- --composed

# Standalone metrics with a private registry and no rolly-tracing dependency.
cargo run --locked -p rolly-example-tokio --no-default-features --bin rolly-example-metrics

# Verify that the CLI has no Tokio dependency (also enforced in CI).
cargo tree --locked -p rolly-example-cli -e normal
```

### Test a Tokio outage and replay

With the local Collector healthy, start a longer run in one terminal:

```sh
spool=$(mktemp -d "$PWD/target/rolly-tokio.XXXXXX")
RUST_LOG=warn,rolly_tokio::diagnostics=info \
  ROLLY_DEMO_RUN_ID=local-outage ROLLY_DEMO_JOBS=35 ROLLY_DEMO_SPOOL="$spool" \
  cargo run --locked -p rolly-example-tokio
```

After the app reports its first live exporter stats, run `docker stop rolly-example-collector` in another terminal. Leave it down for at least 5 seconds and look for the outage warning, failed export counts, and segment files in the spool. Run `docker start rolly-example-collector` **before the demo exits**. Watch for recovery diagnostics and look for jobs from the outage in the Collector files. The example Collector recreates its output files on restart, so copy them first if you want to compare pre-outage data. To test replay on restart, let the app stop during the outage, restart the Collector, then restart the app using the same spool directory. Startup checks must pass before `init` will start an exporter; cumulative snapshots in the default mode are not spooled.

Use a separate spool per app/process. Use a path without symlinks or `..`; on macOS, `/tmp` is a symlink. Clean up the demo directories when done: telemetry on disk can contain application data in a real app. Stop the local receiver with `docker rm -f rolly-example-collector`.

## Send to Honeycomb

Create an [Ingest Key](https://docs.honeycomb.io/configure/environments/manage-api-keys/) for a test environment, with permission to create datasets if needed. Use Honeycomb's [OTLP/HTTP endpoint](https://docs.honeycomb.io/send-data/opentelemetry/) for your region.

### CLI: send directly

The CLI sends populated OTLP requests without a startup probe. In Bash or Zsh, read the key without putting it into shell history:

```sh
unset OTEL_EXPORTER_OTLP_TRACES_ENDPOINT OTEL_EXPORTER_OTLP_LOGS_ENDPOINT OTEL_EXPORTER_OTLP_METRICS_ENDPOINT
HONEYCOMB_OTLP_ENDPOINT=https://api.honeycomb.io   # EU: https://api.eu1.honeycomb.io
printf 'Honeycomb ingest key: '
read -rs HONEYCOMB_INGEST_KEY
printf '\n'

mkdir -p target
spool=$(mktemp -d "$PWD/target/rolly-cli.XXXXXX")
OTEL_EXPORTER_OTLP_ENDPOINT="$HONEYCOMB_OTLP_ENDPOINT" \
  OTEL_EXPORTER_OTLP_HEADERS="x-honeycomb-team=${HONEYCOMB_INGEST_KEY}" \
  OTEL_EXPORTER_OTLP_COMPRESSION=gzip ROLLY_DEMO_RUN_ID=honeycomb-cli \
  cargo run --locked -p rolly-example-cli -- "$spool"
```

The header is sent to **every configured endpoint**, so keep per-signal overrides unset when using it. The CLI accepts literal comma-separated `name=value` pairs, not percent-encoded headers. With Honeycomb Classic, consult Honeycomb's instructions for the `x-honeycomb-dataset` header.

### Tokio: send through a Collector

Honeycomb accepts populated requests but returns HTTP 400 to the empty OTLP export that the Tokio exporter uses as a startup check. Point the app at a local Collector, which accepts the probe and sends real data to Honeycomb. Stop the file-output demo Collector first if it's still using port 14318. Continue in the same shell:

```sh
export HONEYCOMB_OTLP_ENDPOINT HONEYCOMB_INGEST_KEY
docker run --rm -d --name rolly-honeycomb-collector \
  -p 127.0.0.1:14318:4318 -p 127.0.0.1:18888:8888 \
  -e HONEYCOMB_OTLP_ENDPOINT -e HONEYCOMB_INGEST_KEY \
  -v "$PWD/examples/honeycomb-collector.yaml:/etc/otelcol-contrib/config.yaml:ro" \
  otel/opentelemetry-collector-contrib:0.147.0
unset HONEYCOMB_INGEST_KEY

# The key belongs on the Collector's outbound connection, not on this request.
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:14318 OTEL_EXPORTER_OTLP_HEADERS= \
  ROLLY_DEMO_RUN_ID=honeycomb-tokio cargo run --locked -p rolly-example-tokio

# Check upstream delivery separately from Rolly's Collector acknowledgments.
curl -fsS http://127.0.0.1:18888/metrics | grep -E '^otelcol_exporter_(sent|send_failed)_'
docker stop rolly-honeycomb-collector
```

If you only ran the CLI, unset `HONEYCOMB_INGEST_KEY` when done.

In Honeycomb, find the `rolly-demo-cli` and `rolly-demo-tokio` services and filter by `demo.run_id`. Check for `process_job` spans with a `validate_job` child and an intentional error; compare a job log's trace ID with its parent job trace ID. Check the [Metrics dataset](https://docs.honeycomb.io/send-data/metrics/application/) for `demo.jobs.completed`, `demo.queue.depth`, and `demo.job.duration`. Process CPU and RSS metrics are Linux-only. The local Collector test checks exemplar IDs on the wire, independently of how a backend displays them.

### Run paced samples and compare delivery

Both apps accept `--loop N`. Each window is 10 seconds, with 10 jobs paced one per second. Use `--loop 60` for about 10 minutes or `--loop 100` for about 16 minutes and 40 seconds. An overrun (for example, if the CLI has to wait on its blocking upload) can make a window longer. The CLI batches after each window's jobs; Tokio exports in the background. The CLI run exits with an error only if the last window's upload fails.

With the Honeycomb Collector above still running, try one window first:

```sh
spool=$(mktemp -d "$PWD/target/rolly-cli.XXXXXX")
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:14318
unset OTEL_EXPORTER_OTLP_HEADERS
ROLLY_DEMO_RUN_ID=loop-cli cargo run --locked -p rolly-example-cli -- --loop 1 "$spool"
ROLLY_DEMO_RUN_ID=loop-tokio cargo run --locked -p rolly-example-tokio -- --loop 1
python3 examples/collector_stats.py
```

- **App:** Each sample prints the completed job count, actual elapsed time, jobs/sec, and p50/p95 of the simulated job work (not export latency). This is a fixed-rate smoke run, not a maximum-throughput benchmark. Simulated failures still count as completed jobs.
- **Collector:** The reporter compares accepted items with items successfully forwarded and reports failures, HTTP exchange counts, mean HTTP latency, and observed body bytes for each hop. Use a fresh Collector per app to get separate totals. Counts are cumulative for the Collector's lifetime, not filtered by run ID; you can also save `/metrics` and give the report script the file path.
- **Honeycomb:** Filter by the demo service and `demo.run_id`. With sampling at 100%, expect two spans and one correlated job log per job (plus Tokio's uncorrelated startup log). Metric points are cumulative snapshots, not individual jobs. Use the job counter's final cumulative value rather than summing snapshots.

HTTP request counts include probes and may not match the number of signal items in the requests. The Collector measures inbound request bodies before decompression and outbound request bodies before compression; these are not comparable to each other or to bytes on the network (which also include HTTP framing and TLS). The Collector does not expose upstream response-body bytes here, so the reporter returns `null` for that value.

### Demo settings

- `OTEL_SERVICE_NAME` overrides the built-in service name. `ROLLY_DEMO_RUN_ID` sets a resource attribute you can filter on (otherwise generated).
- `OTEL_EXPORTER_OTLP_{TRACES,LOGS,METRICS}_ENDPOINT` are full URL overrides. Without a shared base URL, only signals with a full endpoint are uploaded. The CLI still captures all three signals to disk, and can replay unconfigured signals later.
- `OTEL_EXPORTER_OTLP_COMPRESSION` is `gzip` (demo default) or `none`.
- `ROLLY_DEMO_SAMPLING=0` suppresses traces and exemplars, not logs or metrics. Logs keep their correlation IDs even with no exported trace.
- `RUST_LOG=debug` shows validation events locally. They are below the Info threshold for OTLP logs, but appear as events on the child spans.
- `ROLLY_DEMO_JOBS` and `ROLLY_DEMO_SPOOL` control job count and disk buffering in the full Tokio app.
- Exported string values are capped at 65 bytes (the library default is 32 KiB) so the Collector check can see a value cut at a character boundary. Raise `max_attribute_value_bytes` if you copy `config()` into a real app.

The examples are for checking instrumentation and wiring, not stress tests. See [Rolly's delivery contract](../README.md#tokio-export-limits-and-delivery) and [transport tests](../rolly-tokio/tests) for overload, retries, and other failure modes.
