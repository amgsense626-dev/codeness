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
import codecs
from pathlib import Path, PurePosixPath
from typing import Any

MANIFEST = "SOURCE-MANIFEST.json"
DOC_SUFFIXES = {".md", ".markdown", ".txt", ".rst"}
TEMPLATE_SUFFIXES = {".json", ".toml", ".yaml", ".yml"}
REPOSITORY_SUFFIXES = DOC_SUFFIXES | TEMPLATE_SUFFIXES | {".mdx", ".adoc", ".asciidoc", ".mdc"}
RUST_PROMPT_ROOTS = ("rust/prompts/",)
INSTRUCTION_NAMES = {"agents.md", "claude.md", "claude.local.md", "codex.md", "gemini.md", "skill.md", "copilot-instructions.md"}
LOCAL_DOCUMENT_NAMES = {"architecture.md", "rules.md", "spec.md"}
INSTRUCTION_TREES = {
    ".claude": {"agents", "commands", "rules", "skills"},
    ".codeness": {"agents", "commands", "rules", "skills"},
    ".agents": {"runtime", "skills", "state"},
    ".github": {"instructions"},
    ".cursor": {"rules", "commands"},
}
SCOPED_INSTRUCTION_ROOTS = {".codeness", ".agents", ".cursor"}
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

EMBEDDED_PROMPT_DISCOVERY = (
    "explicit symbol registry only; no arbitrary Rust parsing, rendered prompt reconstruction, or input/output schema enumeration; "
    "dynamic MCP/plugin descriptions and external managed/user/project/plugin skills or rules are outside static inventory"
)
EXTERNAL_INPUTS_NOT_SCANNED = [
    {"kind": "managed_user_project_plugin_instructions_and_skills",
     "reason": "These sources live outside the repository or are supplied dynamically at runtime."},
]

