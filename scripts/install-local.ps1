<#
.SYNOPSIS
    Build the local CodeNess release binary and install it for this checkout.

.DESCRIPTION
    Builds the release binary from this repository and copies Cargo's reported executable to
    `E:\claudex\bin\codeness.exe`. The copy is staged beside the destination
    and moved into place, so a failed build never leaves a truncated binary.

    `-Alias` also rewrites `E:\claudex\bin\claudex.cmd` as a thin forwarder to
    the same `codeness.exe`. This keeps the old `claudex` command working
    without pointing it at a stale `target\release\claudex.exe`.

    The script never changes PATH, never runs a machine-wide installer, and
    refuses destinations or Cargo build/cache directories outside E:\claudex.
    Temporary files and the npm cache are pinned below E:\claudex while the
    install runs; the caller's environment is restored afterwards.

.PARAMETER Destination
    Directory receiving `codeness.exe`. Must be E:\claudex or below.

.PARAMETER Alias
    Write `claudex.cmd` in the destination directory as a forwarder.

.PARAMETER NoBuild
    Reuse an already-built binary instead of running Cargo. Specify its exact
    path with -SourceBinary, including a target triple directory when applicable.

.PARAMETER SourceBinary
    Explicit existing executable to install with -NoBuild. Must be below E:\claudex.

