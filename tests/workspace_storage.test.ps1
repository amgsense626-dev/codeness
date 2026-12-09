param([switch]$LaunchOnly)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repoRoot = Split-Path -Parent $PSScriptRoot
$wrapper = Join-Path $repoRoot 'scripts\workspace.ps1'
$ownedTestPrefix = [IO.Path]::GetFullPath('E:\claudex\workspace-storage-test-')
$testRoot = $ownedTestPrefix + [Guid]::NewGuid().ToString('N')
if (-not $testRoot.StartsWith($ownedTestPrefix, [StringComparison]::OrdinalIgnoreCase) -or -not $testRoot.StartsWith('E:\claudex\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Test scratch escaped its owned E-drive directory'
}
$envNames = @('PATH', 'CARGO_HOME', 'CARGO_INSTALL_ROOT', 'CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_TARGET_TMPDIR', 'TEMP', 'TMP', 'TMPDIR', 'npm_config_cache', 'CARGO_BUILD_JOBS', 'RUSTUP_AUTO_INSTALL', 'STORAGE_STUB_RECORD', 'STORAGE_STUB_EXIT', 'STORAGE_STUB_DELAY', 'STORAGE_STUB_NOISE', 'STORAGE_STUB_ASSIGN_STATE', 'STORAGE_STUB_CHILD_RECORD', 'STORAGE_STUB_HEARTBEAT')
$saved = @{}
foreach ($name in $envNames) { $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
$passed = 0
$testSucceeded = $false

function Assert-True([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function Assert-Throws([scriptblock]$Action, [string]$Pattern) {
    $caught = $null
    try { & $Action | Out-Null } catch { $caught = $_.Exception.Message }
    Assert-True ($null -ne $caught -and $caught -match $Pattern) "Expected $Pattern; received $caught"
}
function Read-Record {
    $record = @{}
    foreach ($line in [IO.File]::ReadAllLines($env:STORAGE_STUB_RECORD)) {
        $key, $encoded = $line.Split([char]9, 2)
        $record[$key] = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($encoded))
    }
    return $record
}
function Start-WrapperProcess([string]$Arguments, [string]$WrapperPath = $isolatedWrapper) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
    $info.Arguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $WrapperPath + '" ' + $Arguments
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    return [Diagnostics.Process]::Start($info)
}
function Invoke-BatchProbe([string]$Name, [string]$Arguments) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = "$env:SystemRoot\System32\cmd.exe"
    $info.Arguments = '/D /V:OFF /C call "' + (Join-Path $scripts $Name) + '" ' + $Arguments
    $info.WorkingDirectory = $testRoot
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        Assert-True ($process.WaitForExit(20000)) "$Name $Arguments did not finish"
        return [pscustomobject]@{ Code = $process.ExitCode; Out = $stdout.GetAwaiter().GetResult(); Error = $stderr.GetAwaiter().GetResult() }
    }
    finally { if (-not $process.HasExited) { $process.Kill() }; $process.Dispose() }
}

