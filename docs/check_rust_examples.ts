// Compile README and migration guide snippets as temporary Cargo examples.
import { $ } from "bun";
import { randomUUID } from "node:crypto";
import { readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";

const root = resolve(import.meta.dir, "..");
const prefix = `doc_${randomUUID().replaceAll("-", "")}`;
const generated: string[] = [];
try {
  for (const file of ["README.md", "docs/migration-1.0.md"]) {
    const markdown = readFileSync(resolve(root, file), "utf8").replaceAll("\r\n", "\n");
    for (const [, snippet] of markdown.matchAll(/^```rust\n(.*?)^```\s*$/gms)) {
      let code = snippet.replace(/^# /gm, "");
      if (!code.includes("fn main(")) {
        code = code.includes("\nOk::<")
          ? `fn main() -> Result<(), Box<dyn std::error::Error>> {\n${code}?;\nOk(())\n}`
          : `fn main() {\n${code}\n}`;
      }
      const target = resolve(root, "rolly-tokio/examples", `${prefix}_${generated.length}.rs`);
      writeFileSync(target, code + "\n", { flag: "wx" });
      generated.push(target);
    }
  }
  if (!generated.length) throw new Error("No Rust examples found");
  await $`cargo check --locked -p rolly-tokio --examples`.cwd(root);
} finally {
  for (const target of generated) unlinkSync(target);
}
