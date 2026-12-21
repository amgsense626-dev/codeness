#!/usr/bin/env python3
"""Inventory publication docs or local agent-facing files without parsing Rust.

The default publication scope verifies every tracked file against the source
manifest. Explicit working-tree scope includes local instruction/docs files and
reports, rather than accepts, manifest drift. Claim labels are review hints,
never a verification that a document's statements are true. File discovery does
not prove prompt exposure or semantic correctness.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import re
import stat
import subprocess
import sys
from pathlib import Path, PurePosixPath
from typing import Any

MANIFEST = "SOURCE-MANIFEST.json"
DOC_SUFFIXES = {".md", ".markdown", ".txt", ".rst"}
TEMPLATE_SUFFIXES = {".json", ".toml", ".yaml", ".yml"}
RUST_PROMPT_ROOTS = ("rust/prompts/",)
INSTRUCTION_NAMES = {"agents.md", "claude.md", "claude.local.md", "codex.md", "gemini.md", "skill.md", "copilot-instructions.md"}
LOCAL_DOCUMENT_NAMES = {"architecture.md", "rules.md", "spec.md"}
INSTRUCTION_TREES = {
    ".claude": {"agents", "commands", "rules", "skills"},
    ".codeness": {"agents", "commands", "rules", "skills"},
    ".agents": {"runtime", "skills", "state"},
    ".github": {"instructions"},
}
SCOPED_INSTRUCTION_ROOTS = {".codeness", ".agents"}
EXCLUDED_DIRECTORIES = {
    ".git", ".svn", ".hg", "target", "node_modules", "__pycache__", "dist", "build",
    "coverage", ".cache", ".turbo", "cargo-target", "cargo-home", "rustup-home", "sccache", "artifacts",
    ".claude-home", ".claudex-home", ".codeness-home", ".doge",
    "worktrees", ".iteration", ".lane", "results",
}
DOC_DIRECTORY_EXCLUSION_OVERRIDES = {"target", "dist", "build", "coverage", "results", "artifacts"}
CLAIM_SCAN_BYTES = 1024 * 1024
CLAIM_LIMIT = 100
CLAIM_PATTERNS = {
    "capability": re.compile(r"\b(?:supports?|provides?|allows?|can|implements?|features?)\b|支持|提供|能够|可以", re.I),
    "requirement": re.compile(r"\b(?:must|requires?|required|prerequisites?|only)\b|必须|需要|仅限|要求", re.I),
    "guarantee": re.compile(r"\b(?:always|never|guarantees?|secure|safe|atomic|thread.safe|bounded)\b|保证|始终|绝不|安全|原子", re.I),
    "validation": re.compile(r"\b(?:tests?|verified|checks?|benchmarks?|coverage|CI)\b|测试|验证|覆盖率|基准", re.I),
    "version_or_platform": re.compile(r"\b(?:version|Windows|Linux|macOS|MSRV|Rust\s+\d|\d+\.\d+\.\d+)\b|版本|平台", re.I),
    "agent_instruction": re.compile(r"\b(?:you (?:must|should|are)|do not|don't|before|after|use|run)\b|禁止|请|执行|使用|不得", re.I),
}


def checked_path(root: Path, name: str) -> Path:
    if not isinstance(name, str):
        raise ValueError("source paths must be strings")
    relative = PurePosixPath(name)
    if (not relative.parts or relative.is_absolute() or relative.as_posix() != name
            or ".." in relative.parts or "\\" in name or ":" in name):
        raise ValueError(f"unsafe source path: {name!r}")
    path = root / relative
    for entry in (path, *path.parents):
        info = entry.lstat()
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
            raise ValueError(f"linked source path: {name!r}")
        if entry == root:
            break
    if not path.is_file() or not path.resolve().is_relative_to(root):
        raise ValueError(f"missing or escaped source path: {name!r}")
    return path


def write_output(path: Path, text: str) -> None:
    path = path.absolute()
    for entry in (path, *path.parents):
        try:
            info = entry.lstat()
        except FileNotFoundError as error:
            if entry == path:
                continue
            raise ValueError(f"missing output parent: {entry}") from error
        except OSError as error:
            raise ValueError(f"could not inspect output path: {error}") from error
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400):
            raise ValueError("output path must not traverse a symbolic link or reparse point")
        if entry == path and not stat.S_ISREG(info.st_mode):
            raise ValueError(f"output path is not a regular file: {path}")
        if entry != path and not stat.S_ISDIR(info.st_mode):
            raise ValueError(f"output parent is not a directory: {entry}")
    path.write_text(text, encoding="utf-8")


def tracked_files(root: Path, supplied: Path | None) -> set[str]:
    if supplied is not None:
        values = supplied.read_text(encoding="utf-8").splitlines()
    else:
        values = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"]).decode("utf-8").split("\0")
    return {value.replace("\\", "/") for value in values if value}


def _unique_json_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON object key: {key!r}")
        result[key] = value
    return result


def load_manifest(root: Path) -> dict[str, str]:
    record: Any = json.loads(
        (root / MANIFEST).read_text(encoding="utf-8"), object_pairs_hook=_unique_json_object
    )
    files = record.get("files") if isinstance(record, dict) else None
    if not isinstance(record, dict) or record.get("schema_version") != 1 or not isinstance(files, dict) or not files:
        raise ValueError("invalid source manifest")
    out: dict[str, str] = {}
    for name, digest in files.items():
        if not isinstance(name, str) or not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise ValueError(f"unsafe manifest path: {name!r}")
        checked_path(root, name)
        out[name] = digest
    return out


def verify_boundary(root: Path, tracked: set[str], manifest: dict[str, str]) -> None:
    expected = set(manifest) | {MANIFEST}
    if tracked != expected:
        missing = sorted(expected - tracked)
        extra = sorted(tracked - expected)
        raise ValueError(f"tracked source boundary differs from manifest (missing={missing}, extra={extra})")
    payload = publication_payload(root)
    if payload is not None and set(payload) != set(manifest):
        payload = None
    for name, digest in manifest.items():
        path = checked_path(root, name)
        data = payload[name] if payload is not None else path.read_bytes().replace(b"\r\n", b"\n")
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f"manifest hash mismatch: {name}")


def publication_payload(root: Path) -> dict[str, bytes] | None:
    exporter_path = root / "scripts/export-source.py"
    if not exporter_path.is_file():
        return None
    checked_path(root, "scripts/export-source.py")
    spec = importlib.util.spec_from_file_location("source_export_inventory", exporter_path)
    if spec is None or spec.loader is None:
        raise ValueError("cannot load source exporter")
    exporter = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(exporter)
    return exporter.prepare_payload(root)


def classify(name: str) -> tuple[str, str] | None:
    rel = PurePosixPath(name)
    if name == MANIFEST:
        return None
    suffix = rel.suffix.lower()
    # Rust is executable source, even when it embeds prompts or templates.
    if suffix == ".rs":
        return None
    if any(name.startswith(prefix) for prefix in RUST_PROMPT_ROOTS):
        return ("runtime_prompt_asset", "embedded runtime prompt/catalog asset; documentation suffixes receive prose claim review")
    if suffix in DOC_SUFFIXES:
        return ("prose_document", "human-readable documentation/instruction text")
    if suffix in TEMPLATE_SUFFIXES:
        return ("template_or_config", "structured template/config asset; not prose")
    return None


def local_agent_file(name: str) -> bool:
    rel = PurePosixPath(name)
    parts = tuple(part.lower() for part in rel.parts)
    if rel.as_posix().lower() == ".agents/state/current.json":
        return True
    # A README or explicit instruction/document basename must not admit runtime state outside these trees.
    for index, part in enumerate(parts[:-1]):
        # The production loader also probes this direct file in each project root.
        if part == ".codeness" and parts[index + 1:] == ("claude.md",):
            continue
        if part in SCOPED_INSTRUCTION_ROOTS and parts[index + 1] not in INSTRUCTION_TREES[part]:
            return False
    lower = rel.name.lower()
    return (lower in INSTRUCTION_NAMES or lower in LOCAL_DOCUMENT_NAMES
            or lower.startswith("readme")
            or lower.endswith(".instructions.md")
            or (rel.suffix.lower() in DOC_SUFFIXES and (
                parts[0] == "docs"
                or (len(parts) > 2 and parts[1] in INSTRUCTION_TREES.get(parts[0], ()))
            )) or (name.startswith(RUST_PROMPT_ROOTS) and rel.suffix.lower() in DOC_SUFFIXES | TEMPLATE_SUFFIXES))


def local_agent_files(root: Path) -> tuple[set[str], list[str]]:
    found: set[str] = set()
    skipped: list[str] = []
    pending = [root]
    while pending:
        directory = pending.pop()
        with os.scandir(directory) as entries:
            for entry in entries:
                relative = Path(entry.path).relative_to(root).as_posix()
                info = entry.stat(follow_symlinks=False)
                if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
                    skipped.append(relative)
                    continue
                if entry.is_dir(follow_symlinks=False):
                    lower = entry.name.lower()
                    parent = directory.name.lower()
                    if directory != root and parent in SCOPED_INSTRUCTION_ROOTS and lower not in INSTRUCTION_TREES[parent]:
                        continue
                    docs_override = (relative.lower().startswith("docs/")
                                     and lower in DOC_DIRECTORY_EXCLUSION_OVERRIDES)
                    if (lower not in EXCLUDED_DIRECTORIES or docs_override) and not lower.startswith(("target-", "cargo-target-", ".tmp-", ".scratch-", "scratch-", ".lane-")):
                        pending.append(Path(entry.path))
                elif entry.is_file(follow_symlinks=False) and local_agent_file(relative):
                    found.add(relative)
    return found, sorted(skipped)


def claim_review(data: bytes, kind: str, name: str = "") -> dict[str, Any]:
    prose = kind == "prose_document" or (kind == "runtime_prompt_asset"
                                        and PurePosixPath(name).suffix.lower() in DOC_SUFFIXES)
    if not prose:
        return {"status": "excluded_non_prose", "candidates": []}
    candidates = []
    limit_reached = False
    for number, line in enumerate(data[:CLAIM_SCAN_BYTES].decode("utf-8", errors="replace").splitlines(), 1):
        labels = [name for name, pattern in CLAIM_PATTERNS.items() if pattern.search(line)]
        if labels:
            if len(candidates) == CLAIM_LIMIT:
                limit_reached = True
                break
            candidates.append({"line": number, "labels": labels, "excerpt": line.strip()[:240]})
    return {"status": "draft_requires_human_review", "scan_truncated": len(data) > CLAIM_SCAN_BYTES,
            "candidate_limit_reached": limit_reached, "candidates": candidates}


def inventory(root: Path, tracked: set[str] | None = None, scope: str = "publication") -> dict[str, Any]:
    root = root.resolve()
    manifest = load_manifest(root)
    tracked = tracked if tracked is not None else tracked_files(root, None)
    if scope not in {"publication", "working-tree"}:
        raise ValueError(f"unknown inventory scope: {scope}")
    if scope == "publication":
        verify_boundary(root, tracked, manifest)
    payload = publication_payload(root) if scope == "publication" else None
    local, skipped = local_agent_files(root) if scope == "working-tree" else (set(), [])
    expected = set(manifest) | {MANIFEST}
    rows = []
    for name in sorted(tracked | local):
        kind = classify(name)
        if kind is None:
            continue
        raw = checked_path(root, name).read_bytes()
        data = payload[name] if payload is not None and name in payload else raw
        digest = hashlib.sha256(data).hexdigest()
        rows.append({"path": name, "bytes": len(raw), "sha256": digest,
                     "class": kind[0], "basis": kind[1], "tracked": name in tracked,
                     "publication_member": name in manifest,
                     "manifest_hash_matches": (hashlib.sha256(data).hexdigest() == manifest[name] if name in manifest else None),
                     "agent_facing": local_agent_file(name), "claim_review": claim_review(data, kind[0], name)})
    return {"schema_version": 1, "manifest_file_count": len(manifest),
            "tracked_file_count": len(tracked), "inventory_scope": scope,
            "publication_hashes_verified": scope == "publication",
            "tracked_boundary_matches_manifest": tracked == expected,
            "tracked_files_outside_manifest": sorted(tracked - expected),
            "manifest_files_not_tracked": sorted(expected - tracked),
            "local_only_file_count": sum(not row["tracked"] for row in rows),
            "agent_facing_file_count": sum(row["agent_facing"] for row in rows),
            "claim_classification": "heuristic draft; labels do not establish truth, correctness, or completeness",
            "discovery_evidence": "file discovery only; does not prove prompt exposure or semantic correctness",
            "local_scan_boundary": "repository root only; selected docs/instruction/prompt files including docs/target and generated-name docs subdirectories; .codeness limited to CLAUDE.md and agents/commands/rules/skills and .agents to runtime/skills/state including state/current.json; no parent/user-home scan, Rust parsing, or linked-directory traversal",
            "excluded_directory_names": sorted(EXCLUDED_DIRECTORIES), "skipped_linked_paths": skipped,
            "prose_or_template_files": rows}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--tracked-list", type=Path)
    parser.add_argument("--scope", choices=("publication", "working-tree"), default="publication")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    result = inventory(args.root, tracked_files(args.root, args.tracked_list) if args.tracked_list else None, args.scope)
    text = json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
    if args.output:
        write_output(args.output, text)
    else:
        # JSON is UTF-8 regardless of the Windows console's legacy code page.
        # Inventory excerpts may contain text outside that code page.
        if hasattr(sys.stdout, "reconfigure"):
            sys.stdout.reconfigure(encoding="utf-8")
        print(text, end="")


if __name__ == "__main__":
    main()
