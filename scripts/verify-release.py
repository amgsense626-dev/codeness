#!/usr/bin/env python3
"""Fail-fast checks for release tags and the Windows npm payload."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import tomllib
from pathlib import Path


PACKAGE_LAUNCHER = "./bin/codeness.cjs"
PACKAGE_BINARY = "target/release/codeness.exe"
PACKAGE_FILES = {
    "bin/codeness.cjs",
    PACKAGE_BINARY,
    "README.md",
    "LICENSE",
}


def fail(message: str) -> None:
    raise SystemExit(f"verify-release: {message}")


def load_metadata(root: Path) -> tuple[str, dict]:
    cargo_path = root / "Cargo.toml"
    package_path = root / "package.json"
    try:
        with cargo_path.open("rb") as cargo_file:
            cargo = tomllib.load(cargo_file)
    except (OSError, tomllib.TOMLDecodeError) as error:
        fail(f"cannot read {cargo_path}: {error}")
    try:
        package = json.loads(package_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        fail(f"cannot read {package_path}: {error}")
    try:
        version = cargo["package"]["version"]
    except (KeyError, TypeError):
        fail("Cargo.toml is missing [package].version")
    if not isinstance(version, str) or not version:
        fail("Cargo.toml [package].version must be a non-empty string")
    return version, package


def verify_package(root: Path, version: str, package: dict) -> None:
    if package.get("version") != version:
        fail(
            f"package.json version {package.get('version')!r} does not match "
            f"Cargo.toml version {version!r}"
        )
    if package.get("os") != ["win32"]:
        fail('package.json must declare os: ["win32"]')
    node_range = (package.get("engines") or {}).get("node", "")
    match = re.match(r">=\s*([0-9]+)", str(node_range))
    if not match or int(match.group(1)) < 24:
        fail("package.json must require Node 24 or newer")
    if (package.get("bin") or {}).get("codeness") != PACKAGE_LAUNCHER:
        fail(f"package.json bin.codeness must point at {PACKAGE_LAUNCHER}")

    files = package.get("files")
    if not isinstance(files, list):
        fail("package.json files must be an explicit array")
    normalized = [str(entry).replace("\\", "/") for entry in files]
    if "bin/codeness.cjs" not in normalized or PACKAGE_BINARY not in normalized:
        fail(f"package.json files must include bin/codeness.cjs and {PACKAGE_BINARY}")
    unexpected = sorted(set(normalized) - PACKAGE_FILES)
    if unexpected:
        fail(f"unexpected package payload entries: {', '.join(unexpected)}")
    broad_target = [
        entry
        for entry in normalized
        if entry == "target"
        or entry == "target/"
        or (entry.startswith("target/") and entry != PACKAGE_BINARY)
    ]
    if broad_target:
        fail(f"broad Cargo target output is excluded from the package: {broad_target}")

    launcher = (root / "bin" / "codeness.cjs").read_bytes()
    if b"\r" in launcher:
        fail("bin/codeness.cjs contains CR bytes; npm pack must ship LF-only source")
    if not launcher.startswith(b"#!/usr/bin/env node\n"):
        fail("bin/codeness.cjs must start with a bare-LF node shebang")

    attributes = {
        line.strip()
        for line in (root / ".gitattributes").read_text(encoding="utf-8").splitlines()
    }
    for rule in ("*.cjs text eol=lf", "bin/*.cjs text eol=lf"):
        if rule not in attributes:
            fail(f".gitattributes must pin launcher line endings with: {rule}")


def verify_tag(tag: str, version: str) -> None:
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        fail("expected a release tag of the form vX.Y.Z")
    if tag != f"v{version}":
        fail(f"Cargo.toml version {version} does not match tag {tag}")


def expected_cli_version(package: dict) -> str:
    value = package.get("legacyVersion")
    if value is None:
        value = package.get("version")
    if not isinstance(value, str) or not value.strip() or any(ord(char) < 32 or ord(char) == 127 for char in value):
        fail("CLI display version must be a non-empty single-line string")
    return value


def verify_binary_version(binary: Path, package: dict) -> None:
    expected = f"{expected_cli_version(package)} (CodeNess Legacy)"
    try:
        result = subprocess.run(
            [str(binary.resolve()), "--version"], capture_output=True,
            text=True, encoding="utf-8", timeout=30, check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        fail(f"cannot verify release binary: {error}")
    if result.returncode != 0:
        fail(f"release binary --version exited {result.returncode}")
    if result.stdout.rstrip("\r\n") != expected:
        fail(f"release binary version {result.stdout.rstrip()!r} does not match {expected!r}")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--tag")
    parser.add_argument("--expected-asset")
    parser.add_argument("--github-output", type=Path)
    parser.add_argument("--binary", type=Path, help="verify the built executable's exact CLI display version")
    args = parser.parse_args()

    root = args.root.resolve()
    version, package = load_metadata(root)
    verify_package(root, version, package)
    cli_version = expected_cli_version(package)
    if args.tag:
        verify_tag(args.tag, version)

    asset = f"codeness-{version}-windows-x64.exe"
    if args.expected_asset and args.expected_asset != asset:
        fail(f"expected asset {args.expected_asset!r} does not match {asset!r}")
    if args.binary:
        verify_binary_version(args.binary, package)

    result = {
        "version": f"v{version}" if args.tag else version,
        "semver": version,
        "asset": asset,
        "cli_version": cli_version,
    }
    if args.github_output:
        with args.github_output.open("a", encoding="utf-8", newline="\n") as output:
            for key, value in result.items():
                output.write(f"{key}={value}\n")
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
