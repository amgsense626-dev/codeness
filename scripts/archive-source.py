#!/usr/bin/env python3
"""Create and verify a deterministic ZIP for an exported CodeNess source tree."""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import stat
import zipfile
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Any


MANIFEST_NAME = "SOURCE-MANIFEST.json"
ARCHIVE_ROOT = "codeness-source"


class ArchiveError(ValueError):
    """Raised when an export contains an unreviewed, changed, or linked file."""


def production_members_from_exporter(text: str) -> frozenset[str]:
    """Read only the exporter's fixed declarations; never import/evaluate code."""
    required = {"ROOT_INPUTS", "PUBLISHED_SCRIPTS", "ASSETS", "RUNTIME_RS", "PUBLICATION_INPUTS"}
    declarations = {}
    try:
        tree = ast.parse(text)
        for statement in tree.body:
            if not isinstance(statement, ast.Assign):
                continue
            for target in statement.targets:
                if isinstance(target, ast.Name) and target.id in required:
                    if target.id in declarations or len(statement.targets) != 1:
                        raise ValueError("policy declaration must be unique with one simple target")
                    declarations[target.id] = statement.value
        if set(declarations) != required:
            raise ValueError("missing policy declaration")

        # The policy names and builtin constructor may only be bound by the
        # five reviewed module-level assignments below. Walk every scope and
        # binding form so augmented/annotated/tuple/conditional assignments,
        # deletes, imports, arguments, comprehensions, patterns, and other
        # shadowing cannot silently change what the exporter would publish.
        allowed_targets = {
            target
            for statement in tree.body
            if isinstance(statement, ast.Assign)
            for target in statement.targets
            if isinstance(target, ast.Name) and target.id in required
        }
        forbidden = required | {"frozenset"}
        bindings = []
        for node in ast.walk(tree):
            if isinstance(node, ast.Name) and isinstance(node.ctx, (ast.Store, ast.Del)):
                bindings.append((node.id, node))
            elif isinstance(node, ast.arg):
                bindings.append((node.arg, node))
            elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                bindings.append((node.name, node))
            elif isinstance(node, ast.alias):
                bindings.append((node.asname or node.name.split(".", 1)[0], node))
            elif isinstance(node, ast.ExceptHandler) and node.name:
                bindings.append((node.name, node))
            elif isinstance(node, (ast.Global, ast.Nonlocal)):
                bindings.extend((name, node) for name in node.names)
            elif isinstance(node, ast.MatchAs) and node.name:
                bindings.append((node.name, node))
            elif isinstance(node, ast.MatchStar) and node.name:
                bindings.append((node.name, node))
            elif isinstance(node, ast.MatchMapping) and node.rest:
                bindings.append((node.rest, node))
            elif isinstance(node, (ast.TypeVar, ast.ParamSpec, ast.TypeVarTuple)):
                bindings.append((node.name, node))
        for name, binding in bindings:
            if name in forbidden and binding not in allowed_targets:
                raise ValueError(f"unsupported binding of policy name: {name}")

        # frozenset must be the builtin constructor at each declaration site,
        # not a similarly named call or another expression with side effects.
        for name, expression in declarations.items():
            if not (isinstance(expression, ast.Call) and isinstance(expression.func, ast.Name)
                    and expression.func.id == "frozenset" and len(expression.args) == 1
                    and not expression.keywords):
                raise ValueError("policy must use the builtin frozenset constructor")
        allowed = set()
        for name, expression in declarations.items():
            value = expression.args[0]
            if name == "RUNTIME_RS":
                if not (isinstance(value, ast.Call) and isinstance(value.func, ast.Attribute)
                        and value.func.attr == "split" and not value.args and not value.keywords
                        and isinstance(value.func.value, ast.Constant)
                        and isinstance(value.func.value.value, str)):
                    raise ValueError("runtime policy must split a literal string")
                members = value.func.value.value.split()
            elif name == "ASSETS":
                if not isinstance(value, ast.GeneratorExp) or len(value.generators) != 1:
                    raise ValueError("asset policy must use the reviewed literal generator")
                generator = value.generators[0]
                if not (isinstance(generator.target, ast.Name) and not generator.ifs and not generator.is_async
                        and isinstance(generator.iter, ast.Tuple)
                        and isinstance(value.elt, ast.BinOp) and isinstance(value.elt.op, ast.Add)
                        and isinstance(value.elt.left, ast.Constant) and value.elt.left.value == "rust/prompts/"
                        and isinstance(value.elt.right, ast.Name) and value.elt.right.id == generator.target.id):
                    raise ValueError("changed asset policy expression")
                filenames = ast.literal_eval(generator.iter)
                if not all(isinstance(item, str) for item in filenames):
                    raise ValueError("asset filenames must be literal strings")
                members = ["rust/prompts/" + item for item in filenames]
            else:
                if not isinstance(value, ast.Set):
                    raise ValueError("policy members must be a literal set")
                members = ast.literal_eval(value)
            if not members or not all(isinstance(item, str) and item for item in members):
                raise ValueError("policy members must be nonempty strings")
            allowed.update(members)
        return frozenset(allowed)
    except (SyntaxError, ValueError, TypeError) as error:
        raise ArchiveError(f"unsupported exporter production policy: {error}") from error


