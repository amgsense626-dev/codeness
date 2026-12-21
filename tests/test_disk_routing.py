from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
FIXTURES = Path(r"E:\claudex\test\tmp\opencode")
POWERSHELL = shutil.which("powershell.exe")
ROUTES = {
    "CARGO_TARGET_DIR": "cargo-target-codeness",
    "CARGO_BUILD_BUILD_DIR": "cargo-target-codeness",
    "CARGO_HOME": "cargo-home",
    "CARGO_INCREMENTAL": "1",
    "SCCACHE_DIR": "sccache",
    "TEMP": "tmp",
    "TMP": "tmp",
    "TMPDIR": "tmp",
}
ROUTE_ACTION = "Route process build/cache/temp environment to managed storage"
CLEAN_ACTION = "Clear shared Cargo build artifacts"

PROBE = r"""
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$global:calls = [Collections.Generic.List[object]]::new()
$global:decisions = [Collections.Generic.List[object]]::new()
$global:compilerChecks = 0
$names = @('CARGO_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_HOME', 'CARGO_INCREMENTAL', 'SCCACHE_DIR', 'TEMP', 'TMP', 'TMPDIR')
function Get-ProbeEnvironment([string]$Scope = 'Process') {
    $values = @{}
    foreach ($name in $names) { $values[$name] = [Environment]::GetEnvironmentVariable($name, $Scope) }
    return $values
}
foreach ($name in $names) {
    [Environment]::SetEnvironmentVariable($name, (Join-Path $env:PROBE_ROOT "unmanaged\$name"), 'Process')
}
$before = Get-ProbeEnvironment
$userBefore = Get-ProbeEnvironment 'User'
# These stubs are installed before invoking any production code. No real Cargo
# command or cleanup is allowed, even when a regression reaches the wrong branch.
function global:cargo {
    $global:calls.Add(@{arguments=@($args); environment=(Get-ProbeEnvironment)})
    $global:LASTEXITCODE = 0
}
function global:Remove-Item { throw 'Real cleanup is forbidden in this probe.' }
$global:diskConfirmation = [pscustomobject]@{}
$global:diskConfirmation | Add-Member -MemberType ScriptMethod -Name ShouldProcess -Value {
    param($Target, $Action)
    $approved = if ($Action -eq 'Route process build/cache/temp environment to managed storage') {
        $env:PROBE_ROUTE -eq 'allow'
    } elseif ($Action -eq 'Clear shared Cargo build artifacts') {
        $env:PROBE_CLEAN -eq 'allow'
    } else { $true } # In particular, Cargo is approved even when routing is denied.
    $global:decisions.Add(@{target=$Target; action=$Action; approved=$approved})
    return $approved
}
$source = [IO.File]::ReadAllText($env:PROBE_SOURCE)
$tokens = $null
$parseErrors = $null
$ast = [Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
$edits = [Collections.Generic.List[object]]::new()
foreach ($node in $ast.FindAll({ param($node) $true }, $true)) {
    if ($node -is [Management.Automation.Language.FunctionDefinitionAst]) {
        # Remove dependence on actual free disk space and other running processes.
        $replacement = switch ($node.Name) {
            'Get-FreeBytes' { '{ return [long](100GB) }' }
            'Assert-NoCompiler' { '{ $global:compilerChecks++ }' }
            default { $null }
        }
        if ($null -ne $replacement) {
            $edits.Add(@{start=$node.Body.Extent.StartOffset; end=$node.Body.Extent.EndOffset; text=$replacement})
        }
    }
    if ($env:PROBE_WHATIF -ne '1' -and
        $node -is [Management.Automation.Language.InvokeMemberExpressionAst] -and
        $node.Expression.Extent.Text -eq '$PSCmdlet' -and $node.Member.Value -eq 'ShouldProcess') {
        $edits.Add(@{start=$node.Expression.Extent.StartOffset; end=$node.Expression.Extent.EndOffset; text='$global:diskConfirmation'})
    }
}
foreach ($edit in ($edits | Sort-Object { $_.start } -Descending)) {
    $source = $source.Remove($edit.start, $edit.end - $edit.start).Insert($edit.start, $edit.text)
}
$scriptPath = Join-Path $env:PROBE_ROOT 'disk.ps1'
[IO.File]::WriteAllText($scriptPath, $source)
$parameters = @{StorageRoot=(Join-Path $env:PROBE_ROOT 'managed'); MinFreeGB=1}
switch ($env:PROBE_OPERATION) {
    'run' { $parameters.RunCargo = @('build', '--locked') }
    'clean' { $parameters.Clean = $true; $parameters.Force = $true }
    'check' { $parameters.CheckOnly = $true }
    default { throw 'Unknown probe operation.' }
}
if ($env:PROBE_WHATIF -eq '1') { $parameters.WhatIf = $true }
else { $parameters.Confirm = $true }
$success = $false
$message = $null
try { & $scriptPath @parameters; $success = $true }
catch { $message = $_.Exception.Message }
@{
    success=$success; message=$message; cargo=@($global:calls.ToArray())
    decisions=@($global:decisions.ToArray()); compilerChecks=$global:compilerChecks
    before=$before; after=(Get-ProbeEnvironment)
    userBefore=$userBefore; userAfter=(Get-ProbeEnvironment 'User')
} | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $env:PROBE_ROOT 'result.json') -Encoding UTF8
"""


def snapshot(path: Path) -> dict:
    if not path.exists():
        return {}
    return {
        str(item.relative_to(path)): (item.stat().st_mtime_ns, None if item.is_dir() else item.read_bytes())
        for item in (path, *sorted(path.rglob("*")))
    }