_PROMPT_SYMBOLS = {
    "rust/agents.rs": {
        "GENERAL_PURPOSE_GUIDELINES": "agent_prompt_fragment",
        "general_purpose_system_prompt": "system_prompt_builder",
        "claude_code_guide_base_prompt": "agent_prompt_builder",
        "claude_code_guide_system_prompt": "system_prompt_builder",
        "MEMORY_INSTRUCTION_PROMPT": "instruction_constant",
    },
    "rust/chrome.rs": {"chrome_system_prompt": "system_prompt_builder"},
    "rust/command_registry.rs": {"review_prompt": "slash_command_prompt"},
    "rust/commands.rs": {"COMMIT_TEMPLATE": "slash_command_template"},
    "rust/prompt_environment.rs": {"WORKTREE_DESCRIPTION": "environment_prompt_fragment"},
    "rust/permissions.rs": {"DENIAL_WORKAROUND_GUIDANCE": "permission_message_fragment"},
    "rust/tools/agent_tool.rs": {"AGENT_PROMPT_HEAD": "tool_description_fragment"},
    "rust/tools/file_tools.rs": {"READ_DESCRIPTION": "tool_description"},
    "rust/tools/task_store.rs": {"CREATE_PROMPT": "tool_description"},
    "rust/tools/web_fetch.rs": {"WEB_FETCH_DESCRIPTION": "tool_description"},
    "rust/tools/skill.rs": {"SKILL_DESCRIPTION": "tool_description"},
    "rust/tools/todo.rs": {"TODO_WRITE_DESCRIPTION": "tool_description"},
    "rust/tools/tool_search.rs": {
        "PROMPT_HEAD": "tool_description_fragment",
        "TOOL_LOCATION_HINT_DELTA": "tool_description_fragment",
        "TOOL_LOCATION_HINT_PREPENDED": "tool_description_fragment",
        "PROMPT_TAIL": "tool_description_fragment",
    },
    "rust/tools/notebook.rs": {"definition": "tool_definition_builder"},
    "rust/tools/brief_tool.rs": {"BRIEF_TOOL_PROMPT": "tool_description"},
    "rust/tools/discover_skills.rs": {"DESCRIPTION": "tool_description"},
    "rust/tools/lsp_tool.rs": {"DESCRIPTION": "tool_description"},
    "rust/tools/remote_trigger.rs": {"PROMPT": "tool_description"},
    "rust/tools/synthetic_output.rs": {"PROMPT": "tool_description"},
    "rust/tools/background_tasks.rs": {
        "TASK_STOP_DESCRIPTION": "tool_description",
        "TASK_OUTPUT_DESCRIPTION": "tool_description",
    },
    "rust/tools/config_tool.rs": {"CONFIG_PROMPT": "tool_description"},
    "rust/tools/sleep_tool.rs": {"PROMPT": "tool_description"},
    "rust/tools/tungsten.rs": {"PROMPT": "tool_description"},
    "rust/tools/send_user_file.rs": {"DESCRIPTION": "tool_description"},
    "rust/tools/cron.rs": {
        "build_cron_create_prompt": "tool_description_builder",
        "build_cron_delete_prompt": "tool_description_builder",
        "build_cron_list_prompt": "tool_description_builder",
    },
    "rust/tools/web_search.rs": {"web_search_prompt": "tool_description_builder"},
}
_KIND_CLASSIFICATION = {
    "agent_prompt_fragment": "irreducible_judgment",
    "system_prompt_builder": "irreducible_judgment_with_mechanical_runtime_gates",
    "agent_prompt_builder": "irreducible_judgment_with_mechanical_runtime_gates",
    "instruction_constant": "irreducible_judgment",
    "slash_command_prompt": "irreducible_judgment_with_mechanical_runtime_gates",
    "slash_command_template": "mechanically_enforceable_and_irreducible_judgment",
    "environment_prompt_fragment": "mechanically_enforceable_and_irreducible_judgment",
    "permission_message_fragment": "mechanically_enforceable_and_irreducible_judgment",
    "tool_description_fragment": "mechanically_enforceable_and_irreducible_judgment",
    "tool_description": "mechanically_enforceable_and_irreducible_judgment",
    "tool_definition_builder": "mechanically_enforceable_and_irreducible_judgment",
    "tool_description_builder": "mechanically_enforceable_and_irreducible_judgment",
}
EMBEDDED_AGENT_PROMPT_SOURCES = [
    {
        "path": path,
        "symbols": [
            {
                "name": name,
                "kind": kind,
                "classification": _KIND_CLASSIFICATION[kind],
                "basis": "Explicit source registry entry; classification separates mechanically checked exposure/gates from prompt judgment.",
            }
            for name, kind in symbols.items()
        ],
    }
    for path, symbols in _PROMPT_SYMBOLS.items()
]
EMBEDDED_PROMPT_SYMBOLS = {
    (source["path"], symbol["name"]): symbol
    for source in EMBEDDED_AGENT_PROMPT_SOURCES
    for symbol in source["symbols"]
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
        raw = path.read_bytes()
        data = payload[name] if payload is not None else raw.replace(b"\r\n", b"\n")
        if hashlib.sha256(data).hexdigest() != digest and hashlib.sha256(raw).hexdigest() != digest:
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
    if name.lower() == ".cursorrules":
        return ("prose_document", "repository model instruction candidate")
    suffix = rel.suffix.lower()
    if rel.name.lower() == "license":
        return ("prose_document", "repository license text; legal terms require owner review")
    # Rust is executable source, even when it embeds prompts or templates.
    if suffix == ".rs":
        return None
    if any(name.startswith(prefix) for prefix in RUST_PROMPT_ROOTS):
        return ("runtime_prompt_asset", "embedded runtime prompt/catalog asset; documentation suffixes receive prose claim review")
    if suffix in DOC_SUFFIXES | {".mdx", ".adoc", ".asciidoc", ".mdc"}:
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
    if any(part in {"claim-reviews", "field-reviews"} for part in parts):
        return False
    lower = rel.name.lower()
    return (name.lower() == ".cursorrules" or lower in INSTRUCTION_NAMES or lower in LOCAL_DOCUMENT_NAMES
            or lower.startswith("readme")
            or lower.endswith(".instructions.md")
            or (rel.suffix.lower() in DOC_SUFFIXES | {".mdc"} and (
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


def audience_and_exposure(name: str) -> tuple[list[str], str]:
    lower = name.lower()
    if lower.startswith(".agents/runtime/") or lower.startswith(".agents/skills/"):
        return ["local_worker"], "direct_runtime"
    if lower.startswith(".agents/state/"):
        return ["developer"], "historical_only"
    if lower == ".cursorrules" or lower.startswith(".cursor/rules/") or lower.startswith(".cursor/commands/"):
        return ["model"], "gated_runtime"
    if lower.startswith(".claude/") or lower.startswith(".codeness/"):
        return ["local_worker"], "direct_runtime"
    if lower.startswith(".github/instructions/"):
        return ["model"], "gated_runtime"
    return ["human_operator", "developer"], "documentation_only"


def _repository_files(root: Path, include_archives: bool) -> tuple[set[str], list[str]]:
    found: set[str] = set()
    skipped: list[str] = []
    pending = [root]
    while pending:
        directory = pending.pop()
        try:
            entries = list(os.scandir(directory))
        except OSError:
            continue
        for entry in entries:
            relative = Path(entry.path).relative_to(root).as_posix()
            metadata = entry.stat(follow_symlinks=False)
            if stat.S_ISLNK(metadata.st_mode) or getattr(metadata, "st_file_attributes", 0) & 0x400:
                skipped.append(relative)
                continue
            if entry.is_dir(follow_symlinks=False):
                lower = entry.name.lower()
                if lower in EXCLUDED_DIRECTORIES and not (lower == ".iteration" and include_archives):
                    continue
                pending.append(Path(entry.path))
                continue
            if not entry.is_file(follow_symlinks=False):
                continue
            if any(part.lower() in {"claim-reviews", "field-reviews"} for part in PurePosixPath(relative).parts):
                continue
            if Path(entry.name).suffix.lower() in REPOSITORY_SUFFIXES or entry.name.lower() in {"license", ".cursorrules"}:
                found.add(relative)
    return found, sorted(skipped)


def git_snapshot(root: Path) -> tuple[dict[str, Any], dict[str, str]]:
    revision = subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"]).decode("ascii").strip()
    raw = subprocess.check_output(["git", "-C", str(root), "status", "--porcelain=v1", "-z", "--untracked-files=all"])
    tokens = raw.decode("utf-8", errors="surrogateescape").split("\0")
    statuses: dict[str, str] = {}
    index = 0
    while index < len(tokens):
        token = tokens[index]
        index += 1
        if not token:
            continue
        status = token[:2]
        name = token[3:]
        if "R" in status or "C" in status:
            index += 1
        if name:
            statuses[name.replace("\\", "/")] = status
    return {"head": revision, "status_entry_count": len(statuses)}, statuses


def inventory_embedded_agent_prompt_sources(
    root: Path, tracked: set[str], manifest: dict[str, str], include_untracked: bool = False
) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for source in EMBEDDED_AGENT_PROMPT_SOURCES:
        path = source["path"]
        if path not in tracked and not include_untracked:
            continue
        try:
            data = checked_path(root, path).read_bytes()
        except (OSError, ValueError):
            continue
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            continue
        for symbol in source["symbols"]:
            name = symbol["name"]
            declaration = re.search(
                rf"(?m)^\s*(?:(?:pub(?:\([^)]*\))?\s+)?(?:const|static|fn)\s+){re.escape(name)}\b", text
            )
            if declaration is None:
                continue
            rows.append({
                "source_path": path,
                "symbol": name,
                "declaration_line": text.count("\n", 0, declaration.start()) + 1,
                "source_bytes": len(data),
                "source_sha256": hashlib.sha256(data).hexdigest(),
                "class": "embedded_agent_prompt_source",
                "kind": "runtime_prompt_source",
                "claim_review": {"status": "source_level_manual_classification", "candidates": []},
                "claim_classification": symbol["classification"],
                "classification_basis": symbol["basis"],
                "publication_member": path in manifest,
            })
    return rows


def _decode_source_text(data: bytes) -> tuple[str, str, bool, bool]:
    encodings = (
        (b"\xff\xfe\x00\x00", "utf-32", "utf-32"),
        (b"\x00\x00\xfe\xff", "utf-32", "utf-32"),
        (b"\xff\xfe", "utf-16", "utf-16"),
        (b"\xfe\xff", "utf-16", "utf-16"),
        (codecs.BOM_UTF8, "utf-8-sig", "utf-8-sig"),
    )
    encoding = "utf-8"
    decoder = "utf-8"
    for bom, display_encoding, actual_encoding in encodings:
        if data.startswith(bom):
            encoding = display_encoding
            decoder = actual_encoding
            break
    try:
        text = data.decode(decoder, errors="strict")
        text_decode_valid = True
    except UnicodeDecodeError:
        text = data.decode(decoder, errors="replace")
        text_decode_valid = False
    try:
        data.decode("utf-8", errors="strict")
        utf8_decode_valid = True
    except UnicodeDecodeError:
        utf8_decode_valid = False
    return text, encoding, text_decode_valid, utf8_decode_valid


def load_claim_reviews(root: Path, paths: list[Path] | tuple[Path, ...]) -> list[dict[str, Any]]:
    reviews: list[dict[str, Any]] = []
    for input_path in paths:
        path = Path(input_path)
        if not path.is_absolute():
            path = root / path
        try:
            record = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_json_object)
        except (OSError, UnicodeError, json.JSONDecodeError) as error:
            raise ValueError(f"could not load claim review {path}: {error}") from error
        if not isinstance(record, dict) or record.get("schema_version") != 1:
            raise ValueError(f"invalid claim review {path}")
        reviewer = record.get("reviewer")
        files = record.get("files")
        if not isinstance(reviewer, str) or not reviewer or not isinstance(files, list):
            raise ValueError(f"invalid claim review {path}")
        for row in files:
            if not isinstance(row, dict) or not isinstance(row.get("path"), str):
                raise ValueError(f"invalid claim review file row in {path}")
            copied = dict(row)
            copied["reviewer"] = reviewer
            copied["review_file"] = str(path)
            reviews.append(copied)
    return reviews


def _line_range(item: dict[str, Any], line_count: int, field_name: str) -> tuple[int, int]:
    first = item.get("line")
    last = item.get("end_line", first)
    if (not isinstance(first, int) or isinstance(first, bool) or not isinstance(last, int)
            or isinstance(last, bool) or first < 1 or last < first or last > line_count):
        raise ValueError(f"invalid {field_name} line range")
    return first, last


def _reviewed_range_text(lines: list[str], first: int, last: int) -> str:
    return "\n".join(lines[first - 1:last]).strip()


def _validate_file_review(review: dict[str, Any], lines: list[str], source_hash: str) -> tuple[list[dict[str, Any]], list[dict[str, Any]], set[int]]:
    if review.get("source_sha256") != source_hash:
        raise ValueError(f"stale claim review source hash for {review.get('path')}")
    declared = review.get("review_status")
    if declared not in {"partial", "complete"}:
        raise ValueError(f"invalid claim review status for {review.get('path')}")
    claims = review.get("claims", [])
    non_claims = review.get("non_claims", [])
    if not isinstance(claims, list) or not isinstance(non_claims, list):
        raise ValueError(f"invalid claim review ranges for {review.get('path')}")
    claim_ranges: list[tuple[int, int]] = []
    reviewed_lines: set[int] = set()
    seen_claims: set[tuple[Any, ...]] = set()
    for claim in claims:
        if not isinstance(claim, dict):
            raise ValueError("claim entries must be objects")
        category = claim.get("category")
        if category not in {"mechanically_enforceable", "judgment", "restates_code"}:
            raise ValueError(f"invalid claim category: {category!r}")
        for key in ("claim", "source_excerpt", "recommendation"):
            if not isinstance(claim.get(key), str):
                raise ValueError(f"claim {key} must be a string")
        evidence = claim.get("evidence")
        if not isinstance(evidence, list) or not all(isinstance(item, str) for item in evidence):
            raise ValueError("claim evidence must be a string list")
        first, last = _line_range(claim, len(lines), "claim")
        expected_excerpt = _reviewed_range_text(lines, first, last)
        if claim["source_excerpt"] != expected_excerpt:
            raise ValueError("claim source excerpt does not match reviewed lines")
        identity = (first, last, claim["claim"], claim["source_excerpt"], category)
        if identity in seen_claims:
            raise ValueError("duplicate claim")
        seen_claims.add(identity)
        for line_number in range(first, last + 1):
            if line_number in reviewed_lines:
                raise ValueError("overlapping claim coverage")
            reviewed_lines.add(line_number)
        claim_ranges.append((first, last))
    non_claim_ranges: list[tuple[int, int]] = []
    for item in non_claims:
        if not isinstance(item, dict) or not isinstance(item.get("reason"), str) or not item["reason"]:
            raise ValueError("non-claim entries need a reason")
        first, last = _line_range(item, len(lines), "non-claim")
        for line_number in range(first, last + 1):
            if line_number in reviewed_lines:
                raise ValueError("overlapping claim and non-claim coverage")
            reviewed_lines.add(line_number)
        non_claim_ranges.append((first, last))
    return claims, non_claims, reviewed_lines


def semantic_claim_inventory(
    root: Path, inventory_result: dict[str, Any], review_paths: list[Path] | tuple[Path, ...]
) -> dict[str, Any]:
    root = root.resolve()
    rows = inventory_result.get("prose_or_template_files", [])
    snapshots: dict[str, tuple[bytes, str, str, bool, bool]] = {}
    files: list[dict[str, Any]] = []
    for metadata in rows:
        name = metadata.get("path")
        if not isinstance(name, str):
            raise ValueError("inventory row has no source path")
        data = checked_path(root, name).read_bytes()
        source_hash = hashlib.sha256(data).hexdigest()
        if inventory_result.get("inventory_scope") == "working-tree" and metadata.get("sha256") != source_hash:
            raise ValueError(f"source changed during inventory: {name}")
        text, encoding, text_valid, utf8_valid = _decode_source_text(data)
        lines = text.splitlines()
        source_kind = metadata.get("class")
        structured = source_kind == "template_or_config" or PurePosixPath(name).suffix.lower() in TEMPLATE_SUFFIXES
        review_units = [] if structured or not text_valid else [
            {"line": index, "text": line, "text_sha256": hashlib.sha256(line.encode("utf-8")).hexdigest()}
            for index, line in enumerate(lines, 1) if line.strip()
        ]
        snapshots[name] = (data, text, encoding, text_valid, utf8_valid)
        files.append({
            "path": name,
            "source_sha256": source_hash,
            "bytes": len(data),
            "source_kind": "template_or_config" if structured else source_kind,
            "review_unit_scope": "requires_symbol_or_field_review" if structured else "line_level",
            "review_units": review_units,
            "text_encoding": encoding,
            "text_decode_valid": text_valid,
            "utf8_decode_valid": utf8_valid,
            "declared_review_status": None,
            "review_status": "unreviewed",
            "coverage_status": "unreviewed",
            "claims": [],
            "non_claims": [],
            "review_scope": None,
            "source_role": None,
            "role_evidence": [],
            "review_provenance": None,
        })
    if isinstance(inventory_result, dict):
        expected_hashes = {row["path"]: row["source_sha256"] for row in files}
    else:
        expected_hashes = {}
    reviews = load_claim_reviews(root, review_paths)
    indexed = {row["path"]: row for row in files}
    seen_review_paths: set[str] = set()
    counts = {"mechanically_enforceable": 0, "judgment": 0, "restates_code": 0}
    for review in reviews:
        name = review["path"]
        if name in seen_review_paths:
            raise ValueError(f"duplicate file review: {name}")
        seen_review_paths.add(name)
        if name not in indexed:
            raise ValueError(f"claim review path is outside source inventory: {name}")
        row = indexed[name]
        _, text, _, text_valid, _ = snapshots[name]
        if not text_valid:
            raise ValueError(f"source text cannot be decoded: {name}")
        lines = text.splitlines()
        claims, non_claims, covered = _validate_file_review(review, lines, row["source_sha256"])
        row["declared_review_status"] = review["review_status"]
        row["claims"] = claims
        row["non_claims"] = non_claims
        row["review_scope"] = review.get("review_scope")
        row["source_role"] = review.get("source_role")
        row["role_evidence"] = review.get("role_evidence", [])
        row["review_provenance"] = review.get("review_provenance")
        for claim in claims:
            counts[claim["category"]] += 1
        nonempty_lines = {index for index, line in enumerate(lines, 1) if line.strip()}
        if not nonempty_lines and review["review_status"] == "complete":
            row["review_status"] = "complete"
            row["coverage_status"] = "complete_empty"
        elif review["review_status"] == "complete" and nonempty_lines <= covered:
            row["review_status"] = "complete"
            row["coverage_status"] = "complete"
            row["unclassified_lines"] = []
        elif review["review_status"] == "complete":
            row["review_status"] = "incomplete_coverage"
            row["coverage_status"] = "incomplete"
            row["unclassified_lines"] = sorted(nonempty_lines - covered)
        else:
            row["review_status"] = "partial"
            row["coverage_status"] = "partial"
    for name, (original, _, _, _, _) in snapshots.items():
        if checked_path(root, name).read_bytes() != original:
            raise ValueError(f"source changed during inventory: {name}")
    summary = {
        "file_count": len(files),
        "claim_count": sum(len(row["claims"]) for row in files),
        "claims_by_category": counts,
        "unreviewed_file_count": sum(row["review_status"] == "unreviewed" for row in files),
        "partial_file_count": sum(row["review_status"] == "partial" for row in files),
        "complete_file_count": sum(row["coverage_status"] in {"complete", "complete_empty"} for row in files),
        "incomplete_coverage_file_count": sum(row["review_status"] == "incomplete_coverage" for row in files),
        "empty_reviewed_file_count": sum(row["coverage_status"] == "complete_empty" for row in files),
        "semantic_review_complete": bool(files) and all(row["coverage_status"] in {"complete", "complete_empty"} for row in files),
    }
    return {"schema_version": 1, "files": files, "summary": summary}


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


def inventory(
    root: Path,
    tracked: set[str] | None = None,
    scope: str = "publication",
    include_archives: bool = False,
) -> dict[str, Any]:
    root = root.resolve()
    manifest = load_manifest(root)
    tracked = tracked if tracked is not None else tracked_files(root, None)
    if scope not in {"publication", "working-tree", "repository"}:
        raise ValueError(f"unknown inventory scope: {scope}")
    if scope == "publication":
        verify_boundary(root, tracked, manifest)
    payload = publication_payload(root) if scope == "publication" else None
    if scope == "working-tree":
        local, skipped = local_agent_files(root)
    elif scope == "repository":
        local, skipped = _repository_files(root, include_archives)
    else:
        local, skipped = set(), []
    expected = set(manifest) | {MANIFEST}
    rows = []
    for name in sorted(tracked | local):
        kind = classify(name)
        if kind is None:
            continue
        raw = checked_path(root, name).read_bytes()
        data = payload[name] if payload is not None and name in payload else raw
        digest = hashlib.sha256(data).hexdigest()
        audience, exposure = audience_and_exposure(name)
        structured = kind[0] == "template_or_config"
        rows.append({"path": name, "bytes": len(raw), "sha256": digest,
                     "class": kind[0], "basis": kind[1], "tracked": name in tracked,
                     "publication_member": name in manifest,
                     "manifest_hash_matches": (hashlib.sha256(data).hexdigest() == manifest[name] if name in manifest else None),
                     "agent_facing": local_agent_file(name),
                     "audience": audience,
                     "exposure_mode": exposure,
                     "runtime_exposure_observed": False,
                     "agent_facing_candidate": local_agent_file(name) or name.startswith(RUST_PROMPT_ROOTS),
                     "claim_review": claim_review(data, kind[0], name),
                     "semantic_review_status": "unreviewed" if structured else None})
    prompt_sources = [] if scope == "publication" else inventory_embedded_agent_prompt_sources(
        root, tracked | local, manifest, include_untracked=scope == "working-tree"
    )
    return {"schema_version": 1, "manifest_file_count": len(manifest),
            "tracked_file_count": len(tracked), "inventory_scope": scope,
            "publication_hashes_verified": scope == "publication",
            "tracked_boundary_matches_manifest": tracked == expected,
            "tracked_files_outside_manifest": sorted(tracked - expected),
            "manifest_files_not_tracked": sorted(expected - tracked),
            "local_only_file_count": sum(not row["tracked"] for row in rows),
            "agent_facing_file_count": sum(row["agent_facing"] for row in rows),
            "runtime_exposure_evidence": "not collected; registry/file discovery indicates potential sources only",
            "external_inputs_not_scanned": EXTERNAL_INPUTS_NOT_SCANNED,
            "embedded_agent_prompt_sources": prompt_sources,
            "embedded_prompt_discovery": EMBEDDED_PROMPT_DISCOVERY,
            "claim_classification": "heuristic draft; labels do not establish truth, correctness, or completeness",
            "discovery_evidence": "file discovery only; does not prove prompt exposure or semantic correctness",
            "local_scan_boundary": "repository root only; selected docs/instruction/prompt files including docs/target and generated-name docs subdirectories; .codeness limited to CLAUDE.md and agents/commands/rules/skills and .agents to runtime/skills/state including state/current.json; no parent/user-home scan, Rust parsing, or linked-directory traversal",
            "excluded_directory_names": sorted(EXCLUDED_DIRECTORIES), "skipped_linked_paths": skipped,
            "prose_or_template_files": rows}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--tracked-list", type=Path)
    parser.add_argument("--scope", choices=("publication", "working-tree", "repository"), default="publication")
    parser.add_argument("--include-archives", action="store_true")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    result = inventory(
        args.root,
        tracked_files(args.root, args.tracked_list) if args.tracked_list else None,
        args.scope,
        include_archives=args.include_archives,
    )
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
