#!/usr/bin/env python3
"""Execute annotated Rust and Cargo examples from both README/guide languages.

Each Rust block is a complete binary. Cargo blocks are dependency snippets and
are checked with an empty binary. An immediately preceding annotation declares
kind=run|cargo and a declared feature set. Undeclared blocks fail closed.
Examples run from a fresh temporary directory, using this checkout via a path
dependency. Clock test utilities and serde_json are available as explicit
example fixtures, never as public re-exports from qubit-retry.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

ANNOTATION = re.compile(r"<!-- retry-example: (.*?) -->")
DOCUMENTS = ("README.md", "README.zh_CN.md", "doc/user_guide.md", "doc/user_guide.zh_CN.md")
VERSIONED_DOCUMENTS = (*DOCUMENTS, "doc/design.md", "doc/design.zh_CN.md")
VERSION_DECLARATIONS = ("doc/user_guide.md", "doc/user_guide.zh_CN.md", "doc/design.md", "doc/design.zh_CN.md")
CONSUMER_DEPENDENCIES = {"clock", "clock-test-util", "futures-executor"}


def extract(path):
    """Return executable blocks with their original source locations."""
    lines = path.read_text(encoding="utf-8").splitlines()
    result = []
    index = 0
    while index < len(lines):
        language = lines[index].strip().removeprefix("```")
        if lines[index].strip().startswith("```") and language.startswith(("rust", "toml")) and language not in ("rust", "toml"):
            raise ValueError(f"{path}:{index + 1}: unsupported executable fence modifier")
        if not lines[index].strip().startswith("```") or language not in ("rust", "toml"):
            index += 1
            continue
        start = index
        annotation = ANNOTATION.fullmatch(lines[index - 1].strip()) if index else None
        if annotation is None:
            raise ValueError(f"{path}:{start + 1}: missing executable example annotation")
        attributes = {}
        for item in annotation.group(1).split():
            key, separator, value = item.partition("=")
            if separator and key == "deps" and not value:
                raise ValueError(f"{path}:{start + 1}: empty consumer dependency declaration")
            if not separator or not key or not value:
                raise ValueError(f"{path}:{start + 1}: invalid executable example annotation")
            if key in attributes:
                raise ValueError(f"{path}:{start + 1}: repeated {key} annotation attribute")
            attributes[key] = value
        if not {"kind", "features"}.issubset(attributes) or set(attributes) - {"kind", "features", "deps"}:
            raise ValueError(f"{path}:{start + 1}: invalid executable example annotation attributes")
        kind = attributes["kind"]
        feature_text = attributes["features"]
        if kind not in ("run", "cargo") or not re.fullmatch(r"[a-z,]+", feature_text):
            raise ValueError(f"{path}:{start + 1}: invalid executable example annotation")
        if (language == "rust") != (kind == "run"):
            raise ValueError(f"{path}:{start + 1}: example kind disagrees with fence language")
        features = [] if feature_text == "none" else feature_text.split(",")
        if any(feature not in ("async", "serde", "tokio", "worker") for feature in features) or len(set(features)) != len(features):
            raise ValueError(f"{path}:{start + 1}: unknown feature or repeated feature")
        deps_text = attributes.get("deps", "")
        deps = deps_text.split(",") if deps_text else []
        if any(dependency not in CONSUMER_DEPENDENCIES for dependency in deps) or len(set(deps)) != len(deps):
            raise ValueError(f"{path}:{start + 1}: unknown or repeated consumer dependency")
        if kind == "cargo" and deps:
            raise ValueError(f"{path}:{start + 1}: Cargo example cannot declare consumer dependencies")
        index += 1
        body = []
        while index < len(lines) and lines[index].strip() != "```":
            body.append(lines[index])
            index += 1
        if index == len(lines):
            raise ValueError(f"{path}:{start + 1}: unclosed code block")
        result.append(dict(path=path, line=start + 2, kind=kind, features=features, deps=deps, code="\n".join(body) + "\n"))
        index += 1
    return result


def minor_line(version: str) -> str:
    """Return the x.y minor version prefix without patch."""
    return ".".join(version.split(".")[:2])


def cargo_dependency(example, version):
    """Validate the advertised dependency, including its declared feature set."""
    data = tomllib.loads(example["code"])
    dependency = data.get("dependencies", {}).get("qubit-retry")
    if isinstance(dependency, str):
        dependency = {"version": dependency}
    if not isinstance(dependency, dict):
        raise ValueError("Cargo example requires [dependencies].qubit-retry")
    minor = minor_line(version)
    expected = {f"^{minor}", minor, version}
    if dependency.get("version") not in expected:
        raise ValueError(f"Cargo example version must describe {version}")
    if set(dependency.get("features", [])) != set(example["features"]):
        raise ValueError("Cargo example features disagree with annotation")
    if set(data) != {"dependencies"} or set(data["dependencies"]) != {"qubit-retry"}:
        raise ValueError("Cargo example must contain only the documented qubit-retry dependency")
    return dependency


def check_document_versions(root: Path, version: str) -> None:
    """Ensure version declarations and versioned API links match the package."""
    minor = minor_line(version)
    expected_declaration = f"^{minor}"
    declaration_pattern = re.compile(r"\*\*qubit-retry (\^?[0-9]+\.[0-9]+(?:\.[0-9]+)?)\*\*")
    api_pattern = re.compile(r"https://docs\.rs/qubit-retry/([^/]+)/qubit_retry/")
    for name in VERSIONED_DOCUMENTS:
        text = (root / name).read_text(encoding="utf-8")
        links = list(api_pattern.finditer(text))
        for link in links:
            line = text.count("\n", 0, link.start()) + 1
            if link.group(1) != minor:
                raise ValueError(f"{name}:{line}: API link version {link.group(1)}; expected {minor}")
        if name not in VERSION_DECLARATIONS:
            continue
        declarations = list(declaration_pattern.finditer(text))
        if not declarations:
            raise ValueError(f"{name}:1: missing qubit-retry version declaration; expected {expected_declaration}")
        if len(declarations) != 1:
            line = text.count("\n", 0, declarations[1].start()) + 1
            raise ValueError(f"{name}:{line}: repeated qubit-retry version declaration; expected exactly one {expected_declaration}")
        declaration = declarations[0]
        line = text.count("\n", 0, declaration.start()) + 1
        if declaration.group(1) != expected_declaration:
            raise ValueError(f"{name}:{line}: declared version {declaration.group(1)}; expected {expected_declaration}")


def consumer_manifest(root: Path, example: dict) -> str:
    """Build the smallest consumer manifest required by one documentation example."""
    dependencies = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8")).get("dependencies", {})

    def dependency_version(name):
        dependency = dependencies.get(name)
        version = dependency.get("version") if isinstance(dependency, dict) else dependency
        if not isinstance(version, str):
            raise ValueError(f"Cargo.toml must declare a version for {name}")
        return version

    clock_version = dependency_version("qubit-clock") if example["deps"] else None
    tokio_version = dependency_version("tokio") if example["kind"] == "run" and "tokio" in example["features"] else None
    manifest = (
        '[package]\nname = "retry-doc-example"\nversion = "0.0.0"\nedition = "2024"\n'
        '[dependencies]\nqubit-retry = { path = ' + json.dumps(str(root)) +
        ', default-features = false, features = ' + json.dumps(example["features"]) + ' }\n'
    )
    if "clock-test-util" in example["deps"]:
        manifest += 'qubit-clock = { version = ' + json.dumps(clock_version) + ', features = ["test-util"] }\n'
    elif "clock" in example["deps"]:
        manifest += 'qubit-clock = ' + json.dumps(clock_version) + '\n'
    if "futures-executor" in example["deps"]:
        manifest += 'futures-executor = "0.3"\n'
    if example["kind"] == "run" and "serde" in example["features"]:
        manifest += 'serde_json = "1"\n'
    if example["kind"] == "run" and "tokio" in example["features"]:
        manifest += 'tokio = { version = ' + json.dumps(tokio_version) + ', features = ["rt", "macros", "time"] }\n'
    return manifest


def run_examples(root, fetch=False):
    """Compile and run every language variant without relying on repository cwd."""
    if shutil.which("cargo") is None:
        raise ValueError("cargo is required to verify documentation examples")
    package = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    check_document_versions(root, package["package"]["version"])
    examples = [example for name in DOCUMENTS for example in extract(root / name)]
    if not examples:
        raise ValueError("no executable documentation examples found")
    with tempfile.TemporaryDirectory(prefix="rs-retry-doc-examples-") as directory:
        workspace = Path(directory)
        for ordinal, example in enumerate(examples):
            location = f'{example["path"].relative_to(root)}:{example["line"]}'
            try:
                if example["kind"] == "cargo":
                    cargo_dependency(example, package["package"]["version"])
                consumer = workspace / f"example-{ordinal}"
                (consumer / "src").mkdir(parents=True)
                manifest = consumer_manifest(root, example)
                (consumer / "Cargo.toml").write_text(manifest, encoding="utf-8")
                # Reuse the verified dependency resolution, including locked yanked versions.
                # Cargo prunes unused development dependencies for each consumer.
                shutil.copyfile(root / "Cargo.lock", consumer / "Cargo.lock")
                toolchain = root / "rust-toolchain.toml"
                if toolchain.exists():
                    shutil.copyfile(toolchain, consumer / "rust-toolchain.toml")
                code = example["code"] if example["kind"] == "run" else "fn main() {}\n"
                (consumer / "src/main.rs").write_text(code, encoding="utf-8")
                env = os.environ.copy()
                env["CARGO_TARGET_DIR"] = str(workspace / "target")
                if fetch:
                    fetched = subprocess.run(
                        ["cargo", "fetch"], cwd=consumer, env=env,
                        text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120,
                    )
                    if fetched.returncode:
                        raise ValueError(f"cargo fetch failed (exit {fetched.returncode})\n{fetched.stdout}")
                completed = subprocess.run(
                    ["cargo", "run", "--offline", "--quiet"], cwd=consumer, env=env,
                    text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120,
                )
                if completed.returncode:
                    raise ValueError(completed.stdout)
            except (ValueError, subprocess.TimeoutExpired, OSError) as error:
                raise ValueError(f"{location}: documentation example failed\n{error}") from error
            print(f"PASS {location} ({example['kind']}, features={example['features']})", flush=True)
    print(f"Verified {len(examples)} documentation examples in both languages.")


def main():
    """Use this script's checkout, independent of the caller's working directory."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fetch", action="store_true",
        help="fetch each temporary consumer's dependencies before its offline run",
    )
    args = parser.parse_args()
    try:
        run_examples(Path(__file__).resolve().parents[1], fetch=args.fetch)
    except (ValueError, OSError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
