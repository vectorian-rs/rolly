// Release tasks for mise. See docs/verification-gaps.md for the runbook.
import { $ } from "bun";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { smokeTest } from "./release_consumers";

process.chdir(resolve(import.meta.dir, ".."));
const crates = ["rolly", "rolly-tracing", "rolly-tokio"]; // Publication order
const read = (path: string) => readFileSync(path, "utf8");
const workspace = Bun.TOML.parse(read("Cargo.toml")) as { workspace: { package: { version: string } } };
const version = workspace.workspace.package.version;
const tag = `v${version}`;
const archives = crates.map(name => ({ name, file: `${name}-${version}.crate` }));

function ensure(ok: unknown, message: string): asserts ok {
  if (!ok) throw new Error(message);
}

async function temporary(parent: string, work: (dir: string) => Promise<void>) {
  const dir = mkdtempSync(resolve(parent, "rolly-release-"));
  try {
    await work(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

async function check() {
  await $`cargo fmt --all --check`;
  await $`cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`;
  await $`cargo test --locked --workspace --all-features`;
  await $`cargo test --locked -p rolly-tokio --no-default-features --lib`;
  await $`bun docs/check_rust_examples.ts`;
  await $`cargo check --locked --manifest-path rolly/verification/fuzz/Cargo.toml --bins`;
}

function digest(file: string) {
  return new Bun.CryptoHasher("sha256").update(readFileSync(join("target/package", file))).digest("hex");
}

function checksums() {
  return archives.map(({ file }) => `${digest(file)}  ${file}\n`).join("");
}

async function buildPackages(evidence: string) {
  // Avoid reusing a temporary Cargo registry from a different candidate with the same version.
  await temporary(evidence, async dir => {
    const packages = crates.flatMap(name => ["-p", name]);
    await $`cargo package --locked --target-dir ${dir} ${packages}`;
    mkdirSync("target/package", { recursive: true });
    for (const { file } of archives) {
      renameSync(join(dir, "package", file), join("target/package", file));
    }
  });
}

type Manifest = { package: { name: string; version: string }; dependencies: Record<string, { version: string }> };

async function verifyPackages(sha: string) {
  await temporary(tmpdir(), async dir => {
    for (const { name, file } of archives) {
      const crate = join(dir, `${name}-${version}`);
      const archive = new Bun.Archive(readFileSync(join("target/package", file)));
      await archive.extract(dir);
      const { git } = JSON.parse(read(join(crate, ".cargo_vcs_info.json")));
      ensure(git.sha1 === sha && !git.dirty, `Wrong provenance: ${name}`);
      for (const doc of ["README.md", "LICENSE"]) {
        ensure(read(join(crate, doc)) === read(doc), `${name}: incorrect ${doc}`);
      }
      const manifest = Bun.TOML.parse(read(join(crate, "Cargo.toml"))) as Manifest;
      ensure(manifest.package.name === name && manifest.package.version === version, `Wrong package: ${name}`);
      for (const [dep, spec] of Object.entries(manifest.dependencies)) {
        if (crates.includes(dep)) ensure(spec.version === `=${version}`, `${name}: incorrect pin for ${dep}`);
      }
    }
    await smokeTest(dir, version, false);
  });
}

async function approval(action: string, sha: string) {
  const key = `ROLLY_${action.toUpperCase()}`;
  ensure(process.env[key] === `${tag}@${sha}`, `Requires explicit ${key}=${tag}@${sha}`);
  ensure((await $`git branch --show-current`.text()).trim() === "main", "Use main");
  const remote = await $`git ls-remote origin refs/heads/main refs/tags/${tag}`.text();
  ensure(remote.trim() === `${sha}\trefs/heads/main`, "Remote main differs or tag already exists");
  ensure(!(await $`git tag --list ${tag}`.text()).trim(), `${tag} already exists locally`);
  const runs = await $`gh run list --commit ${sha} --branch main --event push --json workflowName,conclusion`.json();
  const states = new Map<string, string>();
  for (const { workflowName, conclusion } of runs) {
    if (!states.has(workflowName)) states.set(workflowName, conclusion);
  }
  ensure(states.has("CI") && states.has("Dependencies") && [...states.values()].every(s => s === "success"),
    `Check main CI: ${JSON.stringify(Object.fromEntries(states))}`);
}

async function registryCheck(publish: boolean) {
  for (const { name, file } of archives) {
    const response = await fetch(`https://index.crates.io/ro/ll/${name}`, { signal: AbortSignal.timeout(30_000) });
    ensure(response.status === 200 || response.status === 404, `Cannot read index for ${name}: ${response.status}`);
    const entries = response.ok ? (await response.text()).trim().split("\n").map(line => JSON.parse(line)) : [];
    const published = entries.find(entry => entry.vers === version);
    if (published) {
      // A retry may skip a previously published crate only if its bytes match.
      ensure(!published.yanked && published.cksum === digest(file), `${name}: published version differs or is yanked`);
      console.log(`${name} ${version} already published`);
    } else {
      ensure(publish, `${name} ${version} is not yet visible on crates.io`);
      await $`cargo publish --locked --registry crates-io -p ${name}`;
    }
  }
}

async function main(action: string) {
  ensure(["check", "package", "verify", "publish", "tag"].includes(action), "Unknown release task");
  const sha = (await $`git rev-parse HEAD`.text()).trim();
  console.log(`${tag}@${sha}`);
  ensure(!(await $`git status --porcelain`.text()), "Commit or set aside working tree changes first");
  const evidence = join("target/release-evidence", sha);
  mkdirSync(evidence, { recursive: true });
  const checked = join(evidence, "checked");
  const manifest = join(evidence, "SHA256SUMS");
  const verified = join(evidence, "verified");
  if (action === "check") {
    rmSync(checked, { force: true });
    await check();
    writeFileSync(checked, await $`rustc -Vv`.text());
    return;
  }
  if (action === "package") {
    rmSync(verified, { force: true });
    rmSync(manifest, { force: true });
    await buildPackages(evidence);
    writeFileSync(manifest, checksums());
    console.log(read(manifest));
    return;
  }
  ensure(existsSync(manifest) && read(manifest) === checksums(), "Run release:package for this commit");
  if (action === "verify") {
    rmSync(verified, { force: true });
    await verifyPackages(sha);
    writeFileSync(verified, read(manifest));
    return;
  }
  ensure(existsSync(checked) && existsSync(verified) && read(verified) === checksums(),
    "Run release:check and release:verify first");
  await approval(action, sha);
  await registryCheck(action === "publish");
  if (action === "tag") {
    await temporary(tmpdir(), dir => smokeTest(dir, version, true));
    await $`git tag -a ${tag} ${sha} -m ${"Rolly " + tag}`;
    await $`git push origin refs/tags/${tag}`;
  }
}

main(process.argv[2]).catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