def load_production_members() -> frozenset[str]:
    # Trust the reviewed tool installed beside this archiver, not source/export
    # inputs or sys.path. AST parsing cannot execute that tool's Python code.
    exporter = Path(__file__).with_name("export-source.py")
    reject_links(exporter)
    try:
        text = exporter.read_text(encoding="utf-8")
    except (OSError, UnicodeError) as error:
        raise ArchiveError(f"cannot read sibling exporter policy: {error}") from error
    return production_members_from_exporter(text)


def validate_production_members(names: set[str], allowed: frozenset[str]) -> None:
    """Pure membership check; subsets remain valid for synthetic/minimal exports."""
    if set(names) - allowed:
        raise ArchiveError("source manifest contains a non-production source member")


def reject_stream_paths(path: Path) -> None:
    """Reject stream colons, allowing only a Windows local-drive designator."""
    windows = PureWindowsPath(path)
    drive = windows.drive
    if drive.startswith(("\\\\?\\", "\\\\.\\")):
        drive = drive[4:]
    local_drive = (len(drive) == 2 and drive[0] in "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
                   and drive[1] == ":")
    # UNC server/share names are part of the anchor, so check that too unless
    # it is a recognized local drive (including its extended/device spelling).
    parts = windows.parts[1:] if local_drive else windows.parts
    if any(":" in part for part in parts):
        raise ArchiveError(f"Windows alternate-data-stream paths are not allowed: {path}")


def reject_links(path: Path) -> None:
    for entry in (path, *path.parents):
        try:
            info = entry.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(info.st_mode) or (
            getattr(info, "st_file_attributes", 0)
            & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400)
        ):
            raise ArchiveError(f"symlink/reparse-point paths are not allowed: {entry}")


def _unique_json_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON object key")
        result[key] = value
    return result


def strict_json_loads(value: str | bytes) -> Any:
    """Parse JSON while rejecting duplicate keys in every object."""
    return json.loads(value, object_pairs_hook=_unique_json_object)


def read_manifest(source: Path) -> tuple[dict[str, str], bytes]:
    manifest_path = source / MANIFEST_NAME
    reject_links(manifest_path)
    try:
        raw = manifest_path.read_bytes()
        record = strict_json_loads(raw)
    except (OSError, UnicodeDecodeError, ValueError) as error:
        raise ArchiveError(f"cannot read source manifest: {error}") from error
    if not isinstance(record, dict) or record.get("schema_version") != 1:
        raise ArchiveError("unsupported source manifest")
    files = record.get("files")
    if not isinstance(files, dict) or not files:
        raise ArchiveError("source manifest has no file hashes")
    normalized: dict[str, str] = {}
    for name, digest in files.items():
        if not isinstance(name, str) or not isinstance(digest, str) or len(digest) != 64:
            raise ArchiveError("source manifest contains an invalid entry")
        relative = PurePosixPath(name)
        if relative.is_absolute() or not relative.parts or "\\" in name or ":" in name or any(part in {"", ".", ".."} for part in relative.parts):
            raise ArchiveError("source manifest contains an unsafe path")
        if name != relative.as_posix() or name in normalized or name == MANIFEST_NAME:
            raise ArchiveError("source manifest contains a duplicate or non-normalized path")
        try:
            int(digest, 16)
        except ValueError as error:
            raise ArchiveError("source manifest contains an invalid SHA-256") from error
        normalized[name] = digest.lower()
    return normalized, raw


