"""Parse storage entry points without executing scripts or changing OS policy.

These are wiring checks, not proof that cleanup or a scheduled task ran.
"""
from __future__ import annotations

import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
STORAGE = r"E:\claudex\test"
FIXTURES = Path(STORAGE) / "tmp"
POWERSHELL = shutil.which("powershell.exe")
PARSE = r"""
$ErrorActionPreference = 'Stop'
$tokens = $null
$errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($args[0], [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw ($errors | Out-String) }
$defaults = @{}
foreach ($parameter in $ast.ParamBlock.Parameters) {
    if ($parameter.Name.VariablePath.UserPath -in @('StorageRoot', 'CacheRoot')) {
        $defaults[$parameter.Name.VariablePath.UserPath] = $parameter.DefaultValue.SafeGetValue()
    }
}
$assignments = @{}
foreach ($node in $ast.FindAll({ param($n) $n -is [Management.Automation.Language.AssignmentStatementAst] }, $true)) {
    if ($node.Left.Extent.Text -in @('$storage', '$target', '$cargoHome', '$sccache', '$temporary', '$control')) {
        $assignments[$node.Left.Extent.Text] = $node.Right.Extent.Text
    }
}
$routes = @{}
$top = @($ast.EndBlock.Statements)
$storageAssignments = @($top | Where-Object {
    $_ -is [Management.Automation.Language.AssignmentStatementAst] -and $_.Left.Extent.Text -eq '$storage'
} | ForEach-Object { $_.Right.Extent.Text })
$function = @($top | Where-Object {
    $_ -is [Management.Automation.Language.FunctionDefinitionAst] -and $_.Name -eq 'Set-StorageEnvironment'
})
$valueAssignments = @()
$routeLoops = @()
if ($function.Count -eq 1) {
    $valueAssignments = @($function[0].Body.EndBlock.Statements | Where-Object {
        $_ -is [Management.Automation.Language.AssignmentStatementAst] -and $_.Left.Extent.Text -eq '$values'
    })
    if ($valueAssignments.Count -eq 1) {
        foreach ($table in $valueAssignments[0].Right.FindAll({ param($n) $n -is [Management.Automation.Language.HashtableAst] }, $true)) {
            foreach ($pair in $table.KeyValuePairs) {
                $routes[$pair.Item1.SafeGetValue()] = $pair.Item2.Extent.Text
            }
        }
    }
    $routeLoops = @($function[0].Body.EndBlock.Statements | Where-Object {
        $_ -is [Management.Automation.Language.ForEachStatementAst]
    } | ForEach-Object {
        $writes = @(foreach ($statement in $_.Body.Statements) {
            if ($statement -isnot [Management.Automation.Language.PipelineAst] -or $statement.PipelineElements.Count -ne 1) { continue }
            $element = $statement.PipelineElements[0]
            if ($element -isnot [Management.Automation.Language.CommandExpressionAst]) { continue }
            $expression = $element.Expression
            if ($expression -is [Management.Automation.Language.InvokeMemberExpressionAst]) {
                @{receiver=$expression.Expression.Extent.Text; member=$expression.Member.Value; static=$expression.Static;
                  arguments=@($expression.Arguments | ForEach-Object { $_.Extent.Text })}
            }
        })
        @{variable=$_.Variable.Extent.Text; source=$_.Condition.Extent.Text; writes=$writes}
    })
}
$routingBranches = @(foreach ($statement in $top) {
    if ($statement -isnot [Management.Automation.Language.IfStatementAst]) { continue }
    foreach ($clause in $statement.Clauses) {
        $calls = @($clause.Item2.Statements | Where-Object {
            $_ -is [Management.Automation.Language.PipelineAst] -and $_.PipelineElements.Count -eq 1 -and
            $_.PipelineElements[0] -is [Management.Automation.Language.CommandAst] -and
            $_.PipelineElements[0].GetCommandName() -eq 'Set-StorageEnvironment'
        })
        if ($calls.Count) {
            @{condition=$clause.Item1.Extent.Text; statements=@($clause.Item2.Statements | ForEach-Object { $_.Extent.Text })}
        }
    }
})
$scheduleFormats = @()
$scheduleActions = @()
$schedule = @($top | Where-Object {
    $_ -is [Management.Automation.Language.FunctionDefinitionAst] -and $_.Name -eq 'Set-PruneSchedule'
})
if ($schedule.Count -eq 1) {
    $scheduleFormats = @($schedule[0].Body.EndBlock.Statements | Where-Object {
        $_ -is [Management.Automation.Language.AssignmentStatementAst] -and $_.Left.Extent.Text -eq '$arguments'
    } | ForEach-Object {
        $expression = $_.Right
        if ($expression -is [Management.Automation.Language.CommandExpressionAst]) { $expression = $expression.Expression }
        if ($expression -is [Management.Automation.Language.BinaryExpressionAst] -and
            $expression.Left -is [Management.Automation.Language.StringConstantExpressionAst] -and
            $expression.Right -is [Management.Automation.Language.ArrayLiteralAst]) {
            @{operator=$expression.Operator.ToString(); template=$expression.Left.Value;
              values=@($expression.Right.Elements | ForEach-Object { $_.Extent.Text })}
        }
    })
    $scheduleActions = @($schedule[0].Body.EndBlock.Statements | Where-Object {
        $_ -is [Management.Automation.Language.AssignmentStatementAst] -and $_.Left.Extent.Text -eq '$action'
    } | ForEach-Object { $_.Right.Extent.Text })
}
$diskCalls = @($ast.FindAll({ param($n)
    $n -is [Management.Automation.Language.CommandAst] -and $n.CommandElements[0].Extent.Text -eq '$diskScript'
}, $true) | ForEach-Object { ,@($_.CommandElements | ForEach-Object { $_.Extent.Text }) })
@{defaults=$defaults; assignments=$assignments; routes=$routes; diskCalls=$diskCalls;
  storageAssignments=$storageAssignments; routeFunctionCount=$function.Count; valueAssignmentCount=$valueAssignments.Count;
  routeLoops=$routeLoops; routingBranches=$routingBranches; scheduleFormats=$scheduleFormats; scheduleActions=$scheduleActions
} | ConvertTo-Json -Depth 8 -Compress
"""


