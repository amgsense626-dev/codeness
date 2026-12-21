from __future__ import annotations

from dataclasses import dataclass, replace
import json
import os
from pathlib import Path
import shutil
import subprocess
import time
import unittest
import uuid


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = Path(os.environ.get("CODENESS_DISK_SCRIPT", ROOT / "scripts/disk.ps1")).resolve()
FIXTURES = Path(r"E:\claudex\test\tmp\opencode")
POWERSHELL = shutil.which("pwsh.exe") or shutil.which("powershell.exe")
OWNER = ".codeness-scratch.json"
ACTIVE = ".codeness-active"
PRUNE_ACTION = "Remove expired CodeNess scratch payload"
RESULT_PREFIX = "PRUNE_TEST_RESULT:"

# Invoke the selected script, not a replacement prune implementation. Only the
# ambient compiler query is isolated; low-space tests additionally replace the
# Get-FreeBytes function body using its AST. Remove-Item delegates to the real
# cmdlet, with a fixture boundary guard and observations of both actual leases.
PROBE = r"""
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$fixture = [IO.Path]::GetFullPath($env:PRUNE_TEST_ROOT).TrimEnd('\', '/')
if ([IO.Path]::GetDirectoryName($fixture) -cne 'E:\claudex\test\tmp\opencode' -or
    [IO.Path]::GetFileName($fixture) -notmatch '^prune-test-[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' -or
    -not [IO.Directory]::Exists($fixture)) { throw 'Not an exclusive prune fixture.' }
$scratchBoundary = (Join-Path $fixture 'tmp') + '\'
$storageLock = Join-Path $fixture 'workspace-control\storage.lock'
$global:deletions = [Collections.Generic.List[object]]::new()
$global:compilerChecks = 0
function global:cargo { throw 'Cargo execution is forbidden in prune tests.' }
function global:Get-Process {
    $global:compilerChecks++
    if ($env:PRUNE_TEST_COMPILER -eq '1') { [pscustomobject]@{Name='rustc'; Id=123} }
}
function Get-LeaseState([string]$Path) {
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
function global:Remove-Item {
    [CmdletBinding()]
    param([string]$LiteralPath, [switch]$Recurse, [switch]$Force)
    $absolute = [IO.Path]::GetFullPath($LiteralPath)
    if (-not $absolute.StartsWith($scratchBoundary, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Deletion outside this fixture's scratch tree is forbidden: $absolute"
    }
    $child = ($absolute.Substring($scratchBoundary.Length) -split '[\\/]')[0]
    $activePath = Join-Path (Join-Path $scratchBoundary $child) '.codeness-active'
    $global:deletions.Add(@{
        path=$absolute; storage=(Get-LeaseState $storageLock); scratch=(Get-LeaseState $activePath)
    })
    if ([IO.Path]::GetFileName($absolute) -eq $env:PRUNE_TEST_FAIL_DELETE) {
        throw 'Injected payload deletion failure.'
    }
    if ($env:PRUNE_TEST_FAIL_DELETE_AFTER -and
        $global:deletions.Count -eq [int]$env:PRUNE_TEST_FAIL_DELETE_AFTER) {
        throw 'Injected payload deletion failure after partial cleanup.'
    }
    Microsoft.PowerShell.Management\Remove-Item @PSBoundParameters
}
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
$source = [IO.File]::ReadAllText($env:PRUNE_TEST_SCRIPT)
$tokens = $null
$parseErrors = $null
$ast = [Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
$prunes = @($ast.FindAll({ param($node)
    $node -is [Management.Automation.Language.IfStatementAst] -and
    $node.Clauses[0].Item1.Extent.Text -eq '$Prune'
}, $true))
if ($prunes.Count -ne 1) { throw 'Expected one source Prune branch.' }
$events = [Collections.Generic.List[object]]::new()
$actions = [Collections.Generic.List[string]]::new()
foreach ($node in $prunes[0].FindAll({ param($node) $true }, $true)) {
    $kind = $null
    if ($node -is [Management.Automation.Language.AssignmentStatementAst] -and
        $node.Left.Extent.Text -eq '$scratchLease' -and $node.Right.Extent.Text -match '\[IO.File\]::Open\(') {
        $kind = 'acquire'
    } elseif ($node -is [Management.Automation.Language.IfStatementAst] -and
        $node.Clauses[0].Item1.Extent.Text -eq '$rootChanged -or ($newest -and $newest -ge $cutoff)') {
        $kind = 'recheck'
    } elseif ($node -is [Management.Automation.Language.InvokeMemberExpressionAst] -and
        $node.Expression.Extent.Text -eq '$scratchLease' -and $node.Member.Value -eq 'Dispose') {
        $kind = if (Test-InFinally $node) { 'release-finally' } else { 'release-early' }
    } elseif ($node -is [Management.Automation.Language.CommandAst] -and $node.GetCommandName() -eq 'Remove-Item') {
        $kind = switch -Exact ($node.CommandElements[2].Extent.Text) {
            '$validatedChild' { 'delete-payload' }
            '$activePath' { 'remove-active' }
            '$marker' { 'remove-owner' }
            '$candidate' { 'remove-root' }
            default { throw "Unmodeled prune removal: $($node.Extent.Text)" }
        }
    }
    if ($kind) { $events.Add(@{kind=$kind; offset=$node.Extent.StartOffset}) }
    if ($node -is [Management.Automation.Language.InvokeMemberExpressionAst] -and
        $node.Expression.Extent.Text -eq '$PSCmdlet' -and $node.Member.Value -eq 'ShouldProcess') {
        $actions.Add($node.Arguments[1].Value)
    }
}
$eventKinds = @($events | Sort-Object { $_.offset } | ForEach-Object { $_.kind })
$success = $false
$message = $null
$messages = @()
$held = $null
try {
    if ($env:PRUNE_TEST_HOLD) {
        $held = [IO.File]::Open($env:PRUNE_TEST_HOLD, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    }
    if ($env:PRUNE_TEST_OPERATION -ne 'parse') {
        $parameters = @{StorageRoot=$fixture; RetentionDays=7; MinFreeGB=1; Confirm=$false}
        switch ($env:PRUNE_TEST_OPERATION) {
            'prune' { $parameters.Prune = $true }
            'check' { $parameters.CheckOnly = $true }
            default { throw 'Only fixture prune/check operations are permitted.' }
        }
        if ($env:PRUNE_TEST_WHATIF -eq '1') { $parameters.WhatIf = $true }
        if ($env:PRUNE_TEST_FREE -ne 'native') {
            $freeFunctions = @($ast.FindAll({ param($node)
                $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Get-FreeBytes'
            }, $true))
            if ($freeFunctions.Count -ne 1) { throw 'Expected one Get-FreeBytes function.' }
            $body = $freeFunctions[0].Body.Extent
            $replacement = '{ return [long]' + ([long]$env:PRUNE_TEST_FREE) + ' }'
            $source = $source.Remove($body.StartOffset, $body.EndOffset - $body.StartOffset).Insert($body.StartOffset, $replacement)
            $entry = [scriptblock]::Create($source)
        } else { $entry = $env:PRUNE_TEST_SCRIPT }
        $messages = @(& $entry @parameters 3>&1 | ForEach-Object { "$_" })
    }
    $success = $true
} catch { $message = $_.Exception.Message }
finally { if ($null -ne $held) { $held.Dispose() } }
$activeStates = @{}
foreach ($path in Get-ChildItem -LiteralPath (Join-Path $fixture 'tmp') -Directory -Force) {
    $activeStates[$path.Name] = Get-LeaseState (Join-Path $path.FullName '.codeness-active')
}
$result = @{
    success=$success; message=$message; messages=@($messages); deletions=@($global:deletions.ToArray())
    events=$eventKinds; actions=@($actions.ToArray()); compilerChecks=$global:compilerChecks
    storageAfter=(Get-LeaseState $storageLock); activeAfter=$activeStates
}
'PRUNE_TEST_RESULT:' + ($result | ConvertTo-Json -Depth 6 -Compress)
"""


