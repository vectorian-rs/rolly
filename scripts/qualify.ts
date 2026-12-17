// Local resilience evidence only. Never connect to a configured application endpoint.
import { $ } from "bun";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";

process.chdir(resolve(import.meta.dir, ".."));
const image = "otel/opentelemetry-collector-contrib:0.147.0";
const config = resolve("rolly-tokio/tests/fixtures/otel-config.yaml");
const id = crypto.randomUUID();
const started = new Date().toISOString();
const dir = resolve("target/qualification", `${started.replaceAll(":", "-")}-${id}`);
const out = `${dir}/collector`;
mkdirSync(out, { recursive: true });
const report = `${dir}/report.md`;
const lines = ["# Local resilience qualification", "", started, process.platform + "/" + process.arch,
  "", "Not staging evidence: no production volume, rolling deployment, sustained RSS or latency qualification.", ""];

function expect(ok: unknown, reason: string): asserts ok {
  if (!ok) throw new Error(reason);
}

async function tests(pkg: string, target: string[], filters: string[]) {
  const result = await $`cargo test --locked -p ${pkg} ${target} -- ${filters}`.quiet();
  const output = result.stdout.toString();
  writeFileSync(`${dir}/${pkg}-${target.at(-1)}.log`, output);
  for (const filter of filters) {
    expect(output.split("\n").some(line => line.includes(filter) && line.endsWith(" ... ok")),
      `No passing test for ${filter}`);
  }
  const summary = output.match(/test result: ok\. \d+ passed.*/)?.[0];
  expect(summary && !summary.includes("ok. 0 passed"), `Missing test results for ${pkg}`);
  lines.push(`- ${pkg} ${target.join(" ")}: ${summary}`, `  Filters: ${filters.join(", ")}`);
  console.log(summary);
}

async function cli(endpoint: string, marker: string, replay = false) {
  // Use only local settings, not inherited OTEL signal overrides, headers or proxy credentials.
  const child = Bun.spawn([resolve("target/debug/rolly-example-cli"), ...(replay ? ["--replay"] : []), `${dir}/spool`], {
    env: { OTEL_EXPORTER_OTLP_ENDPOINT: endpoint, ROLLY_DEMO_RUN_ID: marker, NO_PROXY: "*" },
    stdout: "pipe", stderr: "pipe", timeout: 30_000,
  });
  const [code, stdout, stderr] = await Promise.all([
    child.exited, new Response(child.stdout).text(), new Response(child.stderr).text(),
  ]);
  writeFileSync(`${dir}/${marker}-${replay ? "replay" : "capture"}.log`, stdout + stderr);
  if (!replay) expect(stdout.includes("Captured 10 OTLP payloads (queue dropped 0,"), stdout + stderr);
  return { code, stderr };
}

type Attr = { key: string; value: { stringValue?: string; intValue?: string | number } };
type Item = { spanId: string; traceId: string; name: string; attributes: Attr[]; sum?: { dataPoints: { asInt: string }[] } };

function items(signal: string, group: string, key: string, marker: string): Item[] {
  const rows = readFileSync(`${out}/${signal}.json`, "utf8").trim().split("\n").filter(Boolean);
  return rows.flatMap(row => JSON.parse(row)[`resource${group}`])
    .filter(resource => resource.resource.attributes.some((a: Attr) =>
      a.key === "demo.run_id" && a.value.stringValue === marker))
    .flatMap(resource => resource[`scope${group}`]).flatMap(scope => scope[key]);
}