def source_files(source: Path) -> dict[str, Path]:
    found: dict[str, Path] = {}
    for path in source.rglob("*"):
        reject_links(path)
        if path.is_file():
            name = path.relative_to(source).as_posix()
            found[name] = path
    return found


def validate_file_set(actual: set[str], expected: set[str], description: str) -> None:
    if actual == expected:
        return
    missing = sorted(expected - actual)
    extra = sorted(actual - expected)
    raise ArchiveError(
        f"{description} (missing={len(missing)}, extra={len(extra)}) "
        f"missing paths={missing[:10]!r}, extra paths={extra[:10]!r}"
    )


def verified_payload(source: Path) -> dict[str, bytes]:
    reject_stream_paths(source)
    source = source.absolute()
    reject_links(source)
    source = source.resolve()
    if not source.is_dir():
        raise ArchiveError("source export is not a directory")
    hashes, manifest = read_manifest(source)
    allowed = load_production_members()
    validate_production_members(set(hashes), allowed)
    validate_file_set(set(hashes), set(allowed), "source manifest differs from production policy")
    actual = source_files(source)
    expected_names = set(hashes) | {MANIFEST_NAME}
    validate_file_set(set(actual), expected_names, "source export file set differs from the manifest")
    payload: dict[str, bytes] = {}
    for name, digest in hashes.items():
        data = actual[name].read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ArchiveError(f"source hash mismatch: {name}")
        payload[name] = data
    payload[MANIFEST_NAME] = manifest
    return payload


def archive_source(source: Path, destination: Path) -> dict[str, Any]:
    reject_stream_paths(source)
    reject_stream_paths(destination)
    source = source.absolute()
    destination = destination.absolute()
    reject_links(source)
    reject_links(destination)
    source = source.resolve()
    payload = verified_payload(source)
    if destination.resolve().is_relative_to(source) or source.is_relative_to(destination.resolve()):
        raise ArchiveError("archive and source tree must not overlap")
    if destination.exists():
        raise ArchiveError("archive destination already exists; archives are never overwritten")
    if destination.suffix.lower() != ".zip":
        raise ArchiveError("archive destination must end in .zip")
    destination.parent.mkdir(parents=True, exist_ok=True)
    created = False
    try:
        with zipfile.ZipFile(destination, "x", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
            created = True
            for name, data in sorted(payload.items()):
                entry = zipfile.ZipInfo(f"{ARCHIVE_ROOT}/{name}", date_time=(1980, 1, 1, 0, 0, 0))
                entry.compress_type = zipfile.ZIP_DEFLATED
                entry.external_attr = 0o100644 << 16
                archive.writestr(entry, data)
        with zipfile.ZipFile(destination, "r") as archive:
            expected = {f"{ARCHIVE_ROOT}/{name}" for name in payload}
            if set(archive.namelist()) != expected:
                raise ArchiveError("created source ZIP has unexpected entries")
            for name, expected_bytes in payload.items():
                if archive.read(f"{ARCHIVE_ROOT}/{name}") != expected_bytes:
                    raise ArchiveError(f"created source ZIP failed readback: {name}")
    except Exception:
        if created:
            destination.unlink(missing_ok=True)
        raise
    return {
        "archive": str(destination),
        "files": len(payload),
        "sha256": hashlib.sha256(destination.read_bytes()).hexdigest(),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(archive_source(args.source, args.destination), sort_keys=True))
    except (ArchiveError, OSError, ValueError, zipfile.BadZipFile) as error:
        parser.exit(1, f"archive-source: {error}\n")


if __name__ == "__main__":
    main()
