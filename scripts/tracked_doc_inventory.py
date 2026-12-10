#!/usr/bin/env python3
"""Deterministically inventory tracked docs/templates without parsing Rust prompts.

It accepts a repository root and an optional tracked-file list, verifies the
publication manifest boundary, and emits canonical JSON suitable for CI diffs.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
from pathlib import Path, PurePosixPath
from typing import Any

MANIFEST = "SOURCE-MANIFEST.json"
DOC_SUFFIXES = {".md", ".markdown", ".txt", ".rst"}
TEMPLATE_SUFFIXES = {".json", ".toml", ".yaml", ".yml"}
RUST_PROMPT_ROOTS = ("rust/prompts/",)


def tracked_files(root: Path, supplied: Path | None) -> set[str]:
    if supplied is not None:
        values = supplied.read_text(encoding="utf-8").splitlines()
    else:
        values = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"]).decode("utf-8").split("\0")
    return {value.replace("\\", "/") for value in values if value}


def load_manifest(root: Path) -> dict[str, str]:
    record: Any = json.loads((root / MANIFEST).read_text(encoding="utf-8"))
    files = record.get("files") if isinstance(record, dict) else None
    if not isinstance(record, dict) or record.get("schema_version") != 1 or not isinstance(files, dict) or not files:
        raise ValueError("invalid source manifest")
    out: dict[str, str] = {}
    for name, digest in files.items():
        rel = PurePosixPath(name)
        if not isinstance(name, str) or not isinstance(digest, str) or rel.as_posix() != name or rel.is_absolute() or ".." in rel.parts:
            raise ValueError(f"unsafe manifest path: {name!r}")
        out[name] = digest
    return out


def verify_boundary(root: Path, tracked: set[str], manifest: dict[str, str]) -> None:
    expected = set(manifest) | {MANIFEST}
    if tracked != expected:
        missing = sorted(expected - tracked)
        extra = sorted(tracked - expected)
        raise ValueError(f"tracked source boundary differs from manifest (missing={missing}, extra={extra})")
    for name, digest in manifest.items():
        path = root / PurePosixPath(name)
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError(f"manifest hash mismatch: {name}")


def classify(name: str) -> tuple[str, str] | None:
    rel = PurePosixPath(name)
    if name == MANIFEST:
        return None
    suffix = rel.suffix.lower()
    # Rust is executable source, even when it embeds prompts or templates.
    if suffix == ".rs":
        return None
    if any(name.startswith(prefix) for prefix in RUST_PROMPT_ROOTS):
        return ("runtime_prompt_asset", "embedded runtime prompt/catalog asset; excluded from prose claims")
    if suffix in DOC_SUFFIXES:
        return ("prose_document", "human-readable documentation/instruction text")
    if suffix in TEMPLATE_SUFFIXES:
        return ("template_or_config", "structured template/config asset; not prose")
    return None


def inventory(root: Path, tracked: set[str] | None = None) -> dict[str, Any]:
    root = root.resolve()
    manifest = load_manifest(root)
    tracked = tracked if tracked is not None else tracked_files(root, None)
    verify_boundary(root, tracked, manifest)
    rows = []
    for name in sorted(tracked):
        kind = classify(name)
        if kind is None:
            continue
        data = (root / PurePosixPath(name)).read_bytes()
        rows.append({"path": name, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest(),
                     "class": kind[0], "basis": kind[1]})
    return {"schema_version": 1, "manifest_file_count": len(manifest),
            "tracked_file_count": len(tracked), "prose_or_template_files": rows}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--tracked-list", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    result = inventory(args.root, tracked_files(args.root, args.tracked_list) if args.tracked_list else None)
    text = json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
    if args.output:
        args.output.write_text(text, encoding="utf-8")
    else:
        print(text, end="")


if __name__ == "__main__":
    main()
