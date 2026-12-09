<#
.SYNOPSIS
  Codeness disk steward: one unified Cargo target cache, legacy prune,
  stale-temp sweep, and a free-space guard for builds.

.DESCRIPTION
  The canonical layout keeps every lane's build artifacts in ONE place,
  E:\claudex\cargo-target-codeness (via the CARGO_TARGET_DIR user env var;
  kept machine-local so the repository itself stays a plain source tree),
  instead of a
  private target\ per checkout. This script reports what that cache costs,
  removes superseded repo-local target\ directories and stale temp dirs,
  and can register a weekly scheduled prune.

  Default run is report-only. Nothing is deleted without an explicit switch.

.PARAMETER Prune
  Remove the repo-local legacy target\ (superseded by the unified cache)
  and codeness temp dirs under $env:TEMP older than 7 days.

.PARAMETER Clean
  Run `cargo clean` on the unified cache (full rebuild afterwards).
  Asks for confirmation unless -Force is given.

.PARAMETER CheckOnly
  Exit 1 when free space on the cache drive is below -MinFreeGB.
  Intended as a pre-build guard in test/release scripts.

.PARAMETER RegisterWeekly
  Register a Windows scheduled task ("CodenessDiskPrune", Mondays 04:00)
  that runs this script with -Prune. Safe to re-run (replaces the task).

.PARAMETER MinFreeGB
  Free-space floor for -CheckOnly, in GiB. Default 20.

.EXAMPLE
  powershell -File scripts\disk.ps1
  powershell -File scripts\disk.ps1 -Prune
  powershell -File scripts\disk.ps1 -CheckOnly -MinFreeGB 20
#>
param(
    [switch]$Prune,
    [switch]$Clean,
    [switch]$CheckOnly,
    [switch]$RegisterWeekly,
    [switch]$Force,
    [int]$MinFreeGB = 20
)

$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$unified  = Join-Path (Split-Path -Parent $repoRoot) 'cargo-target-codeness'
$legacy   = Join-Path $repoRoot 'target'

function Get-DirBytes {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return 0 }
    $sum = Get-ChildItem -LiteralPath $Path -Recurse -Force -File -ErrorAction SilentlyContinue |
        Measure-Object -Property Length -Sum
    if ($null -eq $sum.Sum) { return 0 }
    return [long]$sum.Sum
}

function Format-GB {
    param([long]$Bytes)
    return '{0:N2} GiB' -f ($Bytes / 1GB)
}

function Test-Truthy {
    param([switch]$Switch)
    return $Switch.IsPresent
}

$driveLetter = ($unified -split ':')[0]
$drive = Get-PSDrive -Name $driveLetter
$freeBytes = [long]$drive.Free
$needBytes = [long]$MinFreeGB * 1GB

Write-Host '== Codeness disk report =='
Write-Host ("Unified cache : {0}  [{1}]" -f $unified, (Format-GB (Get-DirBytes $unified)))
Write-Host ("Legacy target : {0}  [{1}]" -f $legacy, (Format-GB (Get-DirBytes $legacy)))
Write-Host ("Free on {0}: : {1}  (floor {2} GiB)" -f $driveLetter, (Format-GB $freeBytes), $MinFreeGB)

if ($CheckOnly) {
    if ($freeBytes -lt $needBytes) {
        Write-Host ("ERROR: only {0} free on {1} - below the {2} GiB floor. Run scripts\disk.ps1 -Prune or -Clean." -f (Format-GB $freeBytes), $driveLetter, $MinFreeGB) -ForegroundColor Red
        exit 1
    }
    Write-Host 'OK: free-space floor satisfied.' -ForegroundColor Green
    exit 0
}

if ($Prune) {
    # Only prune the legacy in-repo target once the unified cache exists;
    # otherwise the next build would pay a full rebuild for no gain.
    if ((Test-Path -LiteralPath $legacy) -and (Test-Path -LiteralPath $unified)) {
        Write-Host 'Pruning legacy repo-local target\ ...'
        Remove-Item -LiteralPath $legacy -Recurse -Force
        Write-Host 'Legacy target removed.'
    } else {
        Write-Host 'Nothing to prune (legacy target absent or unified cache not created yet).'
    }
    $cutoff = (Get-Date).AddDays(-7)
    $stale = Get-ChildItem -Path $env:TEMP -Directory -Filter 'codeness-*' -ErrorAction SilentlyContinue |
        Where-Object { $_.LastWriteTime -lt $cutoff }
    foreach ($dir in $stale) {
        Write-Host ("Removing stale temp dir {0}" -f $dir.FullName)
        Remove-Item -LiteralPath $dir.FullName -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if ($Clean) {
    $doIt = (Test-Truthy $Force)
    if (-not $doIt) {
        $answer = Read-Host 'cargo clean deletes the whole unified cache. Continue? [y/N]'
        $doIt = ($answer -match '^(y|yes)$')
    }
    if ($doIt) {
        Push-Location $repoRoot
        try { cargo clean } finally { Pop-Location }
        Write-Host 'Unified cache cleaned.'
    } else {
        Write-Host 'Clean skipped.'
    }
}

if ($RegisterWeekly) {
    $taskName = 'CodenessDiskPrune'
    $ps = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $command = '"{0}" -NoProfile -ExecutionPolicy Bypass -File "{1}" -Prune -Force' -f $ps, $PSCommandPath
    & schtasks.exe /Create /TN $taskName /TR $command /SC WEEKLY /D MON /ST 04:00 /F | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "schtasks failed with exit code $LASTEXITCODE" }
    Write-Host ("Registered weekly task '{0}' (Mondays 04:00): prune legacy target + stale temp dirs." -f $taskName)
}

Write-Host 'Done.'
