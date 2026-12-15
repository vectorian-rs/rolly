"""Independent downstream smoke tests for the three shipping crates."""

import os
import subprocess
import threading
import tomllib
from http.server import BaseHTTPRequestHandler, HTTPServer


class Receiver(BaseHTTPRequestHandler):
    def do_POST(self):
        data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.requests.append((self.path, len(data)))
        self.send_response(200)
        self.send_header("Content-Type", "application/x-protobuf")
        self.end_headers()


METRICS = """
fn main() {
    let r = rolly::MetricsRegistry::new();
    RECORD
    let cfg = rolly::MetricsExportConfig::new("smoke");
    assert!(!rolly::collect_and_encode_registry(&r, &cfg).unwrap().is_empty());
}
"""
COMPOSED = """
use tracing_subscriber::prelude::*;
use rolly_tracing::*;
fn main() {
    let layer = build_layer(&LayerConfig::default(), std::sync::Arc::new(rolly::NullSink));
    tracing_subscriber::registry().with(layer).init();
    let cx = rolly::TraceContext::extract("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01", None).unwrap();
    let id = cx.trace_id();
    with_remote_parent(Some(cx), || tracing::info_span!(parent: None, "server"))
        .in_scope(|| assert_eq!(current_trace_context().unwrap().trace_id(), id));
}
"""
TOKIO = """
use rolly_tokio::*;
#[tokio::main(flavor="current_thread")]
async fn main() {
    let url = std::env::var("ENDPOINT").unwrap();
"""
TRANSPORT = (
    TOKIO
    + """
    let mut c = ExporterConfig::default();
    c.traces_url = Some(url + "/v1/traces");
    let e = TokioExporter::start(c).await.unwrap();
    e.send_traces(vec![10, 0]);
    e.shutdown().await;
}
"""
)
MANAGED = (
    TOKIO
    + """
    let mut c = TelemetryConfig::default();
    c.otlp_traces_endpoint = Some(OtlpEndpoint::base(url));
    let g = init(c).await.unwrap();
    tracing::info_span!("job").in_scope(|| {});
    g.shutdown().await;
}
"""
)


def consumers(version, registry):
    def dep(name, options=""):
        source = f'version = "={version}"' if registry else f'path = "../{name}-{version}"'
        return f"{name} = {{ {source}{options} }}"

    core = dep("rolly")
    bound = dep("rolly", ', features = ["experimental-striped-counter"]')
    tracing = dep("rolly-tracing") + '\ntracing = "0.1"\ntracing-subscriber = "0.3"'
    tokio = 'tokio = { version = "1", features = ["macros", "rt"] }\n'
    patch = "" if registry else "\n[patch.crates-io]\n" + core
    yield "core", core, METRICS.replace("RECORD", 'r.counter("jobs", "jobs").add(1, &[]);')
    yield (
        "bound",
        bound,
        METRICS.replace(
            "RECORD",
            """
        r.bindable_counter("jobs", "jobs", Default::default(), rolly::metrics::RowStorage::Striped)
            .bind(&[("service", "test")]).unwrap().add(1);""",
        ),
    )
    yield "composed", core + "\n" + tracing + patch, COMPOSED
    yield "transport", tokio + dep("rolly-tokio", ", default-features = false") + patch, TRANSPORT
    if not registry:
        patch += "\n" + dep("rolly-tracing")
    yield "managed", tokio + dep("rolly-tokio") + '\ntracing = "0.1"' + patch, MANAGED


def smoke_test(root, version, registry):
    with HTTPServer(("127.0.0.1", 0), Receiver) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = dict(
            os.environ,
            CARGO_TARGET_DIR=str(root / "target"),
            ENDPOINT=f"http://127.0.0.1:{server.server_port}",
        )
        try:
            for name, deps, source in consumers(version, registry):
                project = root / name
                (project / "src").mkdir(parents=True)
                (project / "src/main.rs").write_text(source)
                (project / "Cargo.toml").write_text(
                    f'[package]\nname="smoke-{name}"\nversion="0.1.0"\nedition="2021"\n[dependencies]\n{deps}\n'
                )
                server.requests = []
                flags = [] if registry else ["--offline"]
                subprocess.run(
                    ["cargo", "run", "--quiet", *flags],
                    cwd=project,
                    env=env,
                    check=True,
                    timeout=300,
                )
                lock = tomllib.loads((project / "Cargo.lock").read_text())["package"]
                names = {p["name"] for p in lock}
                for package in lock:
                    if package["name"] in ("rolly", "rolly-tracing", "rolly-tokio"):
                        if package["version"] != version or ("source" in package) != registry:
                            raise SystemExit(f"Unexpected dependency: {package}")
                if name in ("core", "bound", "composed") and "tokio" in names:
                    raise SystemExit(f"{name} unexpectedly depends on Tokio")
                if name == "transport" and names & {"rolly-tracing", "tracing-subscriber"}:
                    raise SystemExit("Transport-only consumer pulled in a tracing frontend")
                if name in ("transport", "managed"):
                    requests = server.requests
                    if requests[:1] != [("/v1/traces", 0)] or not any(
                        path == "/v1/traces" and size for path, size in requests
                    ):
                        raise SystemExit(
                            f"{name}: expected startup probe and trace, got {requests}"
                        )
                print(f"PASS {name}", flush=True)
        finally:
            server.shutdown()
