"""Compile the non-env Rust snippets in README.md and the migration guide."""

from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]
EXAMPLES = ROOT / "rolly-tokio" / "examples"
created = not EXAMPLES.exists()
EXAMPLES.mkdir(exist_ok=True)
try:
    with TemporaryDirectory(prefix="doc_examples_", dir=EXAMPLES) as temporary:
        # Cargo discovers example directories with main.rs, directly under examples.
        # Store generated bins beside the temporary marker and clean them individually.
        generated = []
        try:
            for path in (ROOT / "README.md", ROOT / "docs" / "migration-1.0.md"):
                for index, code in enumerate(re.findall(r"^\x60\x60\x60rust\n(.*?)^\x60\x60\x60\s*$", path.read_text(), re.M | re.S)):
                    lines = [line.removeprefix("# ") for line in code.splitlines()]
                    code = "\n".join(lines)
                    if "fn main(" not in code:
                        if "\nOk::<" in code:
                            code = "fn main() -> Result<(), Box<dyn std::error::Error>> {\n" + code + "?;\nOk(())\n}"
                        else:
                            code = "fn main() {\n" + code + "\n}"
                    target = EXAMPLES / f"{Path(temporary).name}_{path.stem.replace('-', '_').replace('.', '_')}_{index}.rs"
                    with target.open("x", encoding="utf-8") as file:
                        generated.append(target)
                        file.write(code + "\n")
            assert generated, "no Rust examples found"
            subprocess.run(["cargo", "check", "--locked", "-p", "rolly-tokio", "--examples"], cwd=ROOT, check=True)
        finally:
            for target in generated:
                target.unlink()
finally:
    if created:
        EXAMPLES.rmdir()
