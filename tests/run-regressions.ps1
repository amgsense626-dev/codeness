# Development-only regression entry point. Never included in the source export.
[CmdletBinding()]
param(
    [switch]$Offline,
    [switch]$SkipRootCheck,
    [switch]$CheckInputsOnly,
    [switch]$RunTuiProbe,
    [string]$CacheRoot = 'E:\claudex\test\cargo-target-codeness',
    [ValidateRange(1, 1048576)][int]$MinFreeGB = 20,
    [ValidateRange(1, 86400)][int]$CommandTimeoutSeconds = 1800,
    [string]$StorageRoot = 'E:\claudex\test'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$variables = @('CARGO_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_HOME', 'CARGO_INCREMENTAL', 'RUSTUP_HOME', 'SCCACHE_DIR', 'TEMP', 'TMP', 'TMPDIR', 'PYTHONPYCACHEPREFIX', 'CODENESS_TEST_LOG_DIR', 'CODENESS_RUNNER_TESTS')
$diskScript = Join-Path $root 'scripts/disk.ps1'
$lease = $null
$saved = @{}
$rustCounts = [ordered]@{ suites = 0; tests = 0; executed = 0; passed = 0; failed = 0; skipped = 0 }
$pythonCounts = [ordered]@{ tests = 0; passed = 0; failures = 0; errors = 0; skipped = 0; executed = 0 }
$commandResults = [Collections.ArrayList]::new()
$excludedSuites = [ordered]@{
    'permission-dispatch' = 'covered-by-root-binary: standalone root-tree manifest is not built separately; the tool_loop::permission_dispatch_regressions:: filter runs via the root codeness binary'
    'windows-clipboard' = 'opt-in: mutates the interactive Windows clipboard only when CODENESS_RUN_NATIVE_CLIPBOARD=1'
}
$runStartedAt = [DateTime]::UtcNow
$runStopwatch = [Diagnostics.Stopwatch]::StartNew()
$runStatus = 'failed'
$runError = $null
$runStorageReady = $false
$runId = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
foreach ($name in $variables) {
    $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}
function Restore-Environment {
    foreach ($name in $variables) {
        $value = $saved[$name]
        if ($null -eq $value) { $value = [NullString]::Value }
        [Environment]::SetEnvironmentVariable($name, $value, 'Process')
    }
}

function Assert-RegularStoragePath([string]$Path, [switch]$File) {
    $absolute = [IO.Path]::GetFullPath($Path)
    $cursor = $absolute
    while ($cursor) {
        if (Test-Path -LiteralPath $cursor) {
            $item = Get-Item -LiteralPath $cursor -Force
            $expectFile = $File -and $cursor -eq $absolute
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 -or
                ($expectFile -and $item.PSIsContainer) -or (-not $expectFile -and -not $item.PSIsContainer)) {
                throw "Regression storage paths must be regular directories/files: $cursor"
            }
        }
        $parent = [IO.Directory]::GetParent($cursor)
        $cursor = if ($null -eq $parent) { $null } else { $parent.FullName }
    }
}