def snapshot(path: Path) -> dict:
    return {
        str(item.relative_to(path)): (item.stat().st_mtime_ns, None if item.is_dir() else item.read_bytes())
        for item in (path, *sorted(path.rglob("*")))
    }


@dataclass(frozen=True)
class ModelState:
    prune: int = 0
    writer: int = 0
    holder: str = ""
    root: bool = True
    active: bool = True
    owned: bool = True
    payload: bool = True
    recent: bool = False


def cooperative_model(events: list[str]) -> tuple[int, int, tuple[str, ...] | None]:
    """Finite success-tail model, NOT a native concurrency or filesystem proof.

    One pruner, one cooperative writer (acquire/check ownership/write/release),
    one abstract payload, initially expired owned scratch with an active marker.
    Each source-derived operation is atomic; native sharing/empty-root failures
    abort cleanup through finally. The under-lease timestamp recheck observes a
    completed writer. No crashes, malicious writers, clock skew, reparse swaps,
    fairness, or unbounded retries are modeled. The writer does not take the
    global storage lease (it uses the documented scratch-marker protocol only).
    """
    allowed = {"acquire", "recheck", "delete-payload", "release-early", "release-finally",
               "remove-active", "remove-owner", "remove-root"}
    if set(events) - allowed or any(events.count(event) != 1 for event in
                                   ("acquire", "recheck", "delete-payload", "release-finally")):
        raise AssertionError(f"Unrecognized source protocol: {events}")
    pending = [(ModelState(), ())]
    schedules = 0
    explored = 0
    violation = None
    while pending:
        state, trace = pending.pop()
        explored += 1
        if not (state.root and state.active and state.owned) and violation is None:
            violation = trace
        if state.prune == len(events) and state.writer == 4:
            schedules += 1
            continue
        if state.prune < len(events):
            event = events[state.prune]
            next_state = replace(state, prune=state.prune + 1)
            if event == "acquire":
                next_state = None if state.holder else replace(next_state, holder="prune", active=True)
            elif event == "recheck" and state.recent:
                # continue executes the existing finally; do not model a stale
                # cleanup that the actual under-lease timestamp check rejects.
                next_state = replace(state, prune=len(events), holder="")
            elif event == "delete-payload":
                if state.holder != "prune":
                    raise AssertionError(f"Payload removal without lease: {trace}")
                next_state = replace(next_state, payload=False)
            elif event.startswith("release-"):
                next_state = replace(next_state, holder="" if state.holder == "prune" else state.holder)
            elif event == "remove-active":
                next_state = (replace(state, prune=len(events)) if state.holder
                              else replace(next_state, active=False))
            elif event == "remove-owner":
                next_state = replace(next_state, owned=False)
            elif event == "remove-root":
                next_state = (replace(state, prune=len(events)) if state.payload or state.active or state.owned
                              else replace(next_state, root=False))
            if next_state is not None:
                pending.append((next_state, (*trace, f"prune:{event}")))
        if state.writer < 4:
            event = ("acquire", "check-owner", "write", "release")[state.writer]
            next_state = replace(state, writer=state.writer + 1)
            if event == "acquire":
                next_state = (None if state.holder else
                              replace(next_state, holder="writer", active=True) if state.root else
                              replace(state, writer=4))
            elif event == "check-owner" and not state.owned:
                next_state = replace(state, writer=4, holder="")
            elif event == "write":
                next_state = replace(next_state, payload=True, recent=True)
            elif event == "release":
                next_state = replace(next_state, holder="")
            if next_state is not None:
                pending.append((next_state, (*trace, f"writer:{event}")))
    return schedules, explored, violation


