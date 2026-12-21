"""Independent source-bound review; run only after a candidate is sealed.

    python tests/test_disk_prune_review.py --script PATH_TO_SEALED_DISK_PS1 -v

CODENESS_DISK_REVIEW_SCRIPT (or CODENESS_DISK_SCRIPT) also selects the script;
the default is scripts/disk.ps1. No shared storage is pruned. Native probes use
exclusive UUID fixtures under E:\\claudex\\test\\tmp\\opencode only.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass, replace
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import unittest
import uuid


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = Path(os.environ.get("CODENESS_DISK_REVIEW_SCRIPT",
                            os.environ.get("CODENESS_DISK_SCRIPT", ROOT / "scripts/disk.ps1"))).resolve()
FIXTURES = Path(r"E:\claudex\test\tmp\opencode")
POWERSHELL = shutil.which("powershell.exe")
OWNER = ".codeness-scratch.json"
ACTIVE = ".codeness-active"
PREFIX = "PRUNE_REVIEW_RESULT:"

# Parse the WHOLE selected file. The native run uses those exact source bytes
# (hash checked), inserting a callback AFTER each real scratch Dispose() using
# AST offsets; the late-writer case also inserts one before scratch acquisition.
# No pruning branch, timestamp check or filesystem operation is replaced.
# Get-Process alone is isolated from ambient compiler activity.
PROBE = r"""
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$source = [IO.File]::ReadAllText($env:PRUNE_REVIEW_SCRIPT)
$sha = [Security.Cryptography.SHA256]::Create()
try { $digest = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($env:PRUNE_REVIEW_SCRIPT))).Replace('-', '').ToLowerInvariant() }
finally { $sha.Dispose() }
if ($env:PRUNE_REVIEW_SHA -and $digest -cne $env:PRUNE_REVIEW_SHA) { throw 'Selected script changed after preflight.' }
$tokens = $null
$errors = $null
$ast = [Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw ($errors | Out-String) }
$branches = @($ast.FindAll({ param($node)
    $node -is [Management.Automation.Language.IfStatementAst] -and
    $node.Clauses[0].Item1.Extent.Text -ceq '$Prune'
}, $true))
if ($branches.Count -ne 1) { throw 'Expected exactly one Prune branch.' }
function Test-InFinally($Node) {
    $cursor = $Node.Parent
    while ($null -ne $cursor) {
        if ($cursor -is [Management.Automation.Language.TryStatementAst] -and $null -ne $cursor.Finally -and
            $Node.Extent.StartOffset -ge $cursor.Finally.Extent.StartOffset -and
            $Node.Extent.EndOffset -le $cursor.Finally.Extent.EndOffset) { return $true }
        $cursor = $cursor.Parent
    }
    return $false
}
$events = [Collections.Generic.List[object]]::new()
$commands = [Collections.Generic.List[string]]::new()
$members = [Collections.Generic.List[string]]::new()
$releases = [Collections.Generic.List[object]]::new()
foreach ($node in $branches[0].FindAll({ param($node) $true }, $true)) {
    $kind = $null
    if ($node -is [Management.Automation.Language.CommandAst]) {
        $commands.Add($node.GetCommandName())
        if ($node.GetCommandName() -eq 'Remove-Item') {
            $kind = 'delete-unknown'
            if ($node.CommandElements.Count -ge 3 -and $node.CommandElements[1].Extent.Text -eq '-LiteralPath') {
                $kind = switch -Exact ($node.CommandElements[2].Extent.Text) {
                    '$validatedChild' { 'delete-payload' }
                    '$activePath' { 'delete-active' }
                    '$marker' { 'delete-owner' }
                    '$candidate' { 'delete-root' }
                    default { 'delete-unknown' }
                }
            }
        }
    }
    if ($node -is [Management.Automation.Language.InvokeMemberExpressionAst]) {
        $members.Add($node.Member.Value)
        if ($node.Expression.Extent.Text -eq '$scratchLease' -and $node.Member.Value -eq 'Dispose') {
            $kind = if (Test-InFinally $node) { 'release-finally' } else { 'release-early' }
            $releases.Add($node)
        }
    }
    if ($node -is [Management.Automation.Language.AssignmentStatementAst] -and $node.Left.Extent.Text -eq '$scratchLease') {
        $opens = @($node.Right.FindAll({ param($child)
            $child -is [Management.Automation.Language.InvokeMemberExpressionAst] -and
            $child.Expression.Extent.Text -eq '[IO.File]' -and $child.Member.Value -eq 'Open'
        }, $true))
        if ($opens.Count -eq 1) {
            $arguments = @($opens[0].Arguments | ForEach-Object { $_.Extent.Text })
            if (($arguments -join '|') -cne '$activePath|[IO.FileMode]::OpenOrCreate|[IO.FileAccess]::ReadWrite|[IO.FileShare]::None') {
                throw 'Unrecognized scratch lease acquisition.'
            }
            $kind = 'acquire'
        }
    }
    if ($node -is [Management.Automation.Language.IfStatementAst] -and
        $node.Clauses[0].Item1.Extent.Text -ceq '$rootChanged -or ($newest -and $newest -ge $cutoff)') {
        $kind = 'recheck'
    }
    if ($kind) {
        $events.Add(@{kind=$kind; start=$node.Extent.StartOffset; end=$node.Extent.EndOffset; text=$node.Extent.Text})
    }
}
$ordered = @($events | Sort-Object { $_.start })
if ($env:PRUNE_REVIEW_MODE -eq 'parse') {
    'PRUNE_REVIEW_RESULT:' + (@{sha256=$digest; events=$ordered; commands=@($commands.ToArray()); members=@($members.ToArray())} | ConvertTo-Json -Depth 6 -Compress)
    return
}
if ($env:PRUNE_REVIEW_MODE -notin @('writer-held', 'writer-finished', 'writer-before-acquire')) { throw 'Unsupported review operation.' }
$fixture = [IO.Path]::GetFullPath($env:PRUNE_REVIEW_ROOT).TrimEnd('\', '/')
if ([IO.Path]::GetDirectoryName($fixture) -cne 'E:\claudex\test\tmp\opencode' -or
    [IO.Path]::GetFileName($fixture) -notmatch '^prune-review-[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' -or
    -not [IO.Directory]::Exists($fixture)) { throw 'Not an exclusive review fixture.' }
$global:reviewScratch = Join-Path $fixture 'tmp\expired'
$global:reviewActive = Join-Path $global:reviewScratch '.codeness-active'
$global:reviewStorageLock = Join-Path $fixture 'workspace-control\storage.lock'
$global:reviewWriter = $null
$global:reviewCallbacks = 0
$global:reviewWriterWrote = $false
$global:reviewDeletions = [Collections.Generic.List[object]]::new()
function global:cargo { throw 'Cargo is forbidden in prune review.' }
function global:Get-Process { }
function Get-ReviewLeaseState([string]$Path) {
    if (-not [IO.File]::Exists($Path)) { return 'missing' }
    $handle = $null
    try {
        $handle = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::ReadWrite)
        return 'free'
    } catch {
        $cause = $_.Exception
        while ($cause.InnerException) { $cause = $cause.InnerException }
        if (($cause.HResult -band 65535) -notin @(32, 33)) { throw }
        return 'held'
    } finally { if ($null -ne $handle) { $handle.Dispose() } }
}
function global:Invoke-ReviewWrite {
    # Open, not OpenOrCreate: a missing/replaced protocol marker is not repaired.
    $global:reviewWriter = [IO.File]::Open($global:reviewActive, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    $record = [IO.File]::ReadAllText((Join-Path $global:reviewScratch '.codeness-scratch.json')) | ConvertFrom-Json
    if ($record.owner -cne 'codeness' -or $record.disposable -isnot [bool] -or -not $record.disposable) {
        throw 'New writer could not confirm ownership under its lease.'
    }
    [IO.File]::WriteAllText((Join-Path $global:reviewScratch 'writer-new.bin'), 'new writer payload')
    $global:reviewWriterWrote = $true
    if ($env:PRUNE_REVIEW_MODE -ne 'writer-held') {
        $global:reviewWriter.Dispose()
        $global:reviewWriter = $null
    }
}
function global:Invoke-ReviewTakeover {
    $global:reviewCallbacks++
    if ($global:reviewCallbacks -ne 1) { throw 'Unexpected second scratch release.' }
    if ((Get-ReviewLeaseState $global:reviewActive) -ne 'free') { throw 'Hook was not after actual lease release.' }
    if ($env:PRUNE_REVIEW_MODE -ne 'writer-before-acquire') { Invoke-ReviewWrite }
}
function global:Invoke-ReviewBeforeAcquire {
    if ($global:reviewCallbacks -ne 0 -or $global:reviewWriterWrote) { throw 'Unexpected acquisition hook.' }
    if ((Get-ReviewLeaseState $global:reviewStorageLock) -ne 'held' -or
        (Get-ReviewLeaseState $global:reviewActive) -ne 'free') { throw 'Unexpected leases before scratch acquisition.' }
    Invoke-ReviewWrite
}
function global:Remove-Item {
    [CmdletBinding()]
    param([string]$LiteralPath, [switch]$Recurse, [switch]$Force)
    $absolute = [IO.Path]::GetFullPath($LiteralPath)
    $global:reviewDeletions.Add(@{
        path=$absolute; afterRelease=($global:reviewCallbacks -gt 0)
        scratch=(Get-ReviewLeaseState $global:reviewActive); storage=(Get-ReviewLeaseState $global:reviewStorageLock)
    })
    if ($absolute -ine $global:reviewScratch -and
        -not $absolute.StartsWith($global:reviewScratch + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw "Deletion outside the exclusive expired scratch fixture is forbidden: $absolute"
    }
    Microsoft.PowerShell.Management\Remove-Item @PSBoundParameters
}
# Descending offsets leave all original AST positions valid. This is an
# observation/scheduling hook, not an alternate cleanup implementation.
foreach ($release in $releases | Sort-Object { $_.Extent.EndOffset } -Descending) {
    $source = $source.Insert($release.Extent.EndOffset, '; Invoke-ReviewTakeover')
}
if ($env:PRUNE_REVIEW_MODE -eq 'writer-before-acquire') {
    $acquisitions = @($ordered | Where-Object { $_.kind -eq 'acquire' })
    if ($acquisitions.Count -ne 1) { throw 'Expected one acquisition hook.' }
    $source = $source.Insert($acquisitions[0].start, 'Invoke-ReviewBeforeAcquire; ')
}
$success = $false
$message = $null
$messages = @()
$writerAtReturn = $null
try {
    $entry = [scriptblock]::Create($source)
    $messages = @(& $entry -StorageRoot $fixture -Prune -RetentionDays 7 -MinFreeGB 1 -Confirm:$false 3>&1 | ForEach-Object { "$_" })
    $writerAtReturn = Get-ReviewLeaseState $global:reviewActive
    $success = $true
} catch { $message = $_.Exception.Message }
finally { if ($null -ne $global:reviewWriter) { $global:reviewWriter.Dispose(); $global:reviewWriter = $null } }
'PRUNE_REVIEW_RESULT:' + (@{
    sha256=$digest; mode=$env:PRUNE_REVIEW_MODE; success=$success; message=$message; messages=@($messages)
    callbacks=$global:reviewCallbacks; writerWrote=$global:reviewWriterWrote; writerAtReturn=$writerAtReturn
    deletions=@($global:reviewDeletions.ToArray()); storageAfter=(Get-ReviewLeaseState $global:reviewStorageLock)
    scratchAfter=(Get-ReviewLeaseState $global:reviewActive)
} | ConvertTo-Json -Depth 6 -Compress)
"""


@dataclass(frozen=True)
class State:
    prune: int = 0
    writer: int = 0
    holder: str = ""
    released: bool = False
    recent: bool = False
    root: bool = True
    active: bool = True
    owner: bool = True
    payload: bool = True


def interleavings(events: list[str]) -> tuple[int, int, tuple[str, ...] | None]:
    """Bounded source-event model, not a native concurrency/filesystem proof.

    One expired owned shell, one pruner, one cooperative writer. Operations are
    atomic; the writer may wait for its marker lease. A completed write is seen
    by the source's under-lease timestamp recheck. Sharing/empty-root failures
    abort pruning. No crashes, hostile writers, clock skew or reparse swaps.
    """
    allowed = {"acquire", "recheck", "delete-payload", "release-finally", "release-early",
               "delete-active", "delete-owner", "delete-root"}
    if set(events) - allowed or any(events.count(event) != 1 for event in
                                   ("acquire", "recheck", "delete-payload", "release-finally")):
        raise AssertionError(f"Unmodeled source protocol: {events}")
    pending = [(State(), ())]
    terminals = explored = 0
    violation = None
    while pending:
        state, trace = pending.pop()
        explored += 1
        if not (state.root and state.active and state.owner) and violation is None:
            violation = trace
        if state.prune == len(events) and state.writer == 4:
            terminals += 1
            continue
        if state.prune < len(events):
            event = events[state.prune]
            nxt = replace(state, prune=state.prune + 1)
            if event == "acquire":
                nxt = None if state.holder else replace(nxt, holder="prune")
            elif event == "recheck" and state.recent:
                nxt = replace(state, prune=len(events), holder="", released=True)
            elif event.startswith("release-"):
                nxt = replace(nxt, holder="" if state.holder == "prune" else state.holder, released=True)
            elif event.startswith("delete-"):
                if state.released and violation is None:
                    violation = (*trace, f"prune:{event}-after-release")
                if event == "delete-payload":
                    if state.holder != "prune":
                        raise AssertionError(f"Unleased payload deletion: {trace}")
                    nxt = replace(nxt, payload=False)
                elif event == "delete-active":
                    nxt = replace(state, prune=len(events)) if state.holder else replace(nxt, active=False)
                elif event == "delete-owner":
                    nxt = replace(nxt, owner=False)
                elif event == "delete-root":
                    nxt = (replace(state, prune=len(events)) if state.payload or state.active or state.owner
                           else replace(nxt, root=False))
            if nxt is not None:
                pending.append((nxt, (*trace, f"prune:{event}")))
        if state.writer < 4:
            event = ("acquire", "check-owner", "write", "release")[state.writer]
            nxt = replace(state, writer=state.writer + 1)
            if event == "acquire":
                nxt = None if state.holder else replace(nxt, holder="writer") if state.root and state.active else replace(state, writer=4)
            elif event == "check-owner" and not state.owner:
                nxt = replace(state, writer=4, holder="")
            elif event == "write":
                nxt = replace(nxt, recent=True, payload=True)
            elif event == "release":
                nxt = replace(nxt, holder="")
            if nxt is not None:
                pending.append((nxt, (*trace, f"writer:{event}")))
    return terminals, explored, violation


def tree_snapshot(path: Path) -> dict:
    return {str(item.relative_to(path)): (item.stat().st_ino, item.stat().st_mtime_ns,
                                         None if item.is_dir() else item.read_bytes())
            for item in (path, *sorted(path.rglob("*")))}


@unittest.skipUnless(os.name == "nt" and POWERSHELL and FIXTURES.is_dir(),
                     "Windows PowerShell and approved fixture directory required")
class DiskPruneReviewTests(unittest.TestCase):
    def setUp(self) -> None:
        self.storage = FIXTURES / f"prune-review-{uuid.uuid4()}"
        self.storage.mkdir()  # Exclusive creation; never adopt a preexisting tree.
        self.addCleanup(self.cleanup_fixture)

    def cleanup_fixture(self) -> None:
        self.assertEqual(self.storage.parent, FIXTURES)
        self.assertEqual(str(uuid.UUID(self.storage.name.removeprefix("prune-review-"))),
                         self.storage.name.removeprefix("prune-review-"))
        shutil.rmtree(self.storage)

    def probe(self, mode: str, sha256: str = "") -> dict:
        env = os.environ.copy()
        env.update(PRUNE_REVIEW_SCRIPT=str(SCRIPT), PRUNE_REVIEW_ROOT=str(self.storage),
                   PRUNE_REVIEW_MODE=mode, PRUNE_REVIEW_SHA=sha256)
        completed = subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", PROBE],
            env=env, capture_output=True, text=True, timeout=30,
        )
        output = completed.stdout + completed.stderr
        self.assertEqual(completed.returncode, 0, output)
        records = [line[len(PREFIX):] for line in completed.stdout.splitlines() if line.startswith(PREFIX)]
        self.assertEqual(len(records), 1, output)
        result = json.loads(records[0])
        self.assertEqual(result["sha256"], hashlib.sha256(SCRIPT.read_bytes()).hexdigest())
        return result

    def source_contract(self) -> dict:
        result = self.probe("parse")
        self.assertEqual([event["kind"] for event in result["events"]],
                         ["acquire", "recheck", "delete-payload", "release-finally"], result)
        # Fail closed for changed pruning primitives rather than quietly model
        # only familiar operations and miss a new destructive command/method.
        commands = {"Get-ChildItem", "Assert-RegularTree", "Join-Path", "Test-Path", "Get-Item",
                    "Get-Content", "ConvertFrom-Json", "Assert-Contained", "Measure-Object",
                    "Where-Object", "Remove-Item", "Write-Output", "Write-Warning"}
        self.assertFalse(set(result["commands"]) - commands, result)
        self.assertFalse(set(result["members"]) - {"AddDays", "ShouldProcess", "Open", "Dispose"}, result)
        return result

    def test_full_ast_excludes_marker_root_deletion_and_early_release(self) -> None:
        result = self.source_contract()
        print("AST review evidence: " + json.dumps(result, ensure_ascii=True), flush=True)

    def test_source_bound_cooperative_writer_interleavings(self) -> None:
        result = self.source_contract()
        terminals, prefixes, violation = interleavings([event["kind"] for event in result["events"]])
        self.assertGreater(terminals, 1)
        self.assertIsNone(violation, f"Source-bound counterexample: {violation}")
        print(f"Bounded review model: sha256={result['sha256']}; terminals={terminals}; "
              f"prefixes={prefixes}; one pruner/one writer; not a native concurrency proof.", flush=True)

    def writer_case(self, mode: str) -> None:
        source = self.source_contract()  # Never run unfamiliar destructive source.
        for name in ("tmp", "workspace-control", "cargo-target-codeness", "cargo-home", "sccache"):
            (self.storage / name).mkdir()
        (self.storage / "workspace-control/storage.lock").write_bytes(b"storage lease sentinel")
        caches = [self.storage / name for name in ("cargo-target-codeness", "cargo-home", "sccache")]
        realcache = self.storage / "tmp/realcache"
        realcache.mkdir()
        caches.append(realcache)
        for cache in caches:
            (cache / "nested").mkdir()
            (cache / "nested/cache.keep").write_bytes(b"real cache: never a prune target")
        path = self.storage / "tmp/expired"
        path.mkdir()
        (path / OWNER).write_bytes(b'{"owner":"codeness","disposable":true}')
        (path / ACTIVE).write_bytes(b"stable active marker identity")
        (path / "old-nested").mkdir()
        (path / "old-nested/payload.bin").write_bytes(b"expired payload")
        (path / ".old-hidden").write_bytes(b"expired hidden payload")
        old = time.time() - 30 * 86400
        for tree in (path, *caches):
            for item in (*tree.rglob("*"), tree):
                os.utime(item, (old, old))
        before_caches = {cache: tree_snapshot(cache) for cache in caches}
        root_identity = path.stat().st_ino
        controls = {name: (path / name).stat().st_ino for name in (OWNER, ACTIVE)}
        control_bytes = {name: (path / name).read_bytes() for name in (OWNER, ACTIVE)}
        result = self.probe(mode, source["sha256"])
        print("Native takeover evidence: " + json.dumps(result, ensure_ascii=True), flush=True)
        self.assertTrue(result["success"], result)
        self.assertEqual(result["callbacks"], 1, result)
        self.assertTrue(result["writerWrote"], result)
        self.assertEqual(result["writerAtReturn"], "held" if mode == "writer-held" else "free", result)
        self.assertEqual(result["storageAfter"], "free", result)
        self.assertEqual(result["scratchAfter"], "free", result)
        self.assertEqual(path.stat().st_ino, root_identity, "Pruner replaced the scratch root")
        expected_children = {OWNER, ACTIVE, "writer-new.bin"}
        if mode == "writer-before-acquire":
            expected_children |= {"old-nested", ".old-hidden"}
        self.assertEqual({item.name for item in path.iterdir()}, expected_children)
        for name in (OWNER, ACTIVE):
            self.assertEqual((path / name).stat().st_ino, controls[name], f"Pruner replaced {name}")
            self.assertEqual((path / name).read_bytes(), control_bytes[name])
        self.assertEqual((path / "writer-new.bin").read_text(encoding="utf-8-sig"), "new writer payload")
        if mode == "writer-before-acquire":
            self.assertEqual(result["deletions"], [], "Under-lease recheck must retain late writer's work")
            self.assertEqual((path / "old-nested/payload.bin").read_bytes(), b"expired payload")
            self.assertEqual((path / ".old-hidden").read_bytes(), b"expired hidden payload")
            self.assertFalse(any(message.startswith("Pruned payload in ") for message in result["messages"]), result)
        else:
            self.assertEqual({Path(item["path"]).name for item in result["deletions"]}, {"old-nested", ".old-hidden"})
        for deletion in result["deletions"]:
            self.assertFalse(deletion["afterRelease"], deletion)
            self.assertEqual(deletion["scratch"], "held", deletion)
            self.assertEqual(deletion["storage"], "held", deletion)
        for cache, before in before_caches.items():
            self.assertEqual(tree_snapshot(cache), before, f"Cache changed: {cache}")

    def test_new_writer_holds_lease_after_pruner_release(self) -> None:
        self.writer_case("writer-held")

    def test_completed_new_writer_survives_pruner_continuation(self) -> None:
        self.writer_case("writer-finished")

    def test_late_writer_before_acquire_is_observed_by_real_recheck(self) -> None:
        self.writer_case("writer-before-acquire")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--script", type=Path)
    options, remaining = parser.parse_known_args()
    if options.script is not None:
        SCRIPT = options.script.resolve()
    unittest.main(argv=[sys.argv[0], *remaining])
