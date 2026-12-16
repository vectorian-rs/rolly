// Run from the workspace with Bun. TLC state and deliberate faults never touch the specs.
import { mkdir, mkdtemp, readdir, rm } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { cases, type Case } from "./model_cases";

const root = resolve(import.meta.dir, "../..");
const specs = join(import.meta.dir, "specs");
const { positionals, values } = parseArgs({
  args: Bun.argv.slice(2), allowPositionals: true,
  options: { jar: { type: "string" }, workers: { type: "string", default: "4" },
    "log-dir": { type: "string" } },
});
const [mode = "verify", profile, ...extra] = positionals;
const revision = command("git", "rev-parse", "HEAD");
const evidence = join(root, "target/verification", revision);
if (mode === "report" && !profile) {
  const latest = (await readdir(evidence).catch(() => [] as string[])).sort().reverse()
    .find(name => name.endsWith("-verify"));
  if (!latest && !values["log-dir"]) throw Error("No verification report for HEAD. Run tla:verify first.");
  const path = resolve(values["log-dir"] ?? join(evidence, latest!), "report.md");
  console.log(path, "\n", await Bun.file(path).text());
  process.exit(0);
}
const selected = cases.filter(c => {
  if (mode === "check") return c.kind === "check" && (!profile || profile === c.name);
  if (mode === "verify") return c.kind !== "extended";
  return c.kind === mode;
});
if (!selected.length || extra.length || (profile && mode !== "check") || !/^[1-9]\d*$/.test(values.workers)) {
  throw Error("Usage: check_models.ts [check [profile] | mutations | witnesses | extended | verify | report] [--jar PATH] [--workers N] [--log-dir DIR]");
}
const jar = resolve(values.jar ?? process.env.TLA2TOOLS_JAR ?? join(homedir(), "bin/tla2tools.jar"));
const sha256 = (data: string | Uint8Array) => new Bun.CryptoHasher("sha256").update(data).digest("hex");
const jarHash = sha256(await Bun.file(jar).bytes());
if (jarHash !== "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88") {
  throw Error(`Expected tla2tools.jar v1.7.4; unexpected checksum ${jarHash}`);
}
function command(...cmd: string[]) {
  const result = Bun.spawnSync(cmd, { cwd: root });
  if (!result.success) throw Error(`${cmd.join(" ")}: ${result.stderr}`);
  return `${result.stdout}${result.stderr}`.trim();
}
const dirty = !!command("git", "status", "--porcelain");
const java = command("java", "-version");
const started = new Date().toISOString();
const logs = values["log-dir"] ? resolve(values["log-dir"]) :
  join(evidence, `${started.replaceAll(":", "-")}-${mode}`);
await mkdir(logs, { recursive: true });
console.log(`TLC evidence: ${logs}`);

function replaceOnce(source: string, before: string, after: string) {
  if (source.split(before).length !== 2) throw Error(`Expected one mutation target: ${before}`);
  return source.replace(before, () => after);
}

async function run(c: Case) {
  const model = c.profile.startsWith("exporter") ? "exporter" :
    c.profile.startsWith("spool_replay") ? "spool_replay" : "metrics_registry";
  let source = await Bun.file(join(specs, `${model}.tla`)).text();
  let config = await Bun.file(join(specs, `${c.profile}.cfg`)).text();
  if (c.expected) config = config.replace(/^PROPERT(?:Y|IES) .*$/gm, "");
  if (c.kind === "mutations") source = replaceOnce(source, c.before, c.after);
  if (c.kind === "witnesses") {
    source = source.replace(/^=+$/m, `WitnessAbsent == ~(${c.reachable})\n$&`);
    config += "\nINVARIANT WitnessAbsent\n";
  }
  const work = await mkdtemp(join(tmpdir(), "rolly-tlc-"));
  const start = Date.now();
  try {
    await Bun.write(join(work, `${model}.tla`), source);
    await Bun.write(join(work, "case.cfg"), config);
    const log = Bun.file(join(logs, `${c.name}.log`));
    const process = Bun.spawn(["java", "-XX:+UseParallelGC", "-Xmx2g", "-cp", jar,
      "tlc2.TLC", `${model}.tla`, "-config", "case.cfg", "-workers", values.workers,
      "-metadir", join(work, "states")], { cwd: work, stdout: log, stderr: "inherit" });
    const timer = setTimeout(() => process.kill("SIGKILL"), 600_000);
    const exit = await process.exited.finally(() => clearTimeout(timer));
    const output = await log.text();
    // TLC 2.19 exit 12 is an invariant violation, not a syntax error or timeout.
    const pass = c.expected ? exit === 12 && output.includes(`Error: Invariant ${c.expected} is violated.`) :
      exit === 0 && output.includes("Model checking completed. No error has been found.");
    const states = output.match(/^(?:[\d,]+) states generated, ([\d,]+) distinct states found/m)?.[1];
    const result = { ...c, pass, exit, states: states ? Number(states.replaceAll(",", "")) : null,
      elapsedMs: Date.now() - start, tlc: output.split("\n")[0], config, sourceHash: sha256(source) };
    console.log(`${pass ? "PASS" : "FAIL"} ${c.name}: ${result.states} distinct states${c.expected ? ` (expected ${c.expected})` : ""}`);
    if (!pass) console.error(output.slice(-4000));
    return result;
  } finally {
    await rm(work, { recursive: true, force: true });
  }
}

const results: Awaited<ReturnType<typeof run>>[] = [];
try {
  for (const c of selected) {
    const result = await run(c);
    results.push(result);
    if (!result.pass) process.exitCode = 1;
  }
} finally {
  const pass = results.length === selected.length && results.every(r => r.pass);
  const summary = { revision, dirty, started, mode, workers: values.workers, java, jarHash, pass, results };
  await Bun.write(join(logs, "summary.json"), JSON.stringify(summary, null, 2) + "\n");
  const rows = results.map(r => `| [${r.name}](${r.name}.log) | ${r.profile} | ${r.expected ?? "no error"} | ${r.pass ? "PASS" : "FAIL"} | ${r.states ?? "?"} | ${r.elapsedMs} |`);
  await Bun.write(join(logs, "report.md"), [
    `# TLC ${mode}: ${pass ? "PASS" : "FAIL"}`, "", `${revision}${dirty ? " (dirty checkout)" : ""} · ${started}`,
    "", `${results[0]?.tlc ?? "TLC unavailable"} · ${java.split("\n")[0]} · ${values.workers} workers`,
    "", "Bounded models only. Expected violations are negative controls, not proofs or production failures.", "",
    "| Case | Profile | Expected | Result | Distinct states | ms |", "|---|---|---|---|---:|---:|", ...rows, "",
  ].join("\n"));
}