.PARAMETER SkipVerify
    Skip running the copied binary with `--version`.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-local.ps1

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-local.ps1 -Alias
#>
[CmdletBinding()]
param(
    [string]$Destination = 'E:\claudex\bin',
    [switch]$Alias,
    [switch]$NoBuild,
    [string]$SourceBinary,
    [switch]$SkipVerify
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$AllowedRoot = 'E:\claudex'
$RepoRoot = Split-Path -Parent $PSScriptRoot

function Resolve-UnderAllowedRoot {
    param([Parameter(Mandatory = $true)][string]$Path)

    $full = [IO.Path]::GetFullPath($Path).TrimEnd('\')
    $root = [IO.Path]::GetFullPath($AllowedRoot).TrimEnd('\')
    $comparison = [StringComparison]::OrdinalIgnoreCase
    if ($full -ne $root -and -not $full.StartsWith($root + '\', $comparison)) {
        throw "refusing to write outside $AllowedRoot`: $full"
    }
    $ancestor = $full
    while ($ancestor.Length -ge $root.Length) {
        if (Test-Path -LiteralPath $ancestor) {
            $item = Get-Item -LiteralPath $ancestor -Force
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "refusing a reparse-point path: $ancestor"
            }
        }
        if ($ancestor -eq $root) {
            break
        }
        $ancestor = Split-Path -Parent $ancestor
    }
    return $full
}

$Destination = Resolve-UnderAllowedRoot $Destination
$RepoRoot = Resolve-UnderAllowedRoot $RepoRoot
if ($NoBuild -and [string]::IsNullOrWhiteSpace($SourceBinary)) {
    throw '-NoBuild requires -SourceBinary with the exact existing executable path; Cargo target configuration may place it in a target-triple directory.'
}
if (-not $NoBuild -and -not [string]::IsNullOrWhiteSpace($SourceBinary)) {
    throw '-SourceBinary is supported only with -NoBuild.'
}
if ($NoBuild) { $SourceBinary = Resolve-UnderAllowedRoot $SourceBinary }

$manifest = Join-Path $RepoRoot 'Cargo.toml'
if (-not (Test-Path -LiteralPath $manifest -PathType Leaf)) {
    throw "Cargo.toml not found at $manifest; run this script from the CodeNess checkout"
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw 'cargo is not on PATH; install Rust or run from a cargo-enabled shell'
}

$targetDirectory = Join-Path $RepoRoot 'target'
if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    $targetDirectory = $env:CARGO_TARGET_DIR
}
$targetDirectory = Resolve-UnderAllowedRoot $targetDirectory

foreach ($name in @('CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR')) {
    $value = [Environment]::GetEnvironmentVariable($name, 'Process')
    if (-not [string]::IsNullOrWhiteSpace($value)) {
        Resolve-UnderAllowedRoot $value | Out-Null
    }
}
$cargoHome = Join-Path $AllowedRoot 'cargo-home'
if (-not [string]::IsNullOrWhiteSpace($env:CARGO_HOME)) {
    $cargoHome = $env:CARGO_HOME
}
$cargoHome = Resolve-UnderAllowedRoot $cargoHome
$tempDirectory = Resolve-UnderAllowedRoot (Join-Path $targetDirectory 'install-temp')
$npmCache = Resolve-UnderAllowedRoot (Join-Path $AllowedRoot 'npm-cache')

$scopedEnvironment = @{
    CARGO_TARGET_DIR = $targetDirectory
    CARGO_BUILD_TARGET_DIR = $targetDirectory
    CARGO_BUILD_BUILD_DIR = $targetDirectory
    CARGO_HOME = $cargoHome
    CARGO_TARGET_TMPDIR = $tempDirectory
    TEMP = $tempDirectory
    TMP = $tempDirectory
    TMPDIR = $tempDirectory
    npm_config_cache = $npmCache
    RUSTUP_AUTO_INSTALL = '0'
}
$originalEnvironment = @{}
foreach ($name in $scopedEnvironment.Keys) {
    $originalEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}

try {
    foreach ($name in $scopedEnvironment.Keys) {
        [Environment]::SetEnvironmentVariable($name, $scopedEnvironment[$name], 'Process')
    }
    New-Item -ItemType Directory -Force -Path $tempDirectory, $cargoHome | Out-Null

    Push-Location $RepoRoot
    try {
        $metadata = & cargo metadata --format-version 1 --no-deps --locked --manifest-path $manifest
        if ($LASTEXITCODE -ne 0) {
            throw "cargo metadata failed with exit code $LASTEXITCODE"
        }
        $metadataDocument = $metadata | ConvertFrom-Json
        $reportedTarget = $metadataDocument.target_directory
        if (-not $reportedTarget) {
            throw 'cargo metadata did not report a target directory'
        }
        $reportedTarget = Resolve-UnderAllowedRoot $reportedTarget
        if ($reportedTarget -ne $targetDirectory) {
            throw "cargo metadata target differs from the pinned target directory: $reportedTarget"
        }

        if (-not $NoBuild) {
            $packages = @($metadataDocument.packages | Where-Object {
                $_.name -eq 'codeness' -and [IO.Path]::GetFullPath($_.manifest_path) -eq $manifest
            })
            if ($packages.Count -ne 1) {
                throw 'cargo metadata did not identify this checkout as exactly one codeness package'
            }
            $packageId = [string]$packages[0].id
            if ([string]::IsNullOrWhiteSpace($packageId)) {
                throw 'cargo metadata did not report the codeness package ID'
            }
            Write-Host "Building release binary in $RepoRoot ..."
            $buildOutput = @(& cargo build --locked --release --bin codeness --manifest-path $manifest --target-dir $targetDirectory --message-format=json-render-diagnostics)
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build failed with exit code $LASTEXITCODE"
            }
            $artifacts = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
            foreach ($line in $buildOutput) {
                try { $message = $line | ConvertFrom-Json -ErrorAction Stop }
                catch { throw "cargo build returned invalid JSON output: $($_.Exception.Message)" }
                if ($null -ne $message.PSObject.Properties['reason'] -and $message.reason -eq 'compiler-artifact' -and
                    $message.package_id -eq $packageId -and $message.target.name -eq 'codeness' -and
                    $message.target.kind -contains 'bin' -and $message.executable) {
                    $candidate = Resolve-UnderAllowedRoot ([string]$message.executable)
                    if (-not $candidate.StartsWith($targetDirectory.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
                        throw "Cargo executable is outside the pinned target directory: $candidate"
                    }
                    $null = $artifacts.Add($candidate)
                }
            }
            if ($artifacts.Count -ne 1) {
                throw 'Cargo did not report exactly one executable artifact for this checkout codeness binary; refusing a stale release-path fallback.'
            }
            foreach ($artifact in $artifacts) { $SourceBinary = $artifact }
        }
    }
    finally {
        Pop-Location
    }

    $source = Resolve-UnderAllowedRoot $SourceBinary
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
        throw "release binary is missing: $source"
    }
    $sourceInfo = Get-Item -LiteralPath $source
    if ($sourceInfo.Length -le 0) {
        throw "release binary is empty: $source"
    }

    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    $installed = Resolve-UnderAllowedRoot (Join-Path $Destination 'codeness.exe')
    $staged = Resolve-UnderAllowedRoot (Join-Path $Destination ("codeness.exe.new-{0}" -f $PID))

    try {
        Copy-Item -LiteralPath $source -Destination $staged -Force
        try {
            Move-Item -LiteralPath $staged -Destination $installed -Force
        }
        catch {
            throw "could not replace $installed (close any running codeness/claudex window and retry): $($_.Exception.Message)"
        }
    }
    finally {
        if (Test-Path -LiteralPath $staged) {
            Remove-Item -LiteralPath $staged -Force
        }
    }

    $hash = (Get-FileHash -LiteralPath $installed -Algorithm SHA256).Hash
    Write-Host ("Installed {0} ({1:N0} bytes, SHA256 {2})" -f $installed, $sourceInfo.Length, $hash)

    if ($Alias) {
        $aliasPath = Resolve-UnderAllowedRoot (Join-Path $Destination 'claudex.cmd')
    # Preserve the old command's config homes when this checkout still has
    # them, so `claudex` keeps using the configuration it used before the
    # rename. A user who wants the standard ~/.codeness home can unset these.
        $legacyHome = Join-Path $RepoRoot '.claudex-home'
        $claudeHome = Join-Path $RepoRoot '.claude-home'
        $aliasText = @"
@echo off
setlocal
if not defined CLAUDEX_CONFIG_DIR if exist "$legacyHome" set "CLAUDEX_CONFIG_DIR=$legacyHome"
if not defined CLAUDE_CONFIG_DIR if exist "$claudeHome" set "CLAUDE_CONFIG_DIR=$claudeHome"
"%~dp0codeness.exe" %*
exit /b %errorlevel%
"@
        Set-Content -LiteralPath $aliasPath -Value $aliasText -Encoding Ascii
        Write-Host "Wrote alias $aliasPath -> codeness.exe"
    }

    if (-not $SkipVerify) {
        Write-Host "Verifying installed binary ..."
        $version = & $installed --version
        if ($LASTEXITCODE -ne 0) {
            throw "installed binary failed --version with exit code $LASTEXITCODE"
        }
        Write-Host ("Version: {0}" -f ($version -join ' '))
    }

    Write-Host 'Done. This script did not modify PATH or run a global installer.'
}
finally {
    foreach ($name in $originalEnvironment.Keys) {
        if ($null -eq $originalEnvironment[$name]) {
            if (Test-Path -LiteralPath "Env:$name") {
                Remove-Item -LiteralPath "Env:$name"
            }
        }
        else {
            [Environment]::SetEnvironmentVariable($name, $originalEnvironment[$name], 'Process')
        }
    }
}