function verify(marker: string) {
  const spans = items("traces", "Spans", "spans", marker);
  const logs = items("logs", "Logs", "logRecords", marker);
  const counters = items("metrics", "Metrics", "metrics", marker).filter(m => m.name === "demo.jobs.completed");
  const jobs = spans.filter(s => s.name === "process_job");
  const ids = jobs.map(s => s.attributes.find(a => a.key === "demo.job.id")?.value.intValue);
  const completed = counters.flatMap(m => m.sum!.dataPoints).reduce((n, p) => n + Number(p.asInt), 0);
  lines.push(`- ${marker}: job IDs [${ids.join(", ")}], ${spans.length} spans, ${logs.length} logs, ${completed} jobs counted`);
  expect(ids.sort().join() === "0,1,2" && spans.length === 6 && logs.length === 3 && completed === 3,
    `${marker}: expected 3 distinct jobs, 6 spans, 3 logs and 3 completed jobs`);
  expect(new Set(spans.map(s => s.spanId)).size === 6 && jobs.every(job =>
    spans.filter(s => s.traceId === job.traceId && s.name === "validate_job").length === 1 &&
    logs.filter(l => l.traceId === job.traceId && l.spanId === job.spanId).length === 1),
    `${marker}: missing, duplicate or uncorrelated telemetry`);
}

async function roundtrip() {
  const container = (await $`docker run -d --rm --user ${process.getuid!()}:${process.getgid!()} -p 127.0.0.1::4318 -p 127.0.0.1::13133 -v ${config}:/etc/otelcol-contrib/config.yaml:ro -v ${out}:/out ${image}`.text()).trim();
  expect(/^[a-f0-9]{64}$/.test(container), "Unexpected Docker container ID");
  let stopped = false;
  try {
    const inspect = (await $`docker inspect ${container}`.json())[0];
    lines.push(`- ${image} (${inspect.Image})`);
    const url = (port: number) => `http://127.0.0.1:${inspect.NetworkSettings.Ports[`${port}/tcp`][0].HostPort}`;
    for (let i = 0; i < 80; i++) {
      if (await fetch(url(13133), { signal: AbortSignal.timeout(500) }).then(r => r.ok, () => false)) break;
      expect(i < 79, "Collector readiness timeout");
      await Bun.sleep(125);
    }
    const healthy = await cli(url(4318), "healthy");
    expect(healthy.code === 0, healthy.stderr);
    // Explicit 503s make the outage deterministic without stopping any external service.
    const rejected = new Set<string>();
    const outage = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch(request) {
      rejected.add(new URL(request.url).pathname);
      return new Response(null, { status: 503 });
    }});
    try {
      const failed = await cli(outage.url.origin, "outage");
      expect(failed.code === 1 && failed.stderr.includes("data kept on disk") &&
        ["traces", "logs", "metrics"].every(s => rejected.has(`/v1/${s}`)), `Expected three failed uploads: ${failed.stderr}`);
    } finally {
      await outage.stop(true);
    }
    for (const marker of ["recovery", "empty-second-replay"]) {
      const replay = await cli(url(4318), marker, true);
      expect(replay.code === 0, replay.stderr);
    }
    // Flush the file exporter before counting the entire stream, including any duplicates.
    await $`docker stop ${container}`.quiet();
    stopped = true;
    verify("healthy");
    verify("outage");
  } finally {
    // --rm handles normal shutdown; remove only our own container on failure.
    if (!stopped) await $`docker rm -f ${container}`.quiet().nothrow();
  }
}

try {
  const sha = (await $`git rev-parse HEAD`.text()).trim();
  const dirty = Boolean(await $`git status --porcelain`.text());
  lines.push(`Revision: ${sha}${dirty ? " (modified checkout)" : ""}`, "");
  await tests("rolly", ["--lib"], ["byte_cap_evicts_oldest_segments", "reopen_recovers_active_segment"]);
  await tests("rolly-tokio", ["--lib"], ["exporter::tests::buffering::", "exporter::tests::replay::", "stats_follow_an_outage_and_its_recovery"]);
  await tests("rolly-tokio", ["--test", "shutdown_flush"], []);
  await $`cargo build --locked --target-dir target -p rolly-example-cli`;
  await roundtrip();
  lines.push("", "PASS — local checks only");
} catch (error) {
  console.error(error);
  lines.push("", `FAIL: ${String(error)}`);
  process.exitCode = 1;
} finally {
  writeFileSync(report, lines.join("\n") + "\n");
  console.log(lines.at(-1), report);
}
