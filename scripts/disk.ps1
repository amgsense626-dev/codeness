<#
.SYNOPSIS
  Configure CodeNess storage, guard builds, and prune owned temporary work.
.DESCRIPTION
  Reports storage by default. -Initialize routes Cargo and temporary files to
  E:\codeness\test for this process; -PersistEnvironment also applies this to future
  user processes. -RunCargo invokes Cargo with a free-space check and a storage
  lease. SCCACHE_DIR is routed to the same drive without enabling a wrapper.
  Cleanup rejects reparse points and unmarked scratch folders. Daily pruning
  never cleans Cargo artifacts or dependency/compiler caches.
  Mark a disposable direct child of tmp with .codeness-scratch.json containing
  {"owner":"codeness","disposable":true}; keep .codeness-active open with
  FileShare.None while using it. Files outside owned folders are retained.
.EXAMPLE
  .\scripts\disk.ps1 -Initialize -PersistEnvironment -CheckOnly
.EXAMPLE
  .\scripts\disk.ps1 -RunCargo @('check','--locked','--offline','--bin','codeness')
.EXAMPLE
  .\scripts\disk.ps1 -Prune -RetentionDays 7
.EXAMPLE
  .\scripts\disk.ps1 -SchedulePrune -RetentionDays 7
.EXAMPLE
  .\scripts\disk.ps1 -UnschedulePrune
#>
[CmdletBinding(SupportsShouldProcess)]
param(
    [string]$StorageRoot = 'E:\codeness\test',
    [switch]$Initialize,
    [switch]$PersistEnvironment,
    [switch]$Prune,
    [switch]$SchedulePrune,
    [switch]$UnschedulePrune,
    [switch]$Clean,
    [switch]$CheckOnly,
    [switch]$Force,
    [ValidateRange(1, 3650)][int]$RetentionDays = 7,
    [ValidateRange(1, 1048576)][int]$MinFreeGB = 20,
    [string[]]$RunCargo = @()
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$taskName = 'CodeNess storage prune'
if ($SchedulePrune -and $UnschedulePrune) {
    throw '-SchedulePrune and -UnschedulePrune cannot be used together.'
}
if (($SchedulePrune -or $UnschedulePrune) -and ($Prune -or $Clean -or $RunCargo.Count -gt 0)) {
    throw 'Task registration switches cannot be combined with -Prune, -Clean, or -RunCargo.'
}
if ($PersistEnvironment -and -not $Initialize) { throw '-PersistEnvironment requires -Initialize.' }
if ($Clean -and -not $Force) { throw 'Full cache cleanup requires -Clean -Force; it forces a complete rebuild.' }
if ($StorageRoot.StartsWith('\\') -or -not [IO.Path]::IsPathRooted($StorageRoot) -or $StorageRoot -notmatch '^[A-Za-z]:[\\/]') {
    throw 'StorageRoot must be an absolute local-drive directory.'
}

if ($RunCargo.Count -gt 0) {
    if ($RunCargo[0] -notin @('build', 'check', 'test', 'clippy', 'fmt', 'metadata', 'tree')) {
        throw 'RunCargo accepts build/check/test/clippy/fmt/metadata/tree only; use -Clean -Force for cache cleanup.'
    }
    foreach ($argument in $RunCargo) {
        if ($argument -match '^(--(target-dir|build-dir|artifact-dir|out-dir|config)(=|$)|-c|-Z)' -or $argument -eq '--') {
            throw "Cargo storage/config overrides are not allowed: $argument"
        }
    }
}

function Assert-RegularTree {
    param([string]$Path, [switch]$Recursive)
    $cursor = [IO.Path]::GetFullPath($Path)
    while ($cursor) {
        if (Test-Path -LiteralPath $cursor) {
            $item = Get-Item -LiteralPath $cursor -Force
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Storage paths must not contain reparse points: $cursor"
            }
        }
        $parent = [IO.Directory]::GetParent($cursor)
        $cursor = if ($null -eq $parent) { $null } else { $parent.FullName }
    }
    if ($Recursive -and (Test-Path -LiteralPath $Path)) {
        # Check each level before descending into it, including Windows junctions.
        $pending = [Collections.Generic.Stack[string]]::new()
        $pending.Push($Path)
        while ($pending.Count -gt 0) {
            foreach ($item in Get-ChildItem -LiteralPath $pending.Pop() -Force) {
                if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    throw "Cleanup refused a reparse point: $($item.FullName)"
                }
                if ($item.PSIsContainer) { $pending.Push($item.FullName) }
            }
        }
    }
}

