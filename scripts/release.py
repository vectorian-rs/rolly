"""Release tasks for mise. See docs/verification-gaps.md for the runbook."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import tomllib

from release_consumers import smoke_test

ROOT = Path(__file__).resolve().parents[1]
CRATES = ("rolly", "rolly-tracing", "rolly-tokio")  # publication order
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
TAG = f"v{VERSION}"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def run(*args):
    print("+", *args, flush=True)
    subprocess.run(args, check=True)


def check():
    run("cargo", "fmt", "--all", "--check")
    run(
        "cargo",
        "clippy",
        "--locked",
        "--workspace",
        "--all-targets",
        "--all-features",
        "--",
        "-D",
        "warnings",
    )
    run("cargo", "test", "--locked", "--workspace", "--all-features")
    run("cargo", "test", "--locked", "-p", "rolly-tokio", "--no-default-features", "--lib")
    run("python3", "docs/check_rust_examples.py")
    run(
        "cargo",
        "check",
        "--locked",
        "--manifest-path",
        "rolly/verification/fuzz/Cargo.toml",
        "--bins",
    )


def archives():
    return {name: ROOT / "target/package" / f"{name}-{VERSION}.crate" for name in CRATES}


def checksums():
    lines = []
    for path in archives().values():
        require(path.is_file(), "Run mise run release:package first")
        lines.append(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n")
    return "".join(lines)


def verify_packages(sha):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for name, archive in archives().items():
            with tarfile.open(archive) as tar:
                tar.extractall(root, filter="data")
            crate = root / archive.stem
            vcs = json.loads((crate / ".cargo_vcs_info.json").read_text())["git"]
            require(vcs["sha1"] == sha and not vcs.get("dirty"), f"Wrong provenance: {name}")
            for file in ("README.md", "LICENSE"):
                require(
                    (crate / file).read_bytes() == (ROOT / file).read_bytes(),
                    f"{name}: incorrect {file}",
                )
            manifest = tomllib.loads((crate / "Cargo.toml").read_text())
            require(manifest["package"]["version"] == VERSION, f"{name}: wrong version")
            for dep, spec in manifest["dependencies"].items():
                if dep in CRATES:
                    require(spec["version"] == f"={VERSION}", f"{name}: incorrect pin for {dep}")
        smoke_test(root, VERSION, registry=False)


def approval(action, sha):
    key = f"ROLLY_{action.upper()}"
    require(os.getenv(key) == f"{TAG}@{sha}", f"Requires explicit {key}={TAG}@{sha}")
    require(output("git", "branch", "--show-current") == "main", "Use main")
    remote = output("git", "ls-remote", "origin", "refs/heads/main", f"refs/tags/{TAG}")
    require(remote == f"{sha}\trefs/heads/main", "Remote main differs or tag already exists")
    require(not output("git", "tag", "--list", TAG), f"{TAG} already exists locally")
    runs = json.loads(
        output(
            "gh",
            "run",
            "list",
            "--commit",
            sha,
            "--branch",
            "main",
            "--event",
            "push",
            "--json",
            "workflowName,conclusion",
        )
    )
    states = {}
    for job in runs:
        states.setdefault(job["workflowName"], job["conclusion"])
    require(
        {"CI", "Dependencies"} <= states.keys() and all(v == "success" for v in states.values()),
        f"Check main CI: {states}",
    )


def registry_check(*, publish):
    # Resume a partial publication only for versions matching the verified bytes.
    for name, path in archives().items():
        index = output(
            "curl",
            "-sSL",
            "--max-time",
            "30",
            f"https://index.crates.io/ro/ll/{name}",
            "-w",
            "\n%{http_code}",
        )
        body, _, status = index.rpartition("\n")
        require(status in ("200", "404"), f"Cannot read index for {name}: HTTP {status}")
        entries = body.splitlines() if status == "200" else []
        for entry in map(json.loads, entries):
            if entry["vers"] == VERSION:
                require(
                    not entry["yanked"]
                    and entry["cksum"] == hashlib.sha256(path.read_bytes()).hexdigest(),
                    f"{name}: published version differs or is yanked",
                )
                print(f"{name} {VERSION} already published")
                break
        else:
            require(publish, f"{name} {VERSION} is not yet visible on crates.io")
            run("cargo", "publish", "--locked", "--registry", "crates-io", "-p", name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["check", "package", "verify", "publish", "tag"])
    action = parser.parse_args().action
    os.chdir(ROOT)
    sha = output("git", "rev-parse", "HEAD")
    print(f"{TAG}@{sha}", flush=True)
    require(
        not output("git", "status", "--porcelain"), "Commit or set aside working tree changes first"
    )
    evidence = ROOT / "target/release-evidence" / sha
    evidence.mkdir(parents=True, exist_ok=True)
    checked = evidence / "checked"
    manifest = evidence / "SHA256SUMS"
    verified = evidence / "verified"
    if action == "check":
        checked.unlink(missing_ok=True)
        check()
        checked.write_text(output("rustc", "-Vv") + "\n")
        return
    if action == "package":
        verified.unlink(missing_ok=True)
        manifest.unlink(missing_ok=True)
        packages = [arg for name in CRATES for arg in ("-p", name)]
        # Cargo's temporary registry can reuse a previous candidate with the same version.
        # Isolate both the registry and compiled dependencies before copying out the archives.
        with tempfile.TemporaryDirectory(dir=evidence) as tmp:
            run("cargo", "package", "--locked", "--target-dir", tmp, *packages)
            for path in archives().values():
                path.parent.mkdir(parents=True, exist_ok=True)
                (Path(tmp) / "package" / path.name).replace(path)
        manifest.write_text(checksums())
        print(manifest.read_text(), end="")
        return
    require(
        manifest.is_file() and manifest.read_text() == checksums(),
        "Run release:package for this commit",
    )
    if action == "verify":
        verified.unlink(missing_ok=True)
        verify_packages(sha)
        verified.write_text(manifest.read_text())
        return
    require(
        checked.is_file() and verified.is_file() and verified.read_text() == checksums(),
        "Run release:check and release:verify first",
    )
    approval(action, sha)
    registry_check(publish=action == "publish")
    if action == "tag":
        with tempfile.TemporaryDirectory() as tmp:
            smoke_test(Path(tmp), VERSION, registry=True)
        run("git", "tag", "-a", TAG, sha, "-m", f"Rolly {TAG}")
        run("git", "push", "origin", f"refs/tags/{TAG}")


if __name__ == "__main__":
    main()