@unittest.skipUnless(os.name == "nt" and POWERSHELL and FIXTURES.is_dir(),
                     "Windows PowerShell and the approved fixture directory required")
class DiskRoutingTests(unittest.TestCase):
    def run_probe(self, operation: str, *, route: bool = True, clean: bool = True,
                  what_if: bool = False, prepared: bool = True) -> dict:
        with tempfile.TemporaryDirectory(prefix="disk-routing-", dir=FIXTURES) as temporary:
            root = Path(temporary)
            storage = root / "managed"
            if prepared:
                for name in (*dict.fromkeys(child for name, child in ROUTES.items() if name != "CARGO_INCREMENTAL"), "workspace-control"):
                    (storage / name).mkdir(parents=True)
                for name in ("cargo-target-codeness", "cargo-home", "sccache"):
                    (storage / name / "cache.keep").write_bytes(b"must not be cleaned")
            before_tree = snapshot(storage)
            env = os.environ.copy()
            env.update({
                "PROBE_ROOT": str(root), "PROBE_SOURCE": str(ROOT / "scripts/disk.ps1"),
                "PROBE_OPERATION": operation, "PROBE_ROUTE": "allow" if route else "deny",
                "PROBE_CLEAN": "allow" if clean else "deny", "PROBE_WHATIF": "1" if what_if else "0",
            })
            completed = subprocess.run(
                [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", PROBE],
                env=env, capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
            result = json.loads((root / "result.json").read_text(encoding="utf-8-sig"))
            result.update(storage=str(storage), before_tree=before_tree, after_tree=snapshot(storage))
            self.assertEqual(result["userBefore"], result["userAfter"], "User environment must never change")
            if prepared:
                for name in ("cargo-target-codeness", "cargo-home", "sccache"):
                    self.assertEqual((storage / name / "cache.keep").read_bytes(), b"must not be cleaned")
            return result

    def assert_routed(self, result: dict) -> None:
        expected = {name: child if name == "CARGO_INCREMENTAL" else str(Path(result["storage"]) / child)
                    for name, child in ROUTES.items()}
        self.assertEqual(result["after"], expected)
        for call in result["cargo"]:
            self.assertEqual(call["environment"], expected)

    def test_declined_routing_blocks_approved_cargo_and_clean(self) -> None:
        for operation in ("run", "clean"):
            with self.subTest(operation=operation):
                result = self.run_probe(operation, route=False)
                self.assertFalse(result["success"], result)
                self.assertIn("rout", result["message"].lower())
                self.assertEqual(result["cargo"], [])
                self.assertEqual(result["before"], result["after"])
                self.assertEqual(result["before_tree"], result["after_tree"], "No storage lock or cache writes after denial")
                self.assertEqual(result["compilerChecks"], 0)
                self.assertEqual(result["decisions"], [{
                    "target": result["storage"], "action": ROUTE_ACTION, "approved": False,
                }])

    def test_approved_routing_precedes_cargo_and_clean(self) -> None:
        for operation in ("run", "clean"):
            with self.subTest(operation=operation):
                result = self.run_probe(operation)
                self.assertTrue(result["success"], result["message"])
                self.assertEqual(len(result["cargo"]), 1)
                self.assert_routed(result)
                self.assertEqual(result["decisions"][0]["action"], ROUTE_ACTION)
                self.assertTrue(all(decision["approved"] for decision in result["decisions"]))
                arguments = result["cargo"][0]["arguments"]
                if operation == "run":
                    self.assertEqual(arguments, ["build", "--locked"])
                else:
                    self.assertEqual(arguments[:2], ["clean", "--manifest-path"])
                    self.assertEqual(arguments[-2:], ["--target-dir", str(Path(result["storage"]) / "cargo-target-codeness")])

    def test_declined_clean_keeps_cache_after_approved_routing(self) -> None:
        result = self.run_probe("clean", clean=False)
        self.assertTrue(result["success"], result["message"])
        self.assert_routed(result)
        self.assertEqual(result["cargo"], [])
        self.assertEqual(result["decisions"][-1]["action"], CLEAN_ACTION)
        self.assertFalse(result["decisions"][-1]["approved"])
        # Only the existing lease protocol may write; payload sentinels are checked above.
        self.assertEqual(set(result["after_tree"]) - set(result["before_tree"]), {r"workspace-control\storage.lock"})

    def test_whatif_is_readonly_and_never_runs_cargo(self) -> None:
        for operation in ("run", "clean"):
            for prepared in (False, True):
                with self.subTest(operation=operation, prepared=prepared):
                    result = self.run_probe(operation, what_if=True, prepared=prepared)
                    self.assertTrue(result["success"], result["message"])
                    self.assertEqual(result["cargo"], [])
                    self.assertEqual(result["before"], result["after"])
                    self.assertEqual(result["before_tree"], result["after_tree"])
                    self.assertEqual(result["decisions"], [], "WhatIf uses the real ShouldProcess")

    def test_checkonly_remains_readonly(self) -> None:
        for prepared in (False, True):
            with self.subTest(prepared=prepared):
                result = self.run_probe("check", prepared=prepared)
                self.assertTrue(result["success"], result["message"])
                self.assertEqual(result["cargo"], [])
                self.assertEqual(result["before"], result["after"])
                self.assertEqual(result["before_tree"], result["after_tree"])
                self.assertEqual(result["decisions"], [])
                self.assertEqual(result["compilerChecks"], 0)


if __name__ == "__main__":
    unittest.main()