if ([string]::IsNullOrWhiteSpace($StorageRoot) -or $StorageRoot.StartsWith('\\') -or
    -not [IO.Path]::IsPathRooted($StorageRoot) -or $StorageRoot -notmatch '^[A-Za-z]:[\\/]') {
    throw 'StorageRoot must be an absolute local-drive directory.'
}
$storage = [IO.Path]::GetFullPath($StorageRoot).TrimEnd('\', '/')
if ($storage -eq [IO.Path]::GetPathRoot($storage).TrimEnd('\', '/')) {
    throw 'StorageRoot must be a named directory, never a drive root.'
}

# An omitted CacheRoot follows the selected storage root. Keep the historical
# parameter default for callers that inspect/help the script, while allowing a
# custom root without requiring a second path override.
$cacheInput = if ($PSBoundParameters.ContainsKey('CacheRoot')) {
    $CacheRoot
} else {
    Join-Path $storage 'cargo-target-codeness'
}
$cache = [IO.Path]::GetFullPath($cacheInput).TrimEnd('\', '/')
$storageBoundary = $storage + [IO.Path]::DirectorySeparatorChar
if (-not $cache.StartsWith($storageBoundary, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Regression build caches must remain under $storage."
}

function ConvertTo-NativeArgument([string]$Argument) {
    if (-not $Argument.Length -or $Argument -match '[\s"]') {
        $builder = [Text.StringBuilder]::new()
        [void]$builder.Append('"')
        $slashes = 0
        foreach ($character in $Argument.ToCharArray()) {
            if ($character -eq [char]'\') {
                $slashes += 1
                continue
            }
            if ($character -eq [char]'"') {
                [void]$builder.Append([char]'\', (2 * $slashes) + 1)
                [void]$builder.Append([char]'"')
            } else {
                [void]$builder.Append([char]'\', $slashes)
                [void]$builder.Append($character)
            }
            $slashes = 0
        }
        [void]$builder.Append([char]'\', 2 * $slashes)
        [void]$builder.Append('"')
        return $builder.ToString()
    }
    return $Argument
}

function Invoke-NativeCommand([string]$CommandName, [string]$Executable, [string[]]$Arguments,
    [string]$LogPath, [switch]$Loopback) {
    $display = ([IO.Path]::GetFileNameWithoutExtension($Executable) + ' ' + ($Arguments -join ' ')).Trim()
    $record = [ordered]@{
        name = $CommandName
        command = $display
        status = 'running'
        started_at = [DateTime]::UtcNow.ToString('o')
        completed_at = $null
        elapsed_seconds = $null
        timeout_seconds = $CommandTimeoutSeconds
        exit_code = $null
        log = $LogPath
        error = $null
    }
    [void]$script:commandResults.Add($record)
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $Executable
    $start.WorkingDirectory = $root
    $start.Arguments = (($Arguments | ForEach-Object { ConvertTo-NativeArgument $_ }) -join ' ')
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    if ($Loopback) { $start.EnvironmentVariables['NO_PROXY'] = '*' }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $start
    $output = [Text.StringBuilder]::new()
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $timedOut = $false
    $lastProgress = 0
    Write-Host ("[{0}] started; timeout={1}s; log={2}" -f $CommandName, $CommandTimeoutSeconds, $LogPath)
    try {
        if (-not $process.Start()) { throw "Could not start $display" }
        $stdoutTask = $process.StandardOutput.ReadLineAsync()
        $stderrTask = $process.StandardError.ReadLineAsync()
        $stdoutDone = $false
        $stderrDone = $false
        $timeoutKillAt = $null
        while (-not $stdoutDone -or -not $stderrDone -or -not $process.HasExited) {
            if (-not $timedOut -and $watch.Elapsed.TotalSeconds -ge $CommandTimeoutSeconds) {
                $timedOut = $true
                $timeoutKillAt = $watch.Elapsed.TotalSeconds
                try {
                    $taskkill = Get-Command taskkill.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1
                    & $taskkill.Source /PID $process.Id /T /F 2>$null | Out-Null
                } catch {
                    try { if (-not $process.HasExited) { $process.Kill() } } catch { }
                }
                Write-Host ("[{0}] timeout reached at {1:N1}s; terminating process tree." -f $CommandName, $watch.Elapsed.TotalSeconds)
            }
            $madeProgress = $false
            $stdoutBatch = 0
            while (-not $stdoutDone -and $stdoutTask.IsCompleted -and $stdoutBatch -lt 64 -and ($timedOut -or $watch.Elapsed.TotalSeconds -lt $CommandTimeoutSeconds)) {
                $madeProgress = $true
                $stdoutBatch += 1
                $line = $stdoutTask.GetAwaiter().GetResult()
                if ($null -eq $line) { $stdoutDone = $true }
                else {
                    [void]$output.AppendLine($line)
                    Write-Host $line
                    $stdoutTask = $process.StandardOutput.ReadLineAsync()
                }
            }
            $stderrBatch = 0
            while (-not $stderrDone -and $stderrTask.IsCompleted -and $stderrBatch -lt 64 -and ($timedOut -or $watch.Elapsed.TotalSeconds -lt $CommandTimeoutSeconds)) {
                $madeProgress = $true
                $stderrBatch += 1
                $line = $stderrTask.GetAwaiter().GetResult()
                if ($null -eq $line) { $stderrDone = $true }
                else {
                    [void]$output.AppendLine($line)
                    [Console]::Error.WriteLine($line)
                    $stderrTask = $process.StandardError.ReadLineAsync()
                }
            }
            if ($timedOut -and $null -ne $timeoutKillAt -and ($watch.Elapsed.TotalSeconds - $timeoutKillAt) -ge 5) {
                try { if (-not $process.HasExited) { $process.Kill() } } catch { }
                break
            }
            if ($process.HasExited -and $stdoutDone -and $stderrDone) { break }
            if (-not $madeProgress) {
                [void]$process.WaitForExit(50)
            }
            if (-not $timedOut -and $watch.Elapsed.TotalSeconds -ge $lastProgress + 60) {
                $lastProgress = [int]$watch.Elapsed.TotalSeconds
                Write-Host ("[{0}] still running; elapsed={1:N0}s; timeout in {2:N0}s." -f $CommandName, $watch.Elapsed.TotalSeconds, [Math]::Max(0, $CommandTimeoutSeconds - $watch.Elapsed.TotalSeconds))
            }
        }
        if (-not $timedOut) {
            $process.WaitForExit()
        } else {
            [void]$process.WaitForExit(1000)
        }
        $exitCode = if ($process.HasExited) { $process.ExitCode } else { $null }
        $record.exit_code = $exitCode
        [IO.File]::WriteAllText($LogPath, $output.ToString(), [Text.UTF8Encoding]::new($false))
        $watch.Stop()
        $record.completed_at = [DateTime]::UtcNow.ToString('o')
        $record.elapsed_seconds = [Math]::Round($watch.Elapsed.TotalSeconds, 3)
        if ($timedOut) {
            $script:runStatus = 'timed_out'
            $record.status = 'timed_out'
            $record.error = "Command exceeded $CommandTimeoutSeconds seconds."
            throw "$CommandName timed out after $($record.elapsed_seconds)s (limit ${CommandTimeoutSeconds}s). Partial output: $LogPath"
        }
        $record.status = if ($exitCode -eq 0) { 'passed' } else { 'failed' }
        Write-Host ("[{0}] {1}; exit={2}; elapsed={3:N3}s." -f $CommandName, $record.status, $record.exit_code, $record.elapsed_seconds)
        return [PSCustomObject]@{ ExitCode = $exitCode; Record = $record }
    }
    catch {
        if ($record.status -eq 'running') {
            $record.status = 'failed'
            $record.error = $_.Exception.Message
            $record.completed_at = [DateTime]::UtcNow.ToString('o')
            $record.elapsed_seconds = [Math]::Round($watch.Elapsed.TotalSeconds, 3)
            try { [IO.File]::WriteAllText($LogPath, $output.ToString(), [Text.UTF8Encoding]::new($false)) } catch { }
        }
        throw
    }
    finally {
        $watch.Stop()
        $process.Dispose()
    }
}

function Invoke-Cargo([string[]]$CargoArguments, [switch]$Loopback, [string]$LogPath, [string]$CommandName) {
    if ([string]::IsNullOrWhiteSpace($CommandName)) {
        $CommandName = ([IO.Path]::GetFileNameWithoutExtension($LogPath) -replace '^\d+-', '')
    }
    & $diskScript -StorageRoot $storage -CheckOnly -MinFreeGB $MinFreeGB
    New-Item -ItemType File -Force -Path $LogPath | Out-Null
    $result = Invoke-NativeCommand $CommandName $cargoPath $CargoArguments $LogPath -Loopback:$Loopback
    $exitCode = $result.ExitCode
    if ($CargoArguments[0] -eq 'test') {
        $testResults = @(Select-String -LiteralPath $LogPath -Pattern '^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out' | ForEach-Object {
            [PSCustomObject]@{
                Passed = [int]$_.Matches[0].Groups[1].Value
                Failed = [int]$_.Matches[0].Groups[2].Value
                Skipped = [int]$_.Matches[0].Groups[3].Value
            }
        })
        if (-not $testResults.Count) {
            $result.Record.status = 'failed'
            $result.Record.error = 'No recognized Cargo test-result summary.'
            if ($exitCode -ne 0) {
                throw "Cargo failed with exit code $exitCode ($CommandName) and produced no test-result summary. Log: $LogPath"
            }
            throw "Cargo test '$CommandName' produced no recognized test-result summary. Log: $LogPath"
        }
        $suiteExecuted = 0
        foreach ($testResult in $testResults) {
            $suiteExecuted += $testResult.Passed + $testResult.Failed
        }
        if ($suiteExecuted -eq 0) {
            $result.Record.status = 'failed'
            $result.Record.error = 'Cargo test-result summaries reported zero executed tests.'
            throw "Cargo test '$CommandName' executed zero tests. Log: $LogPath"
        }
        $script:rustCounts.suites += 1
        foreach ($testResult in $testResults) {
            $script:rustCounts.passed += $testResult.Passed
            $script:rustCounts.failed += $testResult.Failed
            $script:rustCounts.skipped += $testResult.Skipped
            $script:rustCounts.tests += $testResult.Passed + $testResult.Failed + $testResult.Skipped
            $script:rustCounts.executed += $testResult.Passed + $testResult.Failed
        }
    }
    if ($exitCode -ne 0) {
        $result.Record.status = 'failed'
        $result.Record.error = "Native exit code $exitCode."
        throw "Cargo failed with exit code $exitCode ($CommandName). Log: $LogPath"
    }
}

function Invoke-PythonRegressions([string]$PythonPath, [string]$Arguments, [string]$LogPath) {
    New-Item -ItemType File -Force -Path $LogPath | Out-Null
    $result = Invoke-NativeCommand 'python-regressions' $PythonPath @('-c', $Arguments) $LogPath
    $summary = Select-String -LiteralPath $LogPath -Pattern '^CODENESS_PYTHON_RESULT tests=(\d+) passed=(\d+) failures=(\d+) errors=(\d+) skipped=(\d+) executed=(\d+)$' | Select-Object -Last 1
    if ($null -eq $summary) {
        $result.Record.status = 'failed'
        $result.Record.error = 'No recognized Python regression count summary.'
        throw "Python regression command produced no recognized count summary. Log: $LogPath"
    }
    $groups = $summary.Matches[0].Groups
    $script:pythonCounts.tests = [int]$groups[1].Value
    $script:pythonCounts.passed = [int]$groups[2].Value
    $script:pythonCounts.failures = [int]$groups[3].Value
    $script:pythonCounts.errors = [int]$groups[4].Value
    $script:pythonCounts.skipped = [int]$groups[5].Value
    $script:pythonCounts.executed = [int]$groups[6].Value
    if ($script:pythonCounts.tests -ne ($script:pythonCounts.passed + $script:pythonCounts.failures + $script:pythonCounts.errors + $script:pythonCounts.skipped) -or
        $script:pythonCounts.executed -ne ($script:pythonCounts.passed + $script:pythonCounts.failures + $script:pythonCounts.errors)) {
        $result.Record.status = 'failed'
        $result.Record.error = 'Python regression count summary is inconsistent.'
        throw "Python regression command produced inconsistent counts. Log: $LogPath"
    }
    if ($script:pythonCounts.executed -eq 0) {
        $result.Record.status = 'failed'
        $result.Record.error = 'Python regression summary reported zero executed tests.'
        throw "Python regression command executed zero tests. Log: $LogPath"
    }
    if ($result.ExitCode -ne 0) {
        $result.Record.status = 'failed'
        $result.Record.error = "Native exit code $($result.ExitCode)."
        throw "Python regressions failed with exit code $($result.ExitCode). Log: $LogPath"
    }
}

Push-Location $root
try {
    if ($env:OS -ne 'Windows_NT') { throw 'The CLI and DPAPI tests require Windows.' }
    # A source export intentionally lacks these inputs. Fail closed rather than
    # substituting a successful check for the required package and permission tests.
    $suites = @('token-count', 'persistence', 'streaming-progress', 'mcp-response', 'files-api-status',
        'legacy-sidecar', 'codeness-transaction', 'jq-readonly', 'task-store', 'token-count-response', 'files-metadata-response')
    $overlappingSuites = @($suites | Where-Object { $excludedSuites.Contains($_) })
    if ($overlappingSuites.Count) {
        throw ('Suites cannot be both registered and excluded: ' + ($overlappingSuites -join ', ') + '. No tests passed.')
    }
    $knownSuites = @($suites) + @($excludedSuites.Keys)
    $unregistered = @(foreach ($directory in Get-ChildItem -LiteralPath $PSScriptRoot -Directory -Force) {
        if ($directory.Name -notin $knownSuites -and (Test-Path -LiteralPath (Join-Path $directory.FullName 'Cargo.toml') -PathType Leaf)) {
            $directory.Name
        }
    })
    if ($unregistered.Count) {
        throw ('Unregistered Rust regression suites: ' + ($unregistered -join ', ') + '. No tests passed.')
    }
    $required = @('scripts/disk.ps1', 'scripts/ab_prompt_experiment.py', 'tests/test_regression_runner.py',
        'rust/streaming_tool_executor.rs', 'tests/streaming_progress_regressions.rs',
        'rust/tty/progress_throttle.rs',
        'rust/mcp_claudeai_response.rs', 'rust/mcp/elicitation_validation.rs', 'tests/mcp_response_regressions.rs',
        'rust/files_api.rs', 'tests/files_api_status_regressions.rs',
        'rust/files_metadata_response.rs', 'tests/files_metadata_response_regressions.rs',
        'rust/token_count_response.rs', 'tests/token_count_response_regressions.rs',
        'rust/tools/task_store.rs', 'rust/tools/json_ordered.rs', 'rust/tools/ordered_json.rs',
        'rust/tools/team.rs', 'rust/words.rs', 'tests/task-store/team_create.rs',
        'rust/main.rs', 'rust/permissions.rs', 'rust/workspace_trust.rs',
        'rust/cli_args.rs', 'rust/auth.rs', 'rust/file_history.rs', 'rust/validation.rs',
        'rust/permission_updates.rs', 'rust/subagent_runner.rs', 'rust/session.rs',
        'rust/tty/live_controls.rs', 'rust/async_host.rs', 'rust/tty.rs',
        'rust/tty/busy_command_tests.rs', 'rust/tty/live_band_layout.rs',
        'tests/corrupted_config_backup_regressions.rs',
        'tests/historical_credential_backup_regressions.rs',
        'tests/protected_custom_credential_read_regressions.rs',
        'rust/tools/file_tools.rs',
        'rust/remote_transport.rs', 'tests/remote_transport_regressions.rs',
        'rust/upstream_proxy.rs', 'tests/upstream_proxy_deadline_regressions.rs',
        'rust/session_jsonl.rs', 'tests/session-import/regressions.rs',
        'rust/api.rs', 'rust/transport_deadline.rs', 'rust/proxy_bypass.rs', 'rust/mtls.rs',
        'rust/permission_rules.rs', 'rust/subprocess_env.rs', 'rust/security.rs', 'rust/hooks.rs',
        'rust/worktree_git.rs', 'rust/tools/worktree_safety.rs', 'tests/worktree-session/harness.rs',
        'rust/mcp/legacy.rs', 'rust/tty/ui/design.rs', 'rust/tty/terminal_input_mode.rs',
        'rust/command_history/mod.rs', 'rust/command_history/tests.rs',
        'rust/git_operation.rs', 'rust/providers.rs',
        'rust/tools/lsp_tool.rs', 'rust/tools/lsp_tool/formatters.rs',
        'rust/tools/lsp_tool/discovery_tests.rs', 'rust/tools/lsp_tool/tests.rs',
        'rust/tool_loop.rs', 'tests/permission-dispatch/regressions.rs',
        'rust/legacy_sidecar.rs', 'tests/legacy_sidecar_regressions.rs',
        'rust/codeness_config.rs', 'tests/codeness_transaction_regressions.rs',
        'rust/legacy_config.rs', 'tests/legacy_config_import_regressions.rs',
        'rust/native_installer.rs', 'tests/native_installer_update_regressions.rs',
        'rust/windows_process.rs', 'rust/pty.rs', 'tests/windows_process_regressions.rs',
        'tests/persistence/pty_regressions.rs',
        'rust/provider_types.rs', 'rust/custom_api_storage.rs',
        'rust/tools/bash_security.rs', 'rust/tools/bash_security_corpus.rs', 'rust/tools/bash_semantics.rs',
        'rust/permission_mode.rs',
        'rust/tools/powershell_mode_validation.rs', 'rust/tools/powershell_path_validation.rs',
        'rust/output_styles.rs', 'rust/config.rs', 'rust/tools/workspace.rs',
        'rust/tools/path_validation.rs', 'rust/tools/readonly_validation.rs',
        'tests/jq-readonly/regressions.rs', 'tests/jq-readonly/powershell_permission_regressions.rs',
        'tests/jq-readonly/README.md')
    foreach ($suite in $suites) {
        foreach ($file in @('Cargo.toml', 'Cargo.lock', 'harness.rs')) {
            $required += "tests/$suite/$file"
        }
    }
    foreach ($module in @('token_count', 'bootstrap_response', 'config_transaction', 'credential_document', 'fs_atomic', 'startup_settings', 'tip_persistence')) {
        $required += "rust/$module.rs"
        $test = if ($module -eq 'fs_atomic') { 'atomic_write' } else { $module }
        $required += "tests/${test}_regressions.rs"
    }
    $required += @('Cargo.toml', 'Cargo.lock')
    $missing = @($required | Where-Object { -not (Test-Path -LiteralPath (Join-Path $root $_) -PathType Leaf) })
    if ($missing.Count) {
        throw ('Development regression inputs missing: ' + ($missing -join ', ') + '. Source-only trees cannot run this gate; provision a complete development checkout. No tests passed.')
    }
    # File presence alone cannot detect a stale harness/leaf that never loads
    # the new regressions. This is a wiring preflight, not behavioral evidence.
    $wiring = @(
        @{Path='tests/token-count/harness.rs'; Target='../../rust/token_count.rs'; Module='token_count'},
        @{Path='tests/token-count/harness.rs'; Target='../../rust/bootstrap_response.rs'; Module='bootstrap_response'},
        @{Path='rust/token_count.rs'; Target='../tests/token_count_regressions.rs'; Module='tests'},
        @{Path='rust/bootstrap_response.rs'; Target='../tests/bootstrap_response_regressions.rs'; Module='tests'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/config_transaction.rs'; Module='config_transaction'},
        @{Path='rust/config_transaction.rs'; Target='../tests/config_transaction_regressions.rs'; Module='tests'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/credential_document.rs'; Module='credential_document'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/jsonc.rs'; Module='jsonc'},
        @{Path='rust/credential_document.rs'; Target='../tests/credential_document_regressions.rs'; Module='tests'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/fs_atomic.rs'; Module='fs_atomic'},
        @{Path='rust/fs_atomic.rs'; Target='../tests/atomic_write_regressions.rs'; Module='tests'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/security.rs'; Module='security'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/startup_settings.rs'; Module='startup_settings'},
        @{Path='rust/startup_settings.rs'; Target='../tests/startup_settings_regressions.rs'; Module='tests'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/tip_persistence.rs'; Module='tip_persistence'},
        @{Path='rust/tip_persistence.rs'; Target='../tests/tip_persistence_regressions.rs'; Module='tests'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/native_installer.rs'; Module='native_installer'},
        @{Path='rust/native_installer.rs'; Target='../tests/native_installer_update_regressions.rs'; Module='update_regressions'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/windows_process.rs'; Module='windows_process'},
        @{Path='rust/windows_process.rs'; Target='../tests/windows_process_regressions.rs'; Module='tests'},
        @{Path='rust/windows_process.rs'; Target='subprocess_env.rs'; Module='subprocess_env'},
        @{Path='tests/persistence/harness.rs'; Target='../../rust/pty.rs'; Module='pty'},
        @{Path='tests/persistence/harness.rs'; Target='pty_regressions.rs'; Module='pty_regressions'},
        @{Path='rust/config.rs'; Target='../tests/corrupted_config_backup_regressions.rs'; Module='corrupted_config_backup_regressions'},
        @{Path='rust/auth.rs'; Target='../tests/historical_credential_backup_regressions.rs'; Module='historical_credential_backup_regressions'},
        @{Path='rust/auth.rs'; Target='../tests/protected_custom_credential_read_regressions.rs'; Module='protected_custom_credential_read_regressions'},
        @{Path='rust/tty/busy_command_tests.rs'; Target='automatic'; Module='busy_command_tests'},
        @{Path='tests/streaming-progress/harness.rs'; Target='../../rust/tty/progress_throttle.rs'; Module='progress_throttle'},
        @{Path='tests/streaming-progress/harness.rs'; Target='../../rust/streaming_tool_executor.rs'; Module='streaming_tool_executor'},
        @{Path='rust/streaming_tool_executor.rs'; Target='../tests/streaming_progress_regressions.rs'; Module='streaming_progress_regressions'},
        @{Path='tests/mcp-response/harness.rs'; Target='../../rust/mcp_claudeai_response.rs'; Module='mcp_claudeai_response'},
        @{Path='tests/mcp-response/harness.rs'; Target='../../rust/mcp/elicitation_validation.rs'; Module='elicitation_validation'},
        @{Path='rust/mcp_claudeai_response.rs'; Target='../tests/mcp_response_regressions.rs'; Module='tests'},
        @{Path='tests/files-api-status/harness.rs'; Target='../../rust/files_api.rs'; Module='files_api'},
        @{Path='rust/files_api.rs'; Target='../tests/files_api_status_regressions.rs'; Module='status_regressions'},
        @{Path='tests/files-metadata-response/harness.rs'; Target='../../rust/files_metadata_response.rs'; Module='files_metadata_response'},
        @{Path='rust/files_metadata_response.rs'; Target='../tests/files_metadata_response_regressions.rs'; Module='regressions'},
        @{Path='tests/token-count-response/harness.rs'; Target='../../rust/token_count_response.rs'; Module='token_count_response'},
        @{Path='rust/token_count_response.rs'; Target='../tests/token_count_response_regressions.rs'; Module='tests'},
        @{Path='tests/task-store/harness.rs'; Target='../../rust/tools/task_store.rs'; Module='task_store'},
        @{Path='tests/task-store/harness.rs'; Target='../../rust/tools/team.rs'; Module='team'},
        @{Path='tests/task-store/harness.rs'; Target='../../rust/words.rs'; Module='words'},
        @{Path='tests/task-store/harness.rs'; Target='../../rust/fs_atomic.rs'; Module='fs_atomic'},
        @{Path='tests/task-store/harness.rs'; Target='../../rust/tools/json_ordered.rs'; Module='json_ordered'},
        @{Path='tests/task-store/harness.rs'; Target='../../rust/tools/ordered_json.rs'; Module='ordered_json'},
        @{Path='tests/task-store/harness.rs'; Target='team_create.rs'; Module='team_create'},
        @{Path='tests/legacy-sidecar/harness.rs'; Target='../../rust/legacy_sidecar.rs'; Module='legacy_sidecar'},
        @{Path='rust/legacy_sidecar.rs'; Target='../tests/legacy_sidecar_regressions.rs'; Module='tests'},
        @{Path='tests/codeness-transaction/harness.rs'; Target='../../rust/codeness_config.rs'; Module='codeness_config'},
        @{Path='tests/codeness-transaction/harness.rs'; Target='../../rust/custom_api_storage.rs'; Module='custom_api_storage'},
        @{Path='tests/codeness-transaction/harness.rs'; Target='../../rust/provider_types.rs'; Module='provider_types'},
        @{Path='rust/legacy_config.rs'; Target='legacy_sidecar.rs'; Module='sidecar'},
        @{Path='rust/codeness_config.rs'; Target='../tests/codeness_transaction_regressions.rs'; Module='transaction_regressions'},
        @{Path='tests/codeness-transaction/harness.rs'; Target='../../rust/legacy_config.rs'; Module='legacy_config'},
        @{Path='tests/codeness-transaction/harness.rs'; Target='../legacy_config_import_regressions.rs'; Module='legacy_config_import_regressions'},
        @{Path='tests/jq-readonly/harness.rs'; Target='../../rust/tools/bash_security.rs'; Module='bash_security'},
        @{Path='rust/tools/bash_security.rs'; Target='bash_security_corpus.rs'; Module='corpus'},
        @{Path='tests/jq-readonly/harness.rs'; Target='../../rust/tools/bash_semantics.rs'; Module='bash_semantics'},
        @{Path='tests/jq-readonly/harness.rs'; Target='../../rust/tools/path_validation.rs'; Module='path_validation'},
        @{Path='tests/jq-readonly/harness.rs'; Target='../../rust/tools/readonly_validation.rs'; Module='readonly_validation'},
        @{Path='tests/jq-readonly/harness.rs'; Target='../../rust/permission_mode.rs'; Module='permission_mode'},
        @{Path='tests/jq-readonly/harness.rs'; Target='../../../rust/tools/powershell_mode_validation.rs'; Module='powershell_mode_validation'},
        @{Path='tests/jq-readonly/harness.rs'; Target='../../../rust/tools/powershell_path_validation.rs'; Module='powershell_path_validation'},
        @{Path='tests/jq-readonly/harness.rs'; Target='regressions.rs'; Module='regressions'},
        @{Path='tests/jq-readonly/harness.rs'; Target='powershell_permission_regressions.rs'; Module='powershell_permission_regressions'},
        @{Path='rust/tool_loop.rs'; Target='../tests/permission-dispatch/regressions.rs'; Module='permission_dispatch_regressions'},
        @{Path='rust/tools/lsp_tool.rs'; Target='lsp_tool/formatters.rs'; Module='formatters'},
        @{Path='rust/tools/lsp_tool.rs'; Target='lsp_tool/discovery_tests.rs'; Module='discovery_tests'},
        @{Path='rust/tools/lsp_tool.rs'; Target='lsp_tool/tests.rs'; Module='tests'},
        @{Path='rust/remote_transport.rs'; Target='../tests/remote_transport_regressions.rs'; Module='tests'},
        @{Path='tests/remote_transport_regressions.rs'; Target='../rust/mtls.rs'; Module='mtls'},
        @{Path='rust/upstream_proxy.rs'; Target='../tests/upstream_proxy_deadline_regressions.rs'; Module='tests'},
        @{Path='rust/session_jsonl.rs'; Target='../tests/session-import/regressions.rs'; Module='import_regressions'},
        @{Path='tests/worktree-session/harness.rs'; Target='../../rust/worktree_git.rs'; Module='worktree_git'},
        @{Path='tests/worktree-session/harness.rs'; Target='../../rust/tools/worktree_safety.rs'; Module='worktree_safety'}
    )
    foreach ($entry in $wiring) {
        $declaration = '#[path = "' + $entry.Target + '"]'
        $pattern = if ($entry.Target -eq 'automatic') {
            '(?m)^\s*(?:#\[[^]]+\]\s*)*mod\s+' + [regex]::Escape($entry.Module) + '\s*;'
        } else {
            '(?m)^\s*' + [regex]::Escape($declaration) + '\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+' + [regex]::Escape($entry.Module) + '\s*;'
        }
        $wiringSource = if ($entry.Target -eq 'automatic') {
            Get-Content -LiteralPath (Join-Path $root 'rust/tty.rs') -Raw
        } else {
            Get-Content -LiteralPath (Join-Path $root $entry.Path) -Raw
        }
        if ($wiringSource -notmatch $pattern) {
            throw "Development regression wiring missing: $($entry.Path) -> $($entry.Target). No tests passed."
        }
    }
    if ($CheckInputsOnly) {
        Write-Host 'Development inputs present; no tests were run.'
        return
    }
    # Resolve native tools explicitly: a PowerShell alias/function must not turn
    # the gate green without executing Cargo or the Python test process.
    $cargoPath = (Get-Command cargo -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $pythonPath = (Get-Command python -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    Assert-RegularStoragePath $cache
    $cargoHome = Join-Path $storage 'cargo-home'
    $rustupHome = Join-Path $storage 'rustup-home'
    $sccache = Join-Path $storage 'sccache'
    $temporary = Join-Path $storage 'tmp/opencode'
    $pythonCache = Join-Path $storage 'tmp/pycache'
    $logRoot = Join-Path $storage "logs/regressions/$runId"
    $lockPath = Join-Path $storage 'workspace-control/storage.lock'
    foreach ($path in @($cache, $cargoHome, $rustupHome, $sccache, $temporary, $pythonCache, $logRoot)) {
        Assert-RegularStoragePath $path
    }
    Assert-RegularStoragePath $lockPath -File
    & $diskScript -StorageRoot $storage -Initialize -CheckOnly -MinFreeGB $MinFreeGB
    foreach ($path in @($temporary, $pythonCache, $logRoot)) {
        New-Item -ItemType Directory -Force $path | Out-Null
        Assert-RegularStoragePath $path
    }
    foreach ($path in @($cargoHome, $rustupHome, $sccache, $cache)) {
        New-Item -ItemType Directory -Force $path | Out-Null
        Assert-RegularStoragePath $path
    }
    $runStorageReady = $true
    Assert-RegularStoragePath $lockPath -File
    $env:CARGO_HOME = $cargoHome
    $env:RUSTUP_HOME = $rustupHome
    $env:SCCACHE_DIR = $sccache
    $env:TEMP = $temporary
    $env:TMP = $env:TEMP
    $env:TMPDIR = $env:TEMP
    $env:PYTHONPYCACHEPREFIX = $pythonCache
    $env:CODENESS_TEST_LOG_DIR = $logRoot
    $lease = [IO.File]::Open($lockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::ReadWrite)
    # All suites, focused root filters, and the root check reuse one target.
    $env:CARGO_TARGET_DIR = $cache
    $env:CARGO_BUILD_BUILD_DIR = $cache
    $env:CARGO_INCREMENTAL = '1'
    New-Item -ItemType Directory -Force $cache | Out-Null
    $flags = @('--locked')
    if ($Offline) { $flags += '--offline' }
    $suiteIndex = 0
    foreach ($suite in $suites) {
        $suiteIndex += 1
        $arguments = @('test') + $flags + @('--manifest-path', "tests/$suite/Cargo.toml")
        $loopback = $suite -in @('files-api-status', 'files-metadata-response')
        $logPath = Join-Path $logRoot ('{0:D2}-{1}.log' -f $suiteIndex, $suite)
        Invoke-Cargo $arguments -Loopback:$loopback -LogPath $logPath -CommandName $suite
    }
    $permissionLog = Join-Path $logRoot '12-permissions.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'permissions::')) -LogPath $permissionLog
    $permissionDispatchLog = Join-Path $logRoot '13-permission-dispatch.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tool_loop::permission_dispatch_regressions::')) -LogPath $permissionDispatchLog
    $providerRecoveryLog = Join-Path $logRoot '14-provider-recovery.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'config::startup_global_config_tests::')) -LogPath $providerRecoveryLog
    $providerTransactionLog = Join-Path $logRoot '15-provider-transactions.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'config::codeness_config::transaction_regressions::')) -LogPath $providerTransactionLog
    $apiErrorLog = Join-Path $logRoot '16-api-error-invariants.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'api_error_invariant_regressions::')) -LogPath $apiErrorLog
    $configValidationLog = Join-Path $logRoot '17-config-validation.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'config_validation_property_tests::')) -LogPath $configValidationLog
    $agentAccessLog = Join-Path $logRoot '18-agent-access-mode.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'agents::access_mode_tests::')) -LogPath $agentAccessLog
    $subagentAccessLog = Join-Path $logRoot '19-subagent-access-mode.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'subagent_runner::access_mode_tests::')) -LogPath $subagentAccessLog
    $systemPromptLog = Join-Path $logRoot '20-system-prompt.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'system_prompt::tests::')) -LogPath $systemPromptLog
    $promptMemoryLog = Join-Path $logRoot '21-prompt-memory.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'prompt_memory::tests::')) -LogPath $promptMemoryLog
    $skillLoaderLog = Join-Path $logRoot '22-skill-loader.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::skill::tests::')) -LogPath $skillLoaderLog
    $filesystemLog = Join-Path $logRoot '23-filesystem-operations.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'fs_operations::bounded_read_regressions::')) -LogPath $filesystemLog
    $formatPropertyLog = Join-Path $logRoot '24-format-property.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'format::focused_property_tests::')) -LogPath $formatPropertyLog
    $agentFileLog = Join-Path $logRoot '25-agent-file-boundaries.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'agents_file::tests::')) -LogPath $agentFileLog
    $agentHealthLog = Join-Path $logRoot '26-agent-health.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'agent_health::tests::')) -LogPath $agentHealthLog
    $agentSummaryLog = Join-Path $logRoot '27-agent-summary.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'agent_summary::incomplete_tool_call_tests::')) -LogPath $agentSummaryLog
    $deploymentLimitsLog = Join-Path $logRoot '28-deployment-limits.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'deployment_limits::tests::')) -LogPath $deploymentLimitsLog
    $slashPromptLog = Join-Path $logRoot '29-slash-prompt.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'slash::prompt_command_tests::')) -LogPath $slashPromptLog
    $mcpElicitationLog = Join-Path $logRoot '30-mcp-elicitation-error.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'mcp::legacy::tests::invalid_elicitation_request_uses_invalid_params_code')) -LogPath $mcpElicitationLog
    $powerShellCorpusLog = Join-Path $logRoot '31-powershell-readonly-corpus.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::powershell_readonly_corpus_tests::')) -LogPath $powerShellCorpusLog
    $cliArgsHelpLog = Join-Path $logRoot '32-cli-args-help-prefix.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'cli_args::help_request_prefix_tests::commander_help_and_version_scan_order_is_preserved')) -LogPath $cliArgsHelpLog
    $authHardeningLog = Join-Path $logRoot '33-auth-http-secret-hardening.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'auth::auth_http_and_secret_hardening_tests::')) -LogPath $authHardeningLog
    $fileHistoryLog = Join-Path $logRoot '34-file-history.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'file_history::tests::')) -LogPath $fileHistoryLog
    $mcpParserLog = Join-Path $logRoot '35-mcp-serve-parser.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'mcp::legacy::tests::parse_serve_line_classifies_json_rpc_envelopes')) -LogPath $mcpParserLog
    $streamCursorLog = Join-Path $logRoot '36-tty-stream-cursor.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::ui::design::stream_cursor_tests::')) -LogPath $streamCursorLog
    $settingSourcesLog = Join-Path $logRoot '37-validation-setting-sources.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'validation::eager_setting_sources_tests::')) -LogPath $settingSourcesLog
    $pasteLeaseLog = Join-Path $logRoot '38-tty-paste-lease.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::terminal_input_mode::tests::nested_paste_owners_only_enable_once_and_disable_after_final_release')) -LogPath $pasteLeaseLog
    $pasteRestoreLog = Join-Path $logRoot '39-tty-paste-restore.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::terminal_input_mode::tests::failed_final_paste_restore_is_retried_before_new_owner_enables')) -LogPath $pasteRestoreLog
    $outputStyleLog = Join-Path $logRoot '40-output-style-schema.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'output_styles::builtin_style_tests::')) -LogPath $outputStyleLog
    $readmeProviderLog = Join-Path $logRoot '41-readme-provider-example.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'config::readme_provider_example_tests::')) -LogPath $readmeProviderLog
    $workspaceReadLog = Join-Path $logRoot '42-workspace-read-dedup.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::workspace::read_dedup_metadata_tests::')) -LogPath $workspaceReadLog
    $pasteUnwindLog = Join-Path $logRoot '43-tty-paste-unwind.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::terminal_input_mode::tests::failed_initial_paste_enable_retries_failed_unwind_before_acquiring')) -LogPath $pasteUnwindLog
    $pasteGuardLog = Join-Path $logRoot '44-tty-paste-guard.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::terminal_input_mode::tests::paste_guard_suspend_and_resume_leave_lease_count_for_final_drop')) -LogPath $pasteGuardLog
    $commandHistoryLog = Join-Path $logRoot '45-command-history.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'command_history::tests::')) -LogPath $commandHistoryLog
    $lspToolLog = Join-Path $logRoot '46-lsp-tool.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::lsp_tool::')) -LogPath $lspToolLog
    $gitOperationLog = Join-Path $logRoot '47-git-operation-pattern-cache.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'git_operation::cached_command_pattern_tests::')) -LogPath $gitOperationLog
    $providerErrorEnvelopeLog = Join-Path $logRoot '48-provider-error-envelope.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'api::providers::provider_error_envelope_tests::')) -LogPath $providerErrorEnvelopeLog
    $authHelperSnapshotLog = Join-Path $logRoot '49-auth-helper-snapshot.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'auth::api_key_helper_snapshot_tests::')) -LogPath $authHelperSnapshotLog
    $permissionUpdateLog = Join-Path $logRoot '50-permission-updates.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'permission_updates::tests::')) -LogPath $permissionUpdateLog
    $postToolSettlementLog = Join-Path $logRoot '51-post-tool-settlement.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'api::subagent_runner::post_tool_settlement_tests::')) -LogPath $postToolSettlementLog
    $sessionRevisionLog = Join-Path $logRoot '52-session-store-revision.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'session::session_store_revision_tests::')) -LogPath $sessionRevisionLog
    $workspaceSymlinkLog = Join-Path $logRoot '53-workspace-dangling-symlink.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::workspace::dangling_symlink_resolution_tests::')) -LogPath $workspaceSymlinkLog
    $writeSymlinkLog = Join-Path $logRoot '54-write-dangling-symlink.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::file_tools::dangling_symlink_write_tests::')) -LogPath $writeSymlinkLog
    $remoteTransportLog = Join-Path $logRoot '55-remote-transport.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'remote_transport::tests::')) -LogPath $remoteTransportLog
    $upstreamProxyLog = Join-Path $logRoot '56-upstream-proxy-deadline.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'upstream_proxy::tests::')) -LogPath $upstreamProxyLog
    $sessionImportLog = Join-Path $logRoot '57-session-import.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'session_jsonl::import_regressions::')) -LogPath $sessionImportLog
    $permissionRuleCacheLog = Join-Path $logRoot '58-permission-rule-cache.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'permission_rules::compiled_regex_cache_tests::')) -LogPath $permissionRuleCacheLog
    $worktreeGitLog = Join-Path $logRoot '59-worktree-git.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'worktree_git::tests::')) -LogPath $worktreeGitLog
    $workspaceSnapshotLog = Join-Path $logRoot '60-workspace-read-snapshot.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::workspace::read_snapshot_existence_tests::')) -LogPath $workspaceSnapshotLog
    $subprocessEnvironmentLog = Join-Path $logRoot '61-subprocess-inheritance.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'lifecycle::windows_process::subprocess_env::inheritance_tests::')) -LogPath $subprocessEnvironmentLog
    $hookExecutionPolicyLog = Join-Path $logRoot '62-hook-execution-policy.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'hooks::tests::execution_policy_filters_provenance_before_command_deduplication')) -LogPath $hookExecutionPolicyLog
    $mcpStdioScopeLog = Join-Path $logRoot '63-mcp-stdio-scope.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'mcp::legacy::tests::stdio_scope_uses_attached_provenance_and_source_kind')) -LogPath $mcpStdioScopeLog
    $sseOverloadLog = Join-Path $logRoot '64-sse-overload-frame.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'api::sse_overload_frame_tests::')) -LogPath $sseOverloadLog
    $storedOAuthLog = Join-Path $logRoot '65-stored-oauth-base-url.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'auth::stored_oauth_base_url_tests::')) -LogPath $storedOAuthLog
    $oauthFileLimitLog = Join-Path $logRoot '66-oauth-file-limit.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'config::oauth_file_limit_tests::')) -LogPath $oauthFileLimitLog
    $hostPermissionUpdateLog = Join-Path $logRoot '67-host-permission-updates.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'host_permission_update_tests::')) -LogPath $hostPermissionUpdateLog
    $sessionEntryKindLog = Join-Path $logRoot '68-session-entry-kind.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'session_jsonl::tests::unknown_entry_kinds_round_trip_deterministic_generated_strings')) -LogPath $sessionEntryKindLog
    $mcpProtocolVersionLog = Join-Path $logRoot '69-mcp-protocol-version.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'mcp::legacy::tests::negotiated_protocol_version_accepts_only_supported_strings')) -LogPath $mcpProtocolVersionLog
    $permissionRuleParsingLog = Join-Path $logRoot '70-permission-rule-parsing.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'permission_rules::parsing_tests::')) -LogPath $permissionRuleParsingLog
    $startupEnvironmentLog = Join-Path $logRoot '71-startup-environment-guard.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'startup_environment::tests::guard_restores_captured_environment_values')) -LogPath $startupEnvironmentLog
    $remoteRetryContractLog = Join-Path $logRoot '72-remote-retry-contract.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'remote_transport::retry_contract_tests::')) -LogPath $remoteRetryContractLog
    $computerUseCleanupLog = Join-Path $logRoot '73-computer-use-cleanup.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'computer_use::executor::failure_cleanup_tests::')) -LogPath $computerUseCleanupLog
    $clipboardSequenceLog = Join-Path $logRoot '74-tty-clipboard-sequence.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::clipboard::tests::')) -LogPath $clipboardSequenceLog
    $worktreePromptLog = Join-Path $logRoot '75-worktree-prompt-contract.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::worktree_session::prompt_contract_tests::')) -LogPath $worktreePromptLog
    $toolSchemaInventoryLog = Join-Path $logRoot '76-tool-schema-description-inventory.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tools::schema_description_inventory_tests::advertised_tool_schema_descriptions_have_stable_inventory_keys')) -LogPath $toolSchemaInventoryLog
    $securityReviewExpansionLog = Join-Path $logRoot '77-security-review-git-expansion.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'command_registry::review_prompt_tests::security_review_prompt_expands_local_git_evidence')) -LogPath $securityReviewExpansionLog
    $boundedCredentialReaderLog = Join-Path $logRoot '78-auth-bounded-credential-reader.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'auth::oauth_persistence_size_tests::bounded_credential_reader_')) -LogPath $boundedCredentialReaderLog
    $dibLayoutPropertyLog = Join-Path $logRoot '79-image-paste-dib-layout-property.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'image_paste::tests::dib_layout_property_matches_u128_oracle')) -LogPath $dibLayoutPropertyLog
    $credentialMarkerPropertyLog = Join-Path $logRoot '80-security-credential-marker-property.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'security::tests::generated_credential_markers_are_case_and_separator_insensitive')) -LogPath $credentialMarkerPropertyLog
    $promptMemoryRootLog = Join-Path $logRoot '81-prompt-memory-write-root.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'prompt_memory::tests::')) -LogPath $promptMemoryRootLog
    $corruptedBackupLog = Join-Path $logRoot '82-corrupted-config-backup.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'config::corrupted_config_backup_regressions::')) -LogPath $corruptedBackupLog
    $historicalBackupLog = Join-Path $logRoot '83-historical-credential-backup.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'auth::historical_credential_backup_regressions::')) -LogPath $historicalBackupLog
    $protectedCredentialLog = Join-Path $logRoot '84-protected-custom-credential.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'auth::protected_custom_credential_read_regressions::')) -LogPath $protectedCredentialLog
    $asyncHostLog = Join-Path $logRoot '85-async-host.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'async_host::tests::')) -LogPath $asyncHostLog
    $workerContextLog = Join-Path $logRoot '86-worker-context.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'interactive_worker_context_tests::')) -LogPath $workerContextLog
    $busyCommandLog = Join-Path $logRoot '87-busy-commands.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::busy_command_tests::')) -LogPath $busyCommandLog
    $liveBandLog = Join-Path $logRoot '88-live-band-layout.log'
    Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tty::live_band_layout::reasoning_layout_tests::')) -LogPath $liveBandLog
    if ($RunTuiProbe) {
        if ([string]::IsNullOrWhiteSpace($env:CODENESS_TUI_PROBE_EXE)) {
            throw '-RunTuiProbe requires CODENESS_TUI_PROBE_EXE to name the final executable under test. The probe uses the current user configuration and may send a model request.'
        }
        $probeExecutable = (Get-Item -LiteralPath $env:CODENESS_TUI_PROBE_EXE -ErrorAction Stop).FullName
        if ($probeExecutable -ne $env:CODENESS_TUI_PROBE_EXE) {
            $env:CODENESS_TUI_PROBE_EXE = $probeExecutable
        }
        $tuiProbeLog = Join-Path $logRoot '89-manual-tui-probe.log'
        $savedCommandTimeout = $CommandTimeoutSeconds
        try {
            $CommandTimeoutSeconds = [Math]::Min($CommandTimeoutSeconds, 90)
            Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'pty::tests::manual_tui_probe', '--', '--nocapture', '--test-threads=1')) -LogPath $tuiProbeLog
        }
        finally {
            $CommandTimeoutSeconds = $savedCommandTimeout
        }
    }
    if (-not $SkipRootCheck) {
        $logPath = Join-Path $logRoot "$(if ($RunTuiProbe) { '90' } else { '89' })-root-cargo-check.log"
        Invoke-Cargo (@('check') + $flags + @('--all-features', '--lib', '--bins')) -LogPath $logPath -CommandName 'root-cargo-check'
    }
    & $diskScript -StorageRoot $storage -CheckOnly -MinFreeGB $MinFreeGB
    # unittest's CLI exits zero for empty, entirely skipped, or mixed pass+skip
    # suites. Only listed symlink/junction capability skips are allowed, and at
    # least one test must execute. Keep discovery and execution in one native
    # process so its failure code cannot be lost between commands.
    $pythonTests = "import sys, unittest; suite = unittest.defaultTestLoader.discover('tests', pattern='test_*.py'); suite.countTestCases() or sys.exit('No development Python tests discovered.'); result = unittest.TextTestRunner(verbosity=2).run(suite); optional_symlink_skips = {'test_agent_text_tools.OutputPathTests.test_output_rejects_symbolic_link_leaf', 'test_agent_text_tools.OutputPathTests.test_output_rejects_symbolic_link_parent', 'test_export_source.LinkProtectionTests.test_symlinked_source_file_is_rejected', 'test_export_source.LinkProtectionTests.test_source_input_below_link_or_reparse_point_is_rejected', 'test_export_source.LinkProtectionTests.test_destination_below_link_or_reparse_point_is_rejected'}; link_skip_reasons = ('symbolic links unavailable:', 'cannot create a test symlink:', 'cannot create a test junction:'); unexpected_skips = [test.id() for test, reason in result.skipped if test.id() not in optional_symlink_skips or not reason.startswith(link_skip_reasons)]; unexpected_skips and print('Unexpected Python test skips:', unexpected_skips, file=sys.stderr); skipped = len(result.skipped); failures = len(result.failures); errors = len(result.errors); passed = result.testsRun - skipped - failures - errors; print(f'CODENESS_PYTHON_RESULT tests={result.testsRun} passed={passed} failures={failures} errors={errors} skipped={skipped} executed={result.testsRun - skipped}'); sys.exit(0 if result.wasSuccessful() and result.testsRun > skipped and not unexpected_skips else 1)"
    $pythonLog = Join-Path $logRoot "$(if ($RunTuiProbe) { '91' } else { '90' })-python-regressions.log"
    $env:CODENESS_RUNNER_TESTS = '1'
    Invoke-PythonRegressions $pythonPath $pythonTests $pythonLog
    $runStatus = 'passed'
    Write-Host ("Regression summary: Rust $($rustCounts.executed) executed ($($rustCounts.passed) passed, $($rustCounts.failed) failed), $($rustCounts.skipped) ignored across $($rustCounts.suites) suites; Python $($pythonCounts.executed) executed ($($pythonCounts.passed) passed, $($pythonCounts.failures + $pythonCounts.errors) failed), $($pythonCounts.skipped) skipped.")
    Write-Host "Detailed output and summary are saved under $logRoot."
    Write-Host 'All requested development regressions passed.'
}
catch {
    $runError = $_.Exception.Message
    throw
}
finally {
    try {
        if ($runStorageReady -and $env:CODENESS_TEST_LOG_DIR -and $env:CODENESS_TEST_LOG_DIR.StartsWith($storageBoundary, [StringComparison]::OrdinalIgnoreCase)) {
            $commit = $null
            $gitPath = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($null -ne $gitPath) {
                $commitOutput = @(& $gitPath.Source -C $root rev-parse HEAD 2>$null)
                if ($LASTEXITCODE -eq 0 -and $commitOutput.Count) {
                    $commit = $commitOutput[0].Trim()
                }
            }
            $runStopwatch.Stop()
            $timedOutCommand = $null
            foreach ($entry in $commandResults) {
                if ($entry.status -eq 'timed_out') {
                    $timedOutCommand = $entry.name
                    break
                }
            }
            $summary = [ordered]@{
                schema_version = 1
                run_id = $runId
                status = $runStatus
                started_at = $runStartedAt.ToString('o')
                completed_at = [DateTime]::UtcNow.ToString('o')
                elapsed_seconds = [Math]::Round($runStopwatch.Elapsed.TotalSeconds, 3)
                command_timeout_seconds = $CommandTimeoutSeconds
                timed_out_command = $timedOutCommand
                failure_reason = $runError
                commit = $commit
                rust = $rustCounts
                python = $pythonCounts
                excluded_suites = $excludedSuites
                commands = @($commandResults.ToArray())
                log_directory = $env:CODENESS_TEST_LOG_DIR
            }
            $summary | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $env:CODENESS_TEST_LOG_DIR 'summary.json') -Encoding UTF8
        }
    }
    finally {
        try { if ($null -ne $lease) { $lease.Dispose() } }
        finally {
            try { Restore-Environment }
            finally { Pop-Location }
        }
    }
}