@unittest.skipUnless(os.name == "nt" and POWERSHELL and FIXTURES.is_dir(),
                     "PowerShell on Windows and the approved fixture directory required")
class DiskPruneTests(unittest.TestCase):
    def setUp(self) -> None:
        self.storage = FIXTURES / f"prune-test-{uuid.uuid4()}"
        # Exclusive mkdir: no adoption or cleanup of preexisting/shared trees.
        self.storage.mkdir()
        self.addCleanup(self.cleanup_fixture)
        for name in ("tmp", "workspace-control", "cargo-target-codeness", "cargo-home", "sccache"):
            (self.storage / name).mkdir()
        self.lock = self.storage / "workspace-control/storage.lock"
        self.lock.write_bytes(b"storage lease sentinel")
        for name in ("cargo-target-codeness", "cargo-home", "sccache"):
            (self.storage / name / "cache.keep").write_bytes(b"never clean shared caches")

    def cleanup_fixture(self) -> None:
        self.assertEqual(self.storage.parent, FIXTURES)
        self.assertEqual(str(uuid.UUID(self.storage.name.removeprefix("prune-test-"))),
                         self.storage.name.removeprefix("prune-test-"))
        shutil.rmtree(self.storage)

    def scratch(self, name: str, *, owned: bool = True, active: bool = True,
                payload: bool = True) -> Path:
        path = self.storage / "tmp" / name
        path.mkdir()
        if owned:
            (path / OWNER).write_text('{"owner":"codeness","disposable":true}', encoding="utf-8")
        if active:
            (path / ACTIVE).write_bytes(b"active marker identity")
        if payload:
            (path / "nested").mkdir()
            (path / "nested/payload.bin").write_bytes(b"expired payload")
            (path / ".hidden-payload").write_bytes(b"also payload")
        old = time.time() - 30 * 86400
        for item in (*path.rglob("*"), path):
            os.utime(item, (old, old))
        return path

    def run_probe(self, operation: str = "prune", *, hold: Path | None = None,
                  what_if: bool = False, free: int | None = None,
                  fail_delete: str = "", fail_delete_after: int | None = None,
                  compiler: bool = False) -> dict:
        env = os.environ.copy()
        env.update({
            "PRUNE_TEST_ROOT": str(self.storage), "PRUNE_TEST_SCRIPT": str(SCRIPT),
            "PRUNE_TEST_OPERATION": operation, "PRUNE_TEST_HOLD": str(hold) if hold else "",
            "PRUNE_TEST_WHATIF": "1" if what_if else "0", "PRUNE_TEST_COMPILER": "1" if compiler else "0",
            "PRUNE_TEST_FREE": str(free) if free is not None else "native",
            "PRUNE_TEST_FAIL_DELETE": fail_delete,
            "PRUNE_TEST_FAIL_DELETE_AFTER": str(fail_delete_after) if fail_delete_after else "",
        })
        completed = subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", PROBE],
            env=env, capture_output=True, text=True, timeout=30,
        )
        output = completed.stdout + completed.stderr
        self.assertEqual(completed.returncode, 0, output)
        records = [line[len(RESULT_PREFIX):] for line in completed.stdout.splitlines()
                   if line.startswith(RESULT_PREFIX)]
        self.assertEqual(len(records), 1, output)
        result = json.loads(records[0])
        result["output"] = output
        self.assertEqual(result["storageAfter"], "free", result)
        self.assertTrue(all(state == "free" for state in result["activeAfter"].values()), result)
        for name in ("cargo-target-codeness", "cargo-home", "sccache"):
            self.assertEqual((self.storage / name / "cache.keep").read_bytes(), b"never clean shared caches")
        return result

    def assert_shell(self, path: Path) -> None:
        self.assertTrue(path.is_dir(), "Scratch root must remain as the control shell")
        self.assertEqual({item.name for item in path.iterdir()}, {OWNER, ACTIVE})
        self.assertEqual((path / OWNER).read_bytes(), b'{"owner":"codeness","disposable":true}')

    def test_expired_payload_is_deleted_under_both_leases_but_controls_survive(self) -> None:
        path = self.scratch("expired")
        result = self.run_probe()
        self.assertTrue(result["success"], result)
        self.assertFalse((path / "nested").exists(), "Real recursive payload removal must occur")
        self.assertFalse((path / ".hidden-payload").exists())
        self.assert_shell(path)
        self.assertEqual((path / ACTIVE).read_bytes(), b"active marker identity")
        self.assertEqual({Path(item["path"]).name for item in result["deletions"]}, {"nested", ".hidden-payload"})
        self.assertTrue(all(item["storage"] == item["scratch"] == "held" for item in result["deletions"]), result)
        self.assertIn(f"Pruned payload in {path}", result["messages"])

    def test_empty_owned_shell_preserves_root_and_both_markers(self) -> None:
        path = self.scratch("empty", payload=False)
        result = self.run_probe()
        self.assertTrue(result["success"], result)
        self.assert_shell(path)
        self.assertEqual(result["deletions"], [])

    def test_missing_active_marker_is_created_and_preserved(self) -> None:
        path = self.scratch("no-active", active=False)
        result = self.run_probe()
        self.assertTrue(result["success"], result)
        self.assert_shell(path)
        self.assertFalse((path / "nested").exists())

    def test_unowned_recent_and_invalid_ownership_are_retained(self) -> None:
        self.scratch("unowned", owned=False)
        for name, record in (("other-owner", {"owner": "other", "disposable": True}),
                             ("wrong-case", {"owner": "CodeNess", "disposable": True}),
                             ("string-bool", {"owner": "codeness", "disposable": "true"}),
                             ("not-disposable", {"owner": "codeness", "disposable": False})):
            path = self.scratch(name)
            (path / OWNER).write_text(json.dumps(record), encoding="utf-8")
            old = time.time() - 30 * 86400
            os.utime(path / OWNER, (old, old))
        for name, child in (("recent-root", ""), ("recent-file", "nested/payload.bin"),
                            ("recent-owner", OWNER), ("recent-active", ACTIVE)):
            path = self.scratch(name)
            os.utime(path / child, None)
        path = self.scratch("recent-empty-directory")
        (path / "new-empty").mkdir()
        old = time.time() - 30 * 86400
        os.utime(path, (old, old))
        before = snapshot(self.storage / "tmp")
        result = self.run_probe()
        self.assertTrue(result["success"], result)
        self.assertEqual(snapshot(self.storage / "tmp"), before)
        self.assertEqual(result["deletions"], [])

    def test_whatif_is_readonly_and_describes_payload(self) -> None:
        self.scratch("whatif")
        before = snapshot(self.storage)
        result = self.run_probe(what_if=True)
        self.assertTrue(result["success"], result)
        self.assertEqual(snapshot(self.storage), before)
        self.assertEqual(result["deletions"], [])
        self.assertIn(PRUNE_ACTION, result["output"])

    def test_storage_lease_blocks_pruning(self) -> None:
        self.scratch("busy-storage")
        before = snapshot(self.storage / "tmp")
        result = self.run_probe(hold=self.lock)
        self.assertFalse(result["success"], result)
        self.assertIn("Storage is in use", result["message"])
        self.assertEqual(snapshot(self.storage / "tmp"), before)
        self.assertEqual(result["deletions"], [])
        self.assertEqual(result["compilerChecks"], 0)

    def test_scratch_lease_retains_busy_payload_without_blocking_other_scratch(self) -> None:
        busy = self.scratch("busy")
        available = self.scratch("available")
        before = snapshot(busy)
        result = self.run_probe(hold=busy / ACTIVE)
        self.assertTrue(result["success"], result)
        self.assertEqual(snapshot(busy), before)
        self.assertIn(f"Retained {busy}", "\n".join(result["messages"]))
        self.assert_shell(available)

    def test_compiler_guard_retains_payload_and_releases_storage_lease(self) -> None:
        self.scratch("compiler-busy")
        before = snapshot(self.storage / "tmp")
        result = self.run_probe(compiler=True)
        self.assertFalse(result["success"], result)
        self.assertIn("compiler processes are active", result["message"])
        self.assertEqual(snapshot(self.storage / "tmp"), before)
        self.assertEqual(result["deletions"], [])

    def test_payload_failure_preserves_controls_and_finally_releases_leases(self) -> None:
        path = self.scratch("failure", payload=False)
        (path / "fail.bin").write_bytes(b"injected failure must retain this file")
        old = time.time() - 30 * 86400
        for item in (path / "fail.bin", path):
            os.utime(item, (old, old))
        result = self.run_probe(fail_delete="fail.bin")
        self.assertTrue(result["success"], result)
        self.assertEqual({item.name for item in path.iterdir()}, {OWNER, ACTIVE, "fail.bin"})
        self.assertEqual(len(result["deletions"]), 1)
        self.assertEqual(result["deletions"][0]["storage"], "held")
        self.assertEqual(result["deletions"][0]["scratch"], "held")
        self.assertIn("Cleanup incomplete", "\n".join(result["messages"]))
        self.assertNotIn(f"Pruned payload in {path}", result["messages"])

    def test_second_payload_delete_failure_retains_controls_and_releases_leases(self) -> None:
        path = self.scratch("failure-second-delete")
        result = self.run_probe(fail_delete_after=2)

        self.assertTrue(result["success"], result)
        self.assertEqual(len(result["deletions"]), 2)
        self.assertTrue(
            any(not (path / name).exists() for name in ("nested", ".hidden-payload")),
            "the first payload child should have been removed before the injected failure",
        )
        self.assertTrue(
            any((path / name).exists() for name in ("nested", ".hidden-payload")),
            "the child whose deletion failed should remain",
        )
        self.assertTrue(path.is_dir(), "partial cleanup must retain the scratch root")
        self.assertEqual(
            {item.name for item in path.iterdir()} & {OWNER, ACTIVE},
            {OWNER, ACTIVE},
            "partial cleanup must retain both control markers",
        )
        self.assertEqual((path / OWNER).read_bytes(), b'{"owner":"codeness","disposable":true}')
        self.assertEqual((path / ACTIVE).read_bytes(), b"active marker identity")
        self.assertTrue(
            all(item["storage"] == item["scratch"] == "held" for item in result["deletions"]),
            result,
        )
        self.assertIn("Cleanup incomplete", "\n".join(result["messages"]))
        self.assertNotIn(f"Pruned payload in {path}", result["messages"])

    def test_prune_reclaims_payload_below_free_space_floor(self) -> None:
        path = self.scratch("low-space")
        result = self.run_probe(free=1)
        self.assertTrue(result["success"], result)
        self.assertFalse((path / "nested").exists())
        self.assert_shell(path)

    def test_checkonly_enforces_space_floor_without_pruning(self) -> None:
        self.scratch("checkonly")
        before = snapshot(self.storage)
        for free, succeeds in ((1, False), (2 * 1024**3, True)):
            with self.subTest(free=free):
                result = self.run_probe("check", free=free)
                self.assertEqual(result["success"], succeeds, result)
                if not succeeds:
                    self.assertIn("below the 1 GiB floor", result["message"])
                self.assertEqual(snapshot(self.storage), before)
                self.assertEqual(result["deletions"], [])
                self.assertEqual(result["compilerChecks"], 0)

    def test_source_retains_controls_and_releases_scratch_only_in_finally(self) -> None:
        result = self.run_probe("parse")
        self.assertEqual(result["events"], ["acquire", "recheck", "delete-payload", "release-finally"])
        self.assertEqual(result["actions"], [PRUNE_ACTION])

    def test_bounded_source_bound_cooperative_interleavings(self) -> None:
        events = self.run_probe("parse")["events"]
        schedules, explored, violation = cooperative_model(events)
        self.assertGreater(schedules, 1, "Must explore interleavings, not one serialized trace")
        self.assertIsNone(violation, f"Control-shell violation in finite cooperative model: {violation}")
        print(f"Finite cooperative model: {schedules} terminal schedules, {explored} prefixes; "
              "one pruner/one writer, no native concurrency claim.", flush=True)


if __name__ == "__main__":
    unittest.main()