@unittest.skipUnless(POWERSHELL, "Windows PowerShell parser required")
class StorageContractTests(unittest.TestCase):
    def parse(self, relative: str, source: str | None = None) -> dict:
        # Production and mutated copies are data for ParseFile only. Never
        # invoke, dot-source, or evaluate any part of the selected source.
        if source is None:
            source = (ROOT / relative).read_text(encoding="utf-8")
        with tempfile.TemporaryDirectory(prefix="storage-contract-", dir=FIXTURES) as temporary:
            path = Path(temporary) / Path(relative).name
            path.write_text(source, encoding="utf-8")
            quoted = str(path).replace("'", "''")
            command = "& {\n" + PARSE + "\n} '" + quoted + "'"
            result = subprocess.run(
                [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", command],
                capture_output=True, text=True, timeout=20,
            )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return json.loads(result.stdout)

    def assert_disk_contract(self, result: dict) -> None:
        self.assertEqual(result["defaults"]["StorageRoot"], STORAGE)
        self.assertEqual(result["storageAssignments"], [
            r"[IO.Path]::GetFullPath($StorageRoot).TrimEnd('\', '/')",
        ], "storage root must consume StorageRoot")
        self.assertEqual(result["routeFunctionCount"], 1, "one routing function required")
        self.assertEqual(result["valueAssignmentCount"], 1, "route table must bind to values")
        self.assertEqual(result["routes"], {
            "CARGO_TARGET_DIR": "$target",
            "CARGO_BUILD_BUILD_DIR": "$target",
            "CARGO_HOME": "$cargoHome",
            "CARGO_INCREMENTAL": "'1'",
            "SCCACHE_DIR": "$sccache",
            "TEMP": "$temporary", "TMP": "$temporary", "TMPDIR": "$temporary",
        })
        for name, directory in (
            ("target", "cargo-target-codeness"), ("cargoHome", "cargo-home"),
            ("sccache", "sccache"), ("temporary", "tmp"), ("control", "workspace-control"),
        ):
            self.assertEqual(result["assignments"]["$" + name], f"Join-Path $storage '{directory}'")
        self.assertEqual(result["routeLoops"], [{
            "variable": "$entry", "source": "$values.GetEnumerator()",
            "writes": [{"receiver": "[Environment]", "member": "SetEnvironmentVariable",
                        "static": True, "arguments": ["$entry.Key", "$entry.Value", "'Process'"]}],
        }], "route values must reach the Process environment")
        self.assertEqual(len(result["routingBranches"]), 1, "routing call must be reachable in the top-level branch")
        branch = result["routingBranches"][0]
        self.assertEqual(" ".join(branch["condition"].split()),
                         "($Initialize -or $RunCargo.Count -gt 0 -or $Clean) -and "
                         "$PSCmdlet.ShouldProcess($storage, 'Route process build/cache/temp environment to managed storage')",
                         "routing call must retain its real activation condition")
        self.assertEqual(branch["statements"], ["Set-StorageEnvironment", "$environmentRouted = $true"],
                         "routing call must precede the routed flag")
        self.assertEqual(len(result["scheduleFormats"]), 1, "one literal schedule format required")
        schedule = result["scheduleFormats"][0]
        self.assertEqual(schedule["operator"], "Format")
        self.assertEqual(schedule["values"], ["$scheduledScript", "$RetentionDays", "$MinFreeGB", "$storage"])
        arguments = schedule["template"].format("fixture-script.ps1", 7, 20, STORAGE)
        self.assertNotRegex(arguments.lower(), r"executionpolicy|bypass", "schedule must respect execution policy")
        self.assertIn('-File "fixture-script.ps1"', arguments)
        self.assertIn(f'-StorageRoot "{STORAGE}"', arguments)
        self.assertEqual(result["scheduleActions"], ["New-ScheduledTaskAction -Execute $shell -Argument $arguments"],
                         "schedule action must consume the checked arguments")

    def test_disk_defaults_and_all_routes_share_the_managed_root(self) -> None:
        self.assert_disk_contract(self.parse("scripts/disk.ps1"))

    def test_disk_contract_rejects_disconnected_and_policy_bypass_mutations(self) -> None:
        source = (ROOT / "scripts/disk.ps1").read_text(encoding="utf-8")
        mutations = (
            ("hardcoded root", "GetFullPath($StorageRoot)", "GetFullPath('C:\\outside')", "storage root"),
            ("unused route table", "$values = @{", "$unused = @{", "route table"),
            ("wrong loop input", "$values.GetEnumerator()", "$unused.GetEnumerator()", "Process environment"),
            ("wrong scope", "$entry.Value, 'Process'", "$entry.Value, 'User'", "Process environment"),
            ("missing writer", "[Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Process')",
             "# removed Process write", "Process environment"),
            ("missing call", "    Set-StorageEnvironment\n", "    # removed routing call\n", "routing call"),
            ("dead call", "    Set-StorageEnvironment\n", "    if ($false) { Set-StorageEnvironment }\n", "routing call"),
            ("schedule bypass", '-WindowStyle Hidden -File "{0}"',
             '-WindowStyle Hidden -ExecutionPolicy Bypass -File "{0}"', "execution policy"),
        )
        for name, old, new, failure in mutations:
            with self.subTest(mutation=name):
                self.assertEqual(source.count(old), 1, "mutation must target one real production fragment")
                result = self.parse("scripts/disk.ps1", source.replace(old, new, 1))
                with self.assertRaisesRegex(AssertionError, failure):
                    self.assert_disk_contract(result)

    def test_regressions_pin_the_same_root_for_every_disk_call(self) -> None:
        result = self.parse("tests/run-regressions.ps1")
        self.assertEqual(result["defaults"]["CacheRoot"], STORAGE + r"\cargo-target-codeness")
        self.assertEqual(result["defaults"]["StorageRoot"], STORAGE)
        self.assertEqual(result["assignments"]["$storage"],
                         r"[IO.Path]::GetFullPath($StorageRoot).TrimEnd('\', '/')")
        self.assertEqual(len(result["diskCalls"]), 3)
        for call in result["diskCalls"]:
            with self.subTest(call=call):
                self.assertIn("-StorageRoot", call)
                self.assertEqual(call[call.index("-StorageRoot") + 1], "$storage")


if __name__ == "__main__":
    unittest.main()