try {
    New-Item -ItemType Directory -Force -Path $testRoot | Out-Null
    $env:TEMP = $testRoot; $env:TMP = $testRoot; $env:TMPDIR = $testRoot
    $checkout = Join-Path $testRoot 'checkout with spaces'
    $scripts = Join-Path $checkout 'scripts'
    $stubDir = Join-Path $testRoot 'fake tools'
    New-Item -ItemType Directory -Force -Path $scripts, $stubDir | Out-Null
    # A worktree-style .git file makes a checkout-local temp root observably
    # invalid without invoking real Cargo or weakening production test helpers.
    [IO.File]::WriteAllText((Join-Path $checkout '.git'), 'gitdir: fixture-only')
    $isolatedWrapper = Join-Path $scripts 'workspace.ps1'
    # Only relocate the storage anchor in a private copy. No shared target,
    # cache, lock, or scratch is cleaned or otherwise mutated by this suite.
    $text = [IO.File]::ReadAllText($wrapper)
    $anchor = '$storageRoot = ''E:\claudex'''
    Assert-True ($text.Split(@($anchor), [StringSplitOptions]::None).Count -eq 2) 'Storage anchor changed; review test isolation'
    [IO.File]::WriteAllText($isolatedWrapper, $text.Replace($anchor, ('$storageRoot = ''' + $testRoot + '''')))
    $source = Join-Path $stubDir 'Stub.cs'
    [IO.File]::WriteAllText($source, @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
class Stub {
    static string Encode(string text) { return Convert.ToBase64String(Encoding.UTF8.GetBytes(text ?? "")); }
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool IsProcessInJob(IntPtr process, IntPtr job, out bool result);
    static int Main(string[] args) {
        if (args.Length > 0 && args[0] == "writer-child") {
            string heartbeat = Environment.GetEnvironmentVariable("STORAGE_STUB_HEARTBEAT");
            for (int i=0; i<600; i++) { File.WriteAllText(heartbeat, i.ToString()); Thread.Sleep(50); }
            return 0;
        }
        var lines = new List<string>();
        foreach (string name in new [] {"CARGO_HOME", "CARGO_INSTALL_ROOT", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "CARGO_TARGET_TMPDIR", "TEMP", "TMP", "TMPDIR", "npm_config_cache", "CARGO_BUILD_JOBS", "RUSTUP_AUTO_INSTALL"})
            lines.Add(name + "\t" + Encode(Environment.GetEnvironmentVariable(name)));
        lines.Add("ARGV\t" + Encode(string.Join("\0", args)));
        lines.Add("CWD\t" + Encode(Environment.CurrentDirectory));
        bool inJob;
        lines.Add("IN_JOB\t" + Encode(IsProcessInJob(Process.GetCurrentProcess().Handle, IntPtr.Zero, out inJob) && inJob ? "true" : "false"));
        string assignment = Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE");
        if (!string.IsNullOrEmpty(assignment)) lines.Add("ASSIGN_STATE\t" + Encode(File.Exists(assignment) ? File.ReadAllText(assignment) : "missing"));
        string record = Environment.GetEnvironmentVariable("STORAGE_STUB_RECORD");
        if (!string.IsNullOrEmpty(record)) File.WriteAllLines(record, lines);
        if (args.Length > 0 && args[0] == "spawn-writer") {
            var start = new ProcessStartInfo(Process.GetCurrentProcess().MainModule.FileName, "writer-child");
            start.UseShellExecute = false;
            start.CreateNoWindow = true;
            using (Process child = Process.Start(start)) {
                File.WriteAllText(Environment.GetEnvironmentVariable("STORAGE_STUB_CHILD_RECORD"), child.Id.ToString());
                var timer = Stopwatch.StartNew();
                while (!File.Exists(Environment.GetEnvironmentVariable("STORAGE_STUB_HEARTBEAT")) && timer.ElapsedMilliseconds < 5000) Thread.Sleep(10);
                if (!File.Exists(Environment.GetEnvironmentVariable("STORAGE_STUB_HEARTBEAT"))) return 98;
                while (!File.Exists(Environment.GetEnvironmentVariable("STORAGE_STUB_CHILD_RECORD") + ".release") && timer.ElapsedMilliseconds < 10000) Thread.Sleep(10);
                if (!File.Exists(Environment.GetEnvironmentVariable("STORAGE_STUB_CHILD_RECORD") + ".release")) return 97;
            }
            return 0;
        }
        int delay; if (int.TryParse(Environment.GetEnvironmentVariable("STORAGE_STUB_DELAY"), out delay)) Thread.Sleep(delay);
        int noise; if (int.TryParse(Environment.GetEnvironmentVariable("STORAGE_STUB_NOISE"), out noise)) {
            for (int i=0; i<noise; i++) { Console.Out.WriteLine("out:" + i + new string('x', 512)); Console.Error.WriteLine("err:" + i + new string('y', 512)); }
        }
        if (args.Length > 0 && args[0] == "metadata")
            Console.WriteLine("{\"target_directory\":\"" + Environment.GetEnvironmentVariable("CARGO_TARGET_DIR").Replace("\\", "\\\\") + "\"}");
        else Console.WriteLine("stub completed");
        int code; return int.TryParse(Environment.GetEnvironmentVariable("STORAGE_STUB_EXIT"), out code) ? code : 0;
    }
}
'@)
    $compiler = "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
    Assert-True (Test-Path -LiteralPath $compiler) '.NET Framework C# compiler required for the fake Cargo executable'
    & $compiler /nologo /target:exe /out:"$stubDir\cargo.exe" $source
    Assert-True ($LASTEXITCODE -eq 0) 'Fake Cargo compilation failed'
    $env:PATH = $stubDir + ';' + $saved['PATH']
    Assert-True ((Get-Command cargo.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source -eq (Join-Path $stubDir 'cargo.exe')) 'Cargo resolution escaped the private fake executable'
    $env:STORAGE_STUB_RECORD = Join-Path $testRoot 'record.txt'

    if (-not $LaunchOnly) {
    $actual = & $wrapper status
    Assert-True ($actual.Target -eq (Join-Path $repoRoot 'target')) 'Actual checkout target is not pinned'
    Assert-True ($actual.CargoHome -eq 'E:\claudex\cargo-home') 'Actual Cargo home is not pinned'
    Assert-True ($actual.TemporaryFiles.StartsWith('E:\claudex\workspace-temp\', [StringComparison]::OrdinalIgnoreCase)) 'Actual temporary directory is not pinned under external workspace-temp'
    Assert-True (-not $actual.TemporaryFiles.StartsWith($repoRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) 'Actual temporary directory is inside the checkout'
    $passed++; Write-Host 'PASS actual storage status'

    $before = @{}
    foreach ($name in $envNames | Where-Object { $_ -notlike 'STORAGE_STUB_*' -and $_ -ne 'PATH' }) {
        [Environment]::SetEnvironmentVariable($name, 'C:\outside-original-' + $name, 'Process')
        $before[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }
    $argsProbe = @('probe', 'two words', 'quote"inside', 'trailing\', '', '--', '--config', 'app.setting')
    $out = @(& $isolatedWrapper run -CargoArguments $argsProbe)
    Assert-True ($LASTEXITCODE -eq 0 -and $out -contains 'stub completed') 'Stub did not complete through wrapper'
    $record = Read-Record
    foreach ($name in $record.Keys | Where-Object { $_ -notin @('ARGV', 'CWD', 'CARGO_BUILD_JOBS', 'RUSTUP_AUTO_INSTALL', 'IN_JOB', 'ASSIGN_STATE') }) {
        Assert-True ($record[$name].StartsWith($testRoot + '\', [StringComparison]::OrdinalIgnoreCase)) "$name was not pinned under private E storage"
    }
    Assert-True ($record['CARGO_TARGET_DIR'] -eq (Join-Path $checkout 'target')) 'Pinned target differs from checkout target'
    $privateScratch = (& $isolatedWrapper status).TemporaryFiles
    Assert-True ($record['TEMP'] -eq $privateScratch) 'Temporary directory differs from the reported workspace-temp'
    Assert-True ($privateScratch.StartsWith((Join-Path $testRoot 'workspace-temp') + '\', [StringComparison]::OrdinalIgnoreCase)) 'Temporary directory is outside private storage'
    Assert-True (-not $privateScratch.StartsWith($checkout + '\', [StringComparison]::OrdinalIgnoreCase)) 'Default scratch is inside the checkout'
    Assert-True ($record['ARGV'] -ceq ($argsProbe -join [char]0)) 'Windows argument quoting changed arguments'
    Assert-True ($record['CWD'] -eq $checkout) 'Cargo cwd differs from checkout'
    Assert-True ($record['IN_JOB'] -eq 'true') 'Cargo entry did not belong to a job'
    foreach ($name in $before.Keys) { Assert-True ([Environment]::GetEnvironmentVariable($name, 'Process') -eq $before[$name]) "$name was not restored" }
    $passed++; Write-Host 'PASS pinned directories, quoting, and original environment restoration'

    $storageMarker = Join-Path $testRoot '.git'
    try {
        [IO.File]::WriteAllText($storageMarker, 'gitdir: fixture-only')
        Assert-Throws { & $isolatedWrapper status } 'outside repositories'
    }
    finally { Remove-Item -LiteralPath $storageMarker -Force }
    $passed++; Write-Host 'PASS default scratch rejects repository ancestors without test-root bypasses'

    $env:STORAGE_STUB_EXIT = '7'
    & $isolatedWrapper run probe | Out-Null
    Assert-True ($LASTEXITCODE -eq 7) 'Cargo failure exit code was lost'
    foreach ($name in $before.Keys) { Assert-True ([Environment]::GetEnvironmentVariable($name, 'Process') -eq $before[$name]) "$name was not restored after Cargo failure" }
    $env:STORAGE_STUB_EXIT = '0'
    $passed++; Write-Host 'PASS failure propagation and environment restoration'

    Assert-Throws {
        & {
            function Get-Command {
                param($Name, $CommandType, $ErrorAction)
                [pscustomobject]@{ Source = (Join-Path $testRoot 'does-not-exist.exe') }
            }
            & $isolatedWrapper run probe
        }
    } 'Could not start Cargo executable'
    foreach ($name in $before.Keys) { Assert-True ([Environment]::GetEnvironmentVariable($name, 'Process') -eq $before[$name]) "$name was not restored after spawn failure" }
    $passed++; Write-Host 'PASS environment restoration after process-spawn exception'

    $priorRecord = [IO.File]::ReadAllText($env:STORAGE_STUB_RECORD)
    foreach ($override in @('--target-dir', '--build-dir=C:\outside', '--config', '--root', '+nightly', '-Zunstable-options')) {
        Assert-Throws { & $isolatedWrapper run -CargoArguments @('check', $override, 'C:\outside') } 'overrides are not allowed'
    }
    Assert-Throws { & $isolatedWrapper run -MinimumFreeGB 1024 probe } 'Build refused'
    Assert-Throws { & $isolatedWrapper run -PreserveScratch -MinimumFreeGB 1024 probe } 'Build refused'
    Assert-Throws { & $isolatedWrapper clean -PreserveScratch } 'supported only by the run action'
    Assert-True ([IO.File]::ReadAllText($env:STORAGE_STUB_RECORD) -eq $priorRecord) 'Rejected build started Cargo'
    $passed++; Write-Host 'PASS path overrides and insufficient-space preflight reject before starting Cargo'

    $scratch = $privateScratch
    $old = Join-Path $scratch 'expired'
    $mixed = Join-Path $scratch 'old-directory-new-child'
    New-Item -ItemType Directory -Force -Path $old, $mixed | Out-Null
    [IO.File]::WriteAllText((Join-Path $old 'old.txt'), 'expired')
    [IO.File]::WriteAllText((Join-Path $mixed 'new.txt'), 'recent')
    foreach ($path in @((Join-Path $old 'old.txt'), $old, $mixed)) { (Get-Item -LiteralPath $path).LastWriteTimeUtc = [DateTime]::UtcNow.AddDays(-4) }
    $cleanupStamp = Join-Path $testRoot 'workspace-control\last-cleanup'
    [IO.File]::WriteAllText($cleanupStamp, 'retained cleanup schedule')
    (Get-Item -LiteralPath $cleanupStamp).LastWriteTimeUtc = [DateTime]::UtcNow.AddDays(-4)
    $stampTime = (Get-Item -LiteralPath $cleanupStamp).LastWriteTimeUtc
    & $isolatedWrapper run -PreserveScratch probe | Out-Null
    Assert-True ($LASTEXITCODE -eq 0) 'Preservation mode failed to run Cargo'
    Assert-True ((Read-Record)['ARGV'] -ceq 'probe') 'Wrapper-only preservation switch leaked into Cargo arguments'
    Assert-True (Test-Path -LiteralPath (Join-Path $old 'old.txt')) 'Preservation mode removed expired evidence'
    Assert-True ([IO.File]::ReadAllText($cleanupStamp) -eq 'retained cleanup schedule') 'Preservation mode changed cleanup schedule'
    Assert-True ((Get-Item -LiteralPath $cleanupStamp).LastWriteTimeUtc -eq $stampTime) 'Preservation mode postponed cleanup'
    $passed++; Write-Host 'PASS preservation mode retains expired scratch and cleanup schedule'
    & {
        # The cleanup unit owns isolated scratch; external Rust builds are not
        # part of this injected process inventory and are never interrupted.
        function Get-Process { param($Name, $ErrorAction) return @() }
        & $isolatedWrapper clean -WhatIf
        Assert-True (Test-Path -LiteralPath $old) '-WhatIf removed expired scratch'
        & $isolatedWrapper clean
    }
    Assert-True (-not (Test-Path -LiteralPath $old)) 'Expired private scratch was retained'
    Assert-True (Test-Path -LiteralPath (Join-Path $mixed 'new.txt')) 'Recent descendant was deleted with old directory'
    $passed++; Write-Host 'PASS expired scratch cleanup, recent descendants, and WhatIf'

    $recordBeforeClean = [IO.File]::ReadAllText($env:STORAGE_STUB_RECORD)
    $whatIfClean = & $isolatedWrapper clean -CargoTarget -WhatIf -MinimumFreeGB 1024
    Assert-True ($whatIfClean -match 'WhatIf: cargo clean') 'Cargo target WhatIf did not describe the guarded operation'
    Assert-True ([IO.File]::ReadAllText($env:STORAGE_STUB_RECORD) -eq $recordBeforeClean) 'WhatIf started Cargo'
    $env:STORAGE_STUB_DELAY = '1500'
    try {
        & {
            function Get-Process { param($Name, $ErrorAction) return @() }
            & $isolatedWrapper clean -CargoTarget -MinimumFreeGB 1024
        } | Out-Null
    }
    finally { $env:STORAGE_STUB_DELAY = '0' }
    $record = Read-Record
    Assert-True ($record['ARGV'] -ceq 'clean') 'Guarded Cargo target cleanup did not invoke cargo clean'
    Assert-True ($record['CARGO_TARGET_DIR'] -eq (Join-Path $checkout 'target')) 'Cargo clean target was not pinned to the isolated workspace'
    Assert-True ($record['CARGO_HOME'] -eq (Join-Path $testRoot 'cargo-home')) 'Cargo clean home was not pinned to isolated E storage'
    $passed++; Write-Host 'PASS guarded Cargo target cleanup, WhatIf, low-space bypass, and storage pinning'

    $junction = Join-Path $scratch 'linked-directory'
    New-Item -ItemType Junction -Path $junction -Target $checkout | Out-Null
    try {
        & {
            function Get-Process { param($Name, $ErrorAction) return @() }
            Assert-Throws { & $isolatedWrapper clean } 'reparse point'
        }
        Assert-True (Test-Path -LiteralPath $isolatedWrapper) 'Reparse cleanup touched its target'
    }
    finally {
        Assert-True ($junction.StartsWith($testRoot + '\', [StringComparison]::OrdinalIgnoreCase)) 'Junction is outside owned test scratch'
        # Non-recursive deletion unlinks the junction itself, never its target.
        [IO.Directory]::Delete($junction)
    }
    $passed++; Write-Host 'PASS junction cleanup refusal'

    # Start one real wrapper process containing only our fake Cargo. Another
    # invocation must refuse its held lock without starting a second Cargo.
    $env:STORAGE_STUB_DELAY = '2500'
    [IO.File]::Delete($env:STORAGE_STUB_RECORD)
    $process = Start-WrapperProcess 'run probe'
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while (-not (Test-Path -LiteralPath $env:STORAGE_STUB_RECORD) -and -not $process.HasExited -and $timer.ElapsedMilliseconds -lt 15000) { Start-Sleep -Milliseconds 25 }
        Assert-True (Test-Path -LiteralPath $env:STORAGE_STUB_RECORD) 'First wrapper never entered fake Cargo'
        Assert-Throws { & $isolatedWrapper run probe } 'holds the storage lock'
        Assert-True ($process.WaitForExit(15000)) 'First wrapper did not finish'
        Assert-True ($process.ExitCode -eq 0) ('First wrapper failed: ' + $stderr.GetAwaiter().GetResult())
        $null = $stdout.GetAwaiter().GetResult()
    }
    finally { if (-not $process.HasExited) { $process.Kill() }; $process.Dispose() }
    $env:STORAGE_STUB_DELAY = '0'
    $passed++; Write-Host 'PASS concurrent wrapper lock'
    }

    $env:STORAGE_STUB_NOISE = '160'
    $process = Start-WrapperProcess 'run probe'
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        Assert-True ($process.WaitForExit(15000)) 'Dual output streams deadlocked'
        Assert-True ($process.ExitCode -eq 0) 'Stream stress wrapper failed'
        Assert-True ($stdout.GetAwaiter().GetResult().Contains('out:159')) 'stdout was truncated'
        Assert-True ($stderr.GetAwaiter().GetResult().Contains('err:159')) 'stderr was truncated'
    }
    finally { if (-not $process.HasExited) { $process.Kill() }; $process.Dispose() }
    $env:STORAGE_STUB_NOISE = '0'
    $passed++; Write-Host 'PASS simultaneous stdout/stderr draining'

    # Test private source copies in fresh hosts so Add-Type cannot reuse the
    # already loaded implementation. Delaying the exact native assignment
    # boundary proves the child has not executed its entry point beforehand.
    $assignAnchor = 'if (!AssignProcessToJobObject(handle, native.Process)) throw new Win32Exception();'
    $wrapperText = [IO.File]::ReadAllText($isolatedWrapper)
    Assert-True ($wrapperText.Split(@($assignAnchor), [StringSplitOptions]::None).Count -eq 2) 'Assignment boundary changed; review suspended-launch fixture'
    $delayedWrapper = Join-Path $scripts 'workspace-delayed-assignment.ps1'
    $delayInjection = @'
File.WriteAllText(Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE"), "pending");
                File.WriteAllText(Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE") + ".pid", native.ProcessId.ToString());
                var assignmentWait = System.Diagnostics.Stopwatch.StartNew();
                while (!File.Exists(Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE") + ".release") && assignmentWait.ElapsedMilliseconds < 10000) System.Threading.Thread.Sleep(10);
                if (!File.Exists(Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE") + ".release")) throw new InvalidOperationException("fixture assignment release timed out");
                if (!AssignProcessToJobObject(handle, native.Process)) throw new Win32Exception();
                File.WriteAllText(Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE"), "assigned");
'@
    [IO.File]::WriteAllText($delayedWrapper, $wrapperText.Replace($assignAnchor, $delayInjection))
    $env:STORAGE_STUB_ASSIGN_STATE = Join-Path $testRoot 'assign-state.txt'
    [IO.File]::Delete($env:STORAGE_STUB_RECORD)
    $process = Start-WrapperProcess 'run probe' $delayedWrapper
    $suspendedChild = $null
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while (-not (Test-Path -LiteralPath $env:STORAGE_STUB_ASSIGN_STATE) -and -not $process.HasExited -and $timer.ElapsedMilliseconds -lt 15000) { Start-Sleep -Milliseconds 10 }
        Assert-True (Test-Path -LiteralPath $env:STORAGE_STUB_ASSIGN_STATE) 'Delayed wrapper never reached the suspended assignment boundary'
        Assert-True ([IO.File]::ReadAllText($env:STORAGE_STUB_ASSIGN_STATE) -eq 'pending') 'Test did not observe the pre-assignment interval'
        Assert-True (-not (Test-Path -LiteralPath $env:STORAGE_STUB_RECORD)) 'Cargo entered before job assignment'
        while (-not (Test-Path -LiteralPath ($env:STORAGE_STUB_ASSIGN_STATE + '.pid')) -and $timer.ElapsedMilliseconds -lt 15000) { Start-Sleep -Milliseconds 10 }
        $suspendedChild = [Diagnostics.Process]::GetProcessById([int][IO.File]::ReadAllText($env:STORAGE_STUB_ASSIGN_STATE + '.pid'))
        $null = $suspendedChild.Handle
        [IO.File]::WriteAllText($env:STORAGE_STUB_ASSIGN_STATE + '.release', 'resume assignment')
        Assert-True ($process.WaitForExit(15000)) 'Delayed-assignment wrapper did not finish'
        Assert-True ($process.ExitCode -eq 0) ('Delayed-assignment wrapper failed: ' + $stderr.GetAwaiter().GetResult())
        Assert-True ((Read-Record)['ASSIGN_STATE'] -eq 'assigned') 'Cargo ran before assignment completed'
        $null = $stdout.GetAwaiter().GetResult()
    }
    finally {
        if (-not $process.HasExited) { $process.Kill() }; $process.Dispose()
        if ($null -ne $suspendedChild) { if (-not $suspendedChild.HasExited) { $suspendedChild.Kill(); $suspendedChild.WaitForExit(5000) | Out-Null }; $suspendedChild.Dispose() }
    }
    $env:STORAGE_STUB_ASSIGN_STATE = $null
    $passed++; Write-Host 'PASS child entry remains suspended until private job ownership'

    $resumeAnchor = 'if (ResumeThread(native.Thread) != 1) throw new Win32Exception(Marshal.GetLastWin32Error());'
    Assert-True ($wrapperText.Split(@($resumeAnchor), [StringSplitOptions]::None).Count -eq 2) 'Resume boundary changed; review suspended-launch fixture'
    foreach ($failure in @(
        @{ Phase = 'assignment'; Anchor = $assignAnchor; Call = 'if (!AssignProcessToJobObject(IntPtr.Zero, native.Process)) throw new InvalidOperationException("fixture assignment failure");' },
        @{ Phase = 'resume'; Anchor = $resumeAnchor; Call = 'if (ResumeThread(IntPtr.Zero) != 1) throw new InvalidOperationException("fixture resume failure");' }
    )) {
        $failedWrapper = Join-Path $scripts ('workspace-failed-' + $failure.Phase + '.ps1')
        $failureInjection = @'
File.WriteAllText(Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE"), native.ProcessId.ToString());
                var assignmentWait = System.Diagnostics.Stopwatch.StartNew();
                while (!File.Exists(Environment.GetEnvironmentVariable("STORAGE_STUB_ASSIGN_STATE") + ".release") && assignmentWait.ElapsedMilliseconds < 10000) System.Threading.Thread.Sleep(10);
'@
        [IO.File]::WriteAllText($failedWrapper, $wrapperText.Replace($failure.Anchor, ($failureInjection + $failure.Call)))
        $env:STORAGE_STUB_ASSIGN_STATE = Join-Path $testRoot ('failed-' + $failure.Phase + '-pid.txt')
        [IO.File]::Delete($env:STORAGE_STUB_RECORD)
        $process = Start-WrapperProcess 'run probe' $failedWrapper
        $suspendedChild = $null
        try {
            $stdout = $process.StandardOutput.ReadToEndAsync()
            $stderr = $process.StandardError.ReadToEndAsync()
            $timer = [Diagnostics.Stopwatch]::StartNew()
            while (-not (Test-Path -LiteralPath $env:STORAGE_STUB_ASSIGN_STATE) -and -not $process.HasExited -and $timer.ElapsedMilliseconds -lt 15000) { Start-Sleep -Milliseconds 10 }
            Assert-True (Test-Path -LiteralPath $env:STORAGE_STUB_ASSIGN_STATE) 'Failure wrapper never created its suspended child'
            $suspendedChild = [Diagnostics.Process]::GetProcessById([int][IO.File]::ReadAllText($env:STORAGE_STUB_ASSIGN_STATE))
            $null = $suspendedChild.Handle # Own a stable handle before native cleanup.
            Assert-True (-not (Test-Path -LiteralPath $env:STORAGE_STUB_RECORD)) 'Cargo entered before injected launch failure'
            [IO.File]::WriteAllText($env:STORAGE_STUB_ASSIGN_STATE + '.release', 'attempt invalid native call')
            Assert-True ($process.WaitForExit(15000)) 'Failed-launch wrapper did not finish'
            Assert-True ($process.ExitCode -ne 0 -and $stderr.GetAwaiter().GetResult().Contains(('fixture ' + $failure.Phase + ' failure'))) 'Launch failure was not reported'
            Assert-True ($suspendedChild.WaitForExit(5000)) 'Launch failure leaked its suspended process'
            Assert-True (-not (Test-Path -LiteralPath $env:STORAGE_STUB_RECORD)) 'Launch failure released a runnable child'
            $null = $stdout.GetAwaiter().GetResult()
        }
        finally {
            if (-not $process.HasExited) { $process.Kill() }; $process.Dispose()
            if ($null -ne $suspendedChild) { if (-not $suspendedChild.HasExited) { $suspendedChild.Kill(); $suspendedChild.WaitForExit(5000) | Out-Null }; $suspendedChild.Dispose() }
        }
        $env:STORAGE_STUB_ASSIGN_STATE = $null
        $passed++; Write-Host ('PASS failed ' + $failure.Phase + ' terminates and reaps an unstarted child')
    }

    $nullInputWrapper = Join-Path $scripts 'workspace-null-input.ps1'
    $inputAnchor = 'input = InheritedStandardHandle(-10);'
    Assert-True ($wrapperText.Split(@($inputAnchor), [StringSplitOptions]::None).Count -eq 2) 'Input boundary changed; review null-input fixture'
    [IO.File]::WriteAllText($nullInputWrapper, $wrapperText.Replace($inputAnchor, 'input = IntPtr.Zero;'))
    foreach ($arguments in @('run probe', 'run -Interactive probe')) {
        $process = Start-WrapperProcess $arguments $nullInputWrapper
        try {
            $stdout = $process.StandardOutput.ReadToEndAsync()
            $stderr = $process.StandardError.ReadToEndAsync()
            Assert-True ($process.WaitForExit(15000)) 'Null-input wrapper did not finish'
            Assert-True ($process.ExitCode -eq 0) ('Null-input wrapper failed: ' + $stderr.GetAwaiter().GetResult())
            Assert-True ($stdout.GetAwaiter().GetResult().Contains('stub completed')) 'Null-input wrapper output was lost'
        }
        finally { if (-not $process.HasExited) { $process.Kill() }; $process.Dispose() }
    }
    $passed++; Write-Host 'PASS null stdin in captured and interactive launch modes'

    $env:STORAGE_STUB_CHILD_RECORD = Join-Path $testRoot 'writer-child.txt'
    $env:STORAGE_STUB_HEARTBEAT = Join-Path $testRoot 'writer-heartbeat.txt'
    $process = Start-WrapperProcess 'run spawn-writer'
    $writerChild = $null
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while (-not (Test-Path -LiteralPath $env:STORAGE_STUB_HEARTBEAT) -and -not $process.HasExited -and $timer.ElapsedMilliseconds -lt 15000) { Start-Sleep -Milliseconds 10 }
        Assert-True (Test-Path -LiteralPath $env:STORAGE_STUB_HEARTBEAT) 'Cargo child did not start writing'
        $writerChild = [Diagnostics.Process]::GetProcessById([int][IO.File]::ReadAllText($env:STORAGE_STUB_CHILD_RECORD))
        $null = $writerChild.Handle
        [IO.File]::WriteAllText($env:STORAGE_STUB_CHILD_RECORD + '.release', 'allow Cargo parent exit')
        Assert-True ($process.WaitForExit(15000)) 'Descendant cleanup wrapper did not finish'
        $errorText = $stderr.GetAwaiter().GetResult()
        Assert-True ($process.ExitCode -eq 0 -or $errorText.Contains('descendants kept redirected output open')) ('Unexpected descendant-wrapper failure: ' + $errorText)
        Assert-True ($writerChild.WaitForExit(5000)) 'An immediately spawned Cargo descendant escaped job cleanup'
        $heartbeat = [IO.File]::ReadAllText($env:STORAGE_STUB_HEARTBEAT)
        Start-Sleep -Milliseconds 150
        Assert-True ([IO.File]::ReadAllText($env:STORAGE_STUB_HEARTBEAT) -eq $heartbeat) 'Descendant kept writing after the wrapper job closed'
        $null = $stdout.GetAwaiter().GetResult()
    }
    finally {
        if (-not $process.HasExited) { $process.Kill() }; $process.Dispose()
        if ($null -ne $writerChild) { if (-not $writerChild.HasExited) { $writerChild.Kill(); $writerChild.WaitForExit(5000) | Out-Null }; $writerChild.Dispose() }
    }
    $env:STORAGE_STUB_CHILD_RECORD = $null; $env:STORAGE_STUB_HEARTBEAT = $null
    $passed++; Write-Host 'PASS immediate Cargo descendant cannot outlive its private job'

    if (-not $LaunchOnly) {
    foreach ($name in @('dev.bat', 'test.bat', 'nextest.bat', 'release.bat', 'clean.bat')) {
        Copy-Item -LiteralPath (Join-Path $repoRoot ('scripts\' + $name)) -Destination (Join-Path $scripts $name)
    }
    $cleanLauncher = [IO.File]::ReadAllText((Join-Path $scripts 'clean.bat'))
    Assert-True ($cleanLauncher.Contains('workspace.ps1" clean')) 'clean.bat bypasses the guarded workspace cleaner'
    Assert-True (-not $cleanLauncher.Contains('cargo clean')) 'clean.bat invokes Cargo outside its storage lease'
    foreach ($probe in @(
        @{ Script = 'dev.bat'; Arguments = 'check'; Expected = @('check', '--locked') },
        @{ Script = 'dev.bat'; Arguments = 'run -- --config "two words"'; Expected = @('run', '--', '--config', 'two words') },
        @{ Script = 'dev.bat'; Arguments = 'clean'; Expected = @('clean') },
        @{ Script = 'test.bat'; Arguments = 'serial'; Expected = @('test', '--locked', '--bin', 'codeness', '--', '--test-threads=1') },
        @{ Script = 'test.bat'; Arguments = 'unit "named filter"'; Expected = @('test', '--locked', '--bin', 'codeness', 'named filter') },
        @{ Script = 'test.bat'; Arguments = 'integration'; Expected = @('test', '--locked', '--test', '*') },
        @{ Script = 'nextest.bat'; Arguments = 'unit'; Expected = @('nextest', 'run', '--locked', '--all-features', '-E', 'binary(codeness)') }
    )) {
        $result = Invoke-BatchProbe $probe.Script $probe.Arguments
        Assert-True ($result.Code -eq 0) ("Batch failed: " + $probe.Script + ' ' + $probe.Arguments + ': ' + $result.Error)
        $record = Read-Record
        Assert-True ($record['ARGV'] -ceq ($probe.Expected -join [char]0)) ("Batch arguments changed: " + $probe.Script + ': ' + $record['ARGV'])
    }
    $result = Invoke-BatchProbe 'release.bat' '--print-target-dir'
    Assert-True ($result.Code -eq 0 -and $result.Out.Trim() -eq (Join-Path $checkout 'target')) 'Release target probe did not report pinned checkout target'
    $env:STORAGE_STUB_EXIT = '9'
    $result = Invoke-BatchProbe 'dev.bat' 'check'
    Assert-True ($result.Code -eq 9) 'dev.bat swallowed Cargo failure'
    $result = Invoke-BatchProbe 'test.bat' 'unit'
    Assert-True ($result.Code -eq 9) 'test.bat swallowed Cargo failure'
    $env:STORAGE_STUB_EXIT = '0'
    $passed++; Write-Host 'PASS maintained batch entry points, arguments, target probe, and exit codes'
    }

    Write-Host "$passed workspace storage checks passed; no real Cargo was invoked."
    $testSucceeded = $true
}
finally {
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process') }
    if ($testSucceeded -and (Test-Path -LiteralPath $testRoot)) {
        $resolved = (Get-Item -LiteralPath $testRoot).FullName
        if ($resolved -ne $testRoot -or -not $resolved.StartsWith($ownedTestPrefix, [StringComparison]::OrdinalIgnoreCase)) {
            throw 'Refusing cleanup outside the explicitly owned test directory'
        }
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
    elseif (Test-Path -LiteralPath $testRoot) { Write-Warning "Failed fixture evidence retained at $testRoot" }
}
