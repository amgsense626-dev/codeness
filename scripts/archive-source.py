#!/usr/bin/env python3
"""Create and verify a deterministic ZIP for an exported CodeNess source tree."""

from __future__ import annotations

import argparse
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


def read_manifest(source: Path) -> tuple[dict[str, str], bytes]:
    manifest_path = source / MANIFEST_NAME
    reject_links(manifest_path)
    try:
        raw = manifest_path.read_bytes()
        record: Any = json.loads(raw)
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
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


def verified_payload(source: Path) -> dict[str, bytes]:
    reject_stream_paths(source)
    source = source.absolute()
    reject_links(source)
    source = source.resolve()
    if not source.is_dir():
        raise ArchiveError("source export is not a directory")
    hashes, manifest = read_manifest(source)
    actual = source_files(source)
    expected_names = set(hashes) | {MANIFEST_NAME}
    if set(actual) != expected_names:
        missing = expected_names - set(actual)
        extra = set(actual) - expected_names
        raise ArchiveError(f"source export file set differs from the manifest (missing={len(missing)}, extra={len(extra)})")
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