$storage = [IO.Path]::GetFullPath($StorageRoot).TrimEnd('\', '/')
if ($storage -eq [IO.Path]::GetPathRoot($storage).TrimEnd('\', '/')) {
    throw 'StorageRoot must be a named directory, never a drive root.'
}
Assert-RegularTree $storage
$target = Join-Path $storage 'cargo-target-codeness'
$cargoHome = Join-Path $storage 'cargo-home'
$rustupHome = Join-Path $storage 'rustup-home'
$sccache = Join-Path $storage 'sccache'
$temporary = Join-Path $storage 'tmp'
$pythonCache = Join-Path $storage 'tmp/pycache'
$control = Join-Path $storage 'workspace-control'
$managedPaths = @($target, $cargoHome, $sccache, $temporary, $control)
# A prune-only invocation must not create a new child in the scratch tree.
if ($Initialize -or $Clean -or $RunCargo.Count -gt 0) {
    $managedPaths += @($rustupHome, $pythonCache)
}
foreach ($path in $managedPaths) {
    Assert-RegularTree $path
    if (($Initialize -or $Prune -or $Clean -or $SchedulePrune -or $RunCargo.Count -gt 0) -and
        -not (Test-Path -LiteralPath $path) -and $PSCmdlet.ShouldProcess($path, 'Create managed storage directory')) {
        [IO.Directory]::CreateDirectory($path) | Out-Null
    }
}

function Assert-Contained {
    param([string]$Path, [string]$Parent)
    $absolute = [IO.Path]::GetFullPath($Path).TrimEnd('\', '/')
    $boundary = [IO.Path]::GetFullPath($Parent).TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    if (-not $absolute.StartsWith($boundary, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Cleanup target escapes its named parent: $absolute"
    }
    Assert-RegularTree $absolute -Recursive
    return $absolute
}

function Set-StorageEnvironment {
    $values = @{
        CARGO_TARGET_DIR = $target
        CARGO_BUILD_BUILD_DIR = $target
        CARGO_HOME = $cargoHome
        RUSTUP_HOME = $rustupHome
        CARGO_INCREMENTAL = '1'
        SCCACHE_DIR = $sccache
        PYTHONPYCACHEPREFIX = $pythonCache
        TEMP = $temporary
        TMP = $temporary
        TMPDIR = $temporary
    }
    foreach ($entry in $values.GetEnumerator()) {
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'Process')
        if ($PersistEnvironment) {
            [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, 'User')
        }
    }
}

function Set-PruneSchedule {
    param([switch]$Remove)

    if ($Remove) {
        if (-not (Get-Command Unregister-ScheduledTask -ErrorAction SilentlyContinue)) {
            throw 'Unregister-ScheduledTask is unavailable on this host.'
        }
        if ($null -eq (Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue)) {
            Write-Output "Scheduled task not found: $taskName"
            return
        }
        if ($PSCmdlet.ShouldProcess($taskName, 'Remove daily CodeNess storage prune task')) {
            Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
            Write-Output "Removed scheduled task: $taskName"
        }
        return
    }

    foreach ($command in @('Register-ScheduledTask', 'New-ScheduledTaskAction', 'New-ScheduledTaskTrigger', 'New-ScheduledTaskSettingsSet')) {
        if (-not (Get-Command $command -ErrorAction SilentlyContinue)) {
            throw "$command is unavailable on this host."
        }
    }
    if (-not $PSCommandPath) {
        throw 'Scheduled pruning requires a script file path.'
    }
    # The caller may be a versioned app-bundled shell that disappears on update.
    $shell = Join-Path ([Environment]::GetFolderPath('System')) 'WindowsPowerShell\v1.0\powershell.exe'
    if (-not (Test-Path -LiteralPath $shell -PathType Leaf)) {
        throw 'Could not locate the stable Windows PowerShell executable for the scheduled task.'
    }
    # Keep the scheduled entry point outside a checkout that may be moved or
    # removed. Reinstalling the schedule explicitly updates this reviewed copy.
    $scheduledScript = Join-Path $control 'disk-prune.ps1'
    Assert-RegularTree $scheduledScript
    $arguments = '-NoProfile -NonInteractive -WindowStyle Hidden -File "{0}" -Prune -RetentionDays {1} -MinFreeGB {2} -StorageRoot "{3}"' -f `
        $scheduledScript, $RetentionDays, $MinFreeGB, $storage
    $action = New-ScheduledTaskAction -Execute $shell -Argument $arguments
    $trigger = New-ScheduledTaskTrigger -Daily -At (Get-Date).Date.AddHours(3)
    $settings = New-ScheduledTaskSettingsSet -StartWhenAvailable -MultipleInstances IgnoreNew -ExecutionTimeLimit ([TimeSpan]::FromHours(1))
    $existing = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    if ($PSCmdlet.ShouldProcess($taskName, 'Install daily CodeNess storage prune task')) {
        if ([IO.Path]::GetFullPath($PSCommandPath) -ne [IO.Path]::GetFullPath($scheduledScript)) {
            Copy-Item -LiteralPath $PSCommandPath -Destination $scheduledScript -Force
        }
        Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Settings $settings `
            -Description 'Prune expired CodeNess scratch directories under the managed storage root.' `
            -Force | Out-Null
        if ($existing) {
            Write-Output "Updated scheduled task: $taskName"
        } else {
            Write-Output "Installed scheduled task: $taskName"
        }
    }
}

$environmentRouted = $false
if (($Initialize -or $RunCargo.Count -gt 0 -or $Clean) -and
    $PSCmdlet.ShouldProcess($storage, 'Route process build/cache/temp environment to managed storage')) {
    Set-StorageEnvironment
    $environmentRouted = $true
}
if (($RunCargo.Count -gt 0 -or $Clean) -and -not $environmentRouted -and -not $WhatIfPreference) {
    throw 'Cargo execution and cleanup require managed storage environment routing.'
}

if ($SchedulePrune) {
    Set-PruneSchedule
    return
}
if ($UnschedulePrune) {
    Set-PruneSchedule -Remove
    return
}

function Get-FreeBytes {
    return [long]([IO.DriveInfo]::new([IO.Path]::GetPathRoot($storage))).AvailableFreeSpace
}

function Assert-FreeSpace {
    $available = Get-FreeBytes
    if ($available -lt ([long]$MinFreeGB * 1GB)) {
        throw ('Build stopped: {0:N2} GiB free, below the {1} GiB floor. Prune owned scratch or explicitly clean the build cache.' -f ($available / 1GB), $MinFreeGB)
    }
}

function Assert-NoCompiler {
    if (Get-Process -Name cargo, rustc, rustdoc, cl, link -ErrorAction SilentlyContinue) {
        throw 'Cleanup deferred while compiler processes are active.'
    }
}

$exclusive = $Prune -or $Clean
$share = if ($exclusive) { [IO.FileShare]::None } else { [IO.FileShare]::ReadWrite }
$lease = $null
try {
    if (($exclusive -or $RunCargo.Count -gt 0) -and -not $WhatIfPreference) {
        try {
            $lockPath = Join-Path $control 'storage.lock'
            Assert-RegularTree $lockPath
            $lease = [IO.File]::Open($lockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, $share)
        } catch { throw "Storage is in use; build/cleanup was not started. $($_.Exception.Message)" }
    }
    if ($exclusive) { Assert-NoCompiler }
    if ($Prune) {
        $cutoff = [DateTime]::UtcNow.AddDays(-$RetentionDays)
        foreach ($directory in Get-ChildItem -LiteralPath $temporary -Directory -Force -ErrorAction SilentlyContinue) {
            $scratchLease = $null
            $cleanupStarted = $false
            try {
                # Unowned directories may contain large tool caches. Check the
                # direct path and ownership before walking their contents.
                $candidate = $directory.FullName
                Assert-RegularTree $candidate
                $marker = Join-Path $candidate '.codeness-scratch.json'
                if (-not (Test-Path -LiteralPath $marker -PathType Leaf)) { continue }
                Assert-RegularTree $marker
                if ((Get-Item -LiteralPath $marker).Length -gt 4096) {
                    throw 'Scratch ownership marker exceeds 4096 bytes.'
                }
                $record = Get-Content -LiteralPath $marker -Raw | ConvertFrom-Json
                if ($record.owner -isnot [string] -or $record.owner -cne 'codeness' -or
                    $record.disposable -isnot [bool] -or -not $record.disposable) { continue }
                $candidate = Assert-Contained $candidate $temporary
                # A newly created empty directory is work too, even if every
                # file (and the root directory) has an older timestamp.
                $newest = (Get-ChildItem -LiteralPath $candidate -Recurse -Force |
                    Measure-Object -Property LastWriteTimeUtc -Maximum).Maximum
                if ($directory.LastWriteTimeUtc -ge $cutoff -or ($newest -and $newest -ge $cutoff)) { continue }
                if (-not $PSCmdlet.ShouldProcess($candidate, 'Remove expired CodeNess scratch payload')) { continue }
                $activePath = Join-Path $candidate '.codeness-active'
                $activeExisted = Test-Path -LiteralPath $activePath
                $scratchLease = [IO.File]::Open($activePath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
                $candidate = Assert-Contained $candidate $temporary
                # A cooperative writer may have finished between the first
                # timestamp scan and lease acquisition. Recheck under the
                # lease; exclude only the active marker we just created.
                $newest = (Get-ChildItem -LiteralPath $candidate -Recurse -Force |
                    Where-Object { $_.FullName -ne $activePath } |
                    Measure-Object -Property LastWriteTimeUtc -Maximum).Maximum
                $rootChanged = $activeExisted -and (Get-Item -LiteralPath $candidate).LastWriteTimeUtc -ge $cutoff
                if ($rootChanged -or ($newest -and $newest -ge $cutoff)) { continue }
                foreach ($child in Get-ChildItem -LiteralPath $candidate -Force) {
                    if ($child.Name -notin @('.codeness-active', '.codeness-scratch.json')) {
                        $validatedChild = Assert-Contained $child.FullName $candidate
                        $cleanupStarted = $true
                        Remove-Item -LiteralPath $validatedChild -Recurse -Force
                    }
                }
                Write-Output "Pruned payload in $candidate"
            } catch {
                if ($cleanupStarted) {
                    Write-Warning "Cleanup incomplete for $($directory.FullName) (some files may have been removed): $($_.Exception.Message)"
                } else {
                    Write-Warning "Retained $($directory.FullName): $($_.Exception.Message)"
                }
            }
            finally { if ($null -ne $scratchLease) { $scratchLease.Dispose() } }
        }
    }
    if ($Clean) {
        $validated = Assert-Contained $target $storage
        if ($PSCmdlet.ShouldProcess($validated, 'Clear shared Cargo build artifacts')) {
            & cargo clean --manifest-path (Join-Path (Split-Path -Parent $PSScriptRoot) 'Cargo.toml') --target-dir $validated
            if ($LASTEXITCODE -ne 0) { throw "cargo clean failed: $LASTEXITCODE" }
        }
    }
    if ($CheckOnly -or $RunCargo.Count -gt 0) { Assert-FreeSpace }
    Write-Output ('Storage: {0}; target: {1}; Cargo home: {2}; sccache: {3}; temp: {4}; free: {5:N2} GiB' -f $storage, $target, $cargoHome, $sccache, $temporary, ((Get-FreeBytes) / 1GB))
    if ($RunCargo.Count -gt 0 -and $PSCmdlet.ShouldProcess('cargo ' + ($RunCargo -join ' '), 'Run Cargo with managed storage')) {
        & cargo @RunCargo
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
} finally { if ($null -ne $lease) { $lease.Dispose() } }
