// Exercise a fresh project for each supported composition, without workspace feature unification.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const metrics = (record: string) => `
fn main() {
    let r = rolly::MetricsRegistry::new();
    ${record}
    let cfg = rolly::MetricsExportConfig::new("smoke");
    assert!(!rolly::collect_and_encode_registry(&r, &cfg).unwrap().is_empty());
}`;
const composed = `
use tracing_subscriber::prelude::*;
use rolly_tracing::*;
fn main() {
    let layer = build_layer(&LayerConfig::default(), std::sync::Arc::new(rolly::NullSink));
    tracing_subscriber::registry().with(layer).init();
    let cx = rolly::TraceContext::extract("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01", None).unwrap();
    let id = cx.trace_id();
    with_remote_parent(Some(cx), || tracing::info_span!(parent: None, "server"))
        .in_scope(|| assert_eq!(current_trace_context().unwrap().trace_id(), id));
}`;
const tokioMain = `
use rolly_tokio::*;
#[tokio::main(flavor="current_thread")]
async fn main() {
    let url = std::env::var("ENDPOINT").unwrap();`;
const transport = `${tokioMain}
    let mut c = ExporterConfig::default();
    c.traces_url = Some(url + "/v1/traces");
    let e = TokioExporter::start(c).await.unwrap();
    e.send_traces(vec![10, 0]);
    e.shutdown().await;
}`;
const managed = `${tokioMain}
    let mut c = TelemetryConfig::default();
    c.otlp_traces_endpoint = Some(OtlpEndpoint::base(url));
    let g = init(c).await.unwrap();
    tracing::info_span!("job").in_scope(|| {});
    g.shutdown().await;
}`;

function consumers(version: string, registry: boolean) {
  function dep(name: string, options = "") {
    const source = registry ? `version = "=${version}"` : `path = "../${name}-${version}"`;
    return `${name} = { ${source}${options} }`;
  }
  const core = dep("rolly");
  const patch = registry ? "" : `\n[patch.crates-io]\n${core}`;
  const tokio = 'tokio = { version = "1", features = ["macros", "rt"] }';
  return [
    { name: "core", deps: core, source: metrics('r.counter("jobs", "jobs").add(1, &[]);') },
    {
      name: "bound",
      deps: dep("rolly", ', features = ["experimental-striped-counter"]'),
      source: metrics(`r.bindable_counter("jobs", "jobs", Default::default(), rolly::metrics::RowStorage::Striped)
        .bind(&[("service", "test")]).unwrap().add(1);`),
    },
    {
      name: "composed",
      deps: `${core}\n${dep("rolly-tracing")}\ntracing = "0.1"\ntracing-subscriber = "0.3"${patch}`,
      source: composed,
    },
    {
      name: "transport",
      deps: `${tokio}\n${dep("rolly-tokio", ", default-features = false")}${patch}`,
      source: transport,
    },
    {
      name: "managed",
      deps: `${tokio}\n${dep("rolly-tokio")}\ntracing = "0.1"${patch}` +
        (registry ? "" : `\n${dep("rolly-tracing")}`),
      source: managed,
    },
  ];
}

type Package = { name: string; version: string; source?: string };

export async function smokeTest(root: string, version: string, registry: boolean) {
  const requests: number[] = [];
  const server = Bun.serve({
    hostname: "127.0.0.1", port: 0,
    async fetch(req) {
      if (req.method !== "POST" || new URL(req.url).pathname !== "/v1/traces") {
        return new Response(null, { status: 404 });
      }
      requests.push((await req.arrayBuffer()).byteLength);
      return new Response(null, { headers: { "content-type": "application/x-protobuf" } });
    },
  });
  try {
    for (const { name, deps, source } of consumers(version, registry)) {
      const cwd = join(root, name);
      mkdirSync(join(cwd, "src"), { recursive: true });
      writeFileSync(join(cwd, "src/main.rs"), source);
      writeFileSync(join(cwd, "Cargo.toml"), `[package]
name = "smoke-${name}"
version = "0.1.0"
edition = "2021"
[dependencies]
${deps}
`);
      requests.length = 0;
      const child = Bun.spawn(["cargo", "run", "--quiet", ...(registry ? [] : ["--offline"])], {
        cwd, stdout: "inherit", stderr: "inherit", timeout: 300_000,
        env: { ...process.env, CARGO_TARGET_DIR: join(root, "target"), ENDPOINT: server.url.origin },
      });
      if (await child.exited !== 0) throw new Error(`${name}: cargo run failed`);
      const lock = Bun.TOML.parse(readFileSync(join(cwd, "Cargo.lock"), "utf8")) as { package: Package[] };
      const names = new Set(lock.package.map(pkg => pkg.name));
      for (const pkg of lock.package) {
        if (!["rolly", "rolly-tracing", "rolly-tokio"].includes(pkg.name)) continue;
        if (pkg.version !== version || (registry ? !pkg.source?.startsWith("registry+") : !!pkg.source)) {
          throw new Error(`Unexpected dependency: ${JSON.stringify(pkg)}`);
        }
      }
      if (name === "transport" && (names.has("rolly-tracing") || names.has("tracing-subscriber"))) {
        throw new Error("Transport-only consumer pulled in a tracing frontend");
      }
      if (name === "transport" || name === "managed") {
        if (requests[0] !== 0 || !requests.some(size => size > 0)) {
          throw new Error(`${name}: expected startup probe and trace, got ${requests}`);
        }
      } else if (names.has("tokio")) {
        throw new Error(`${name} unexpectedly depends on Tokio`);
      }
      console.log(`PASS ${name}`);
    }
  } finally {
    await server.stop(true);
  }
}
