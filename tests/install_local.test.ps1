$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repoRoot = Split-Path -Parent $PSScriptRoot
$installer = Join-Path $repoRoot 'scripts\install-local.ps1'
$testRoot = Join-Path $repoRoot ('target\install-local-test-' + [Guid]::NewGuid().ToString('N'))
$targetRoot = Join-Path $testRoot 'target'
$destination = Join-Path $testRoot 'bin'
$outside = 'C:\codeness-install-test-outside'
$environmentNames = @(
    'CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_HOME',
    'CARGO_TARGET_TMPDIR', 'TEMP', 'TMP', 'TMPDIR', 'npm_config_cache', 'RUSTUP_AUTO_INSTALL', 'CARGO_BUILD_TARGET'
)
$originalEnvironment = @{}
foreach ($name in $environmentNames) {
    $originalEnvironment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}
$originalCargo = Get-Item -LiteralPath 'Function:\cargo' -ErrorAction SilentlyContinue
$global:InstallLocalTestCargoCalls = [Collections.Generic.List[object]]::new()
$global:InstallLocalTestReportedTarget = $targetRoot
$global:InstallLocalTestBuildExitCode = 0
$global:InstallLocalTestPackageId = 'path+file:///fixture/codeness#0.0.0'
$global:InstallLocalTestArtifacts = @()
$testSucceeded = $false

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) {
        throw $Message
    }
}

function Assert-Throws {
    param([scriptblock]$Action, [string]$Pattern)
    $caught = $null
    try {
        & $Action
    }
    catch {
        $caught = $_.Exception.Message
    }
    Assert-True ($null -ne $caught -and $caught -match $Pattern) "expected error matching $Pattern; received: $caught"
}

function global:cargo {
    $arguments = @($args | ForEach-Object { [string]$_ })
    $environment = @{}
    foreach ($name in @('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_HOME', 'TEMP', 'TMP', 'TMPDIR', 'npm_config_cache')) {
        $environment[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    }
    $global:InstallLocalTestCargoCalls.Add([pscustomobject]@{
        Arguments = $arguments
        Directory = (Get-Location).Path
        Environment = $environment
    })
    $global:LASTEXITCODE = 0
    if ($arguments[0] -eq 'metadata') {
        @{
            target_directory = $global:InstallLocalTestReportedTarget
            packages = @(@{ name = 'codeness'; id = $global:InstallLocalTestPackageId; manifest_path = (Join-Path $repoRoot 'Cargo.toml') })
        } | ConvertTo-Json -Compress -Depth 5
    }
    elseif ($arguments[0] -eq 'build') {
        foreach ($artifact in $global:InstallLocalTestArtifacts) { $artifact | ConvertTo-Json -Compress -Depth 5 }
        $global:LASTEXITCODE = $global:InstallLocalTestBuildExitCode
    }
    else {
        throw "unexpected Cargo operation: $($arguments[0])"
    }
}

try {
    $resolvedTestRoot = [IO.Path]::GetFullPath($testRoot)
    $workspacePrefix = [IO.Path]::GetFullPath($repoRoot).TrimEnd('\') + '\'
    Assert-True ($resolvedTestRoot.StartsWith($workspacePrefix, [StringComparison]::OrdinalIgnoreCase)) 'test directory must stay inside the repository'
    Assert-True ($resolvedTestRoot.StartsWith('E:\claudex\', [StringComparison]::OrdinalIgnoreCase)) 'test directory must stay under E:\claudex'
    New-Item -ItemType Directory -Force -Path (Join-Path $targetRoot 'release') | Out-Null
    Set-Content -LiteralPath (Join-Path $targetRoot 'release\codeness.exe') -Value 'mock binary; never executed' -Encoding Ascii
    $qualifiedBinary = Join-Path $targetRoot 'aarch64-pc-windows-msvc\release\codeness.exe'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $qualifiedBinary) | Out-Null
    Set-Content -LiteralPath $qualifiedBinary -Value 'fresh target-qualified mock binary; never executed' -Encoding Ascii
    $global:InstallLocalTestArtifacts = @(@{
        reason = 'compiler-artifact'; package_id = $global:InstallLocalTestPackageId
        target = @{ name = 'codeness'; kind = @('bin') }; executable = $qualifiedBinary
    })

    $env:CARGO_TARGET_DIR = $targetRoot
    $env:CARGO_BUILD_TARGET_DIR = $targetRoot
    $env:CARGO_BUILD_BUILD_DIR = $targetRoot
    $env:CARGO_HOME = Join-Path $testRoot 'cargo-home'
    $env:CARGO_BUILD_TARGET = 'aarch64-pc-windows-msvc'

    foreach ($name in @('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_HOME')) {
        $previous = [Environment]::GetEnvironmentVariable($name, 'Process')
        [Environment]::SetEnvironmentVariable($name, $outside, 'Process')
        $global:InstallLocalTestCargoCalls.Clear()
        Assert-Throws { & $installer -Destination $destination -SkipVerify } 'refusing to write outside'
        Assert-True ($global:InstallLocalTestCargoCalls.Count -eq 0) "$name was not rejected before Cargo"
        Assert-True (-not (Test-Path -LiteralPath $destination)) 'rejected configuration created the destination'
        [Environment]::SetEnvironmentVariable($name, $previous, 'Process')
    }
    Write-Host 'PASS: outside Cargo target/build/cache paths are rejected before any Cargo operation'

    $global:InstallLocalTestCargoCalls.Clear()
    $beforeTemp = $env:TEMP
    $beforeNpmCache = $env:npm_config_cache
    Push-Location $testRoot
    try {
        & $installer -Destination $destination -NoBuild -SourceBinary (Join-Path $targetRoot 'release\codeness.exe') -SkipVerify
        Assert-True ((Get-Location).Path -eq $testRoot) 'installer changed the calling directory'
    }
    finally {
        Pop-Location
    }
    Assert-True ($global:InstallLocalTestCargoCalls.Count -eq 1) '-NoBuild did not limit Cargo to metadata'
    $metadata = $global:InstallLocalTestCargoCalls[0]
    Assert-True ($metadata.Arguments[0] -eq 'metadata') 'first Cargo operation was not metadata'
    $manifestIndex = [Array]::IndexOf($metadata.Arguments, '--manifest-path')
    Assert-True ($manifestIndex -ge 0) 'metadata did not include --manifest-path'
    Assert-True ($metadata.Arguments[$manifestIndex + 1] -eq (Join-Path $repoRoot 'Cargo.toml')) 'metadata selected the wrong manifest'
    Assert-True ($metadata.Directory -eq $repoRoot) 'metadata did not run in the repository'
    foreach ($name in $metadata.Environment.Keys) {
        Assert-True ($metadata.Environment[$name].StartsWith('E:\claudex\', [StringComparison]::OrdinalIgnoreCase)) "$name escaped the allowed root"
    }
    Assert-True ($env:TEMP -eq $beforeTemp) 'installer did not restore TEMP'
    Assert-True ($env:npm_config_cache -eq $beforeNpmCache) 'installer did not restore the npm cache'
    Assert-True ((Get-FileHash -LiteralPath (Join-Path $destination 'codeness.exe')).Hash -eq (Get-FileHash -LiteralPath (Join-Path $targetRoot 'release\codeness.exe')).Hash) 'installed bytes differ from the source'
    Write-Host 'PASS: -NoBuild resolves metadata from another directory and scopes/restores writable paths'
    $global:InstallLocalTestCargoCalls.Clear()
    Assert-Throws { & $installer -Destination $destination -NoBuild -SkipVerify } '-NoBuild requires -SourceBinary'
    Assert-Throws { & $installer -Destination $destination -NoBuild -SourceBinary $outside -SkipVerify } 'refusing to write outside'
    Assert-Throws { & $installer -Destination $destination -SourceBinary $qualifiedBinary -SkipVerify } '-SourceBinary is supported only with -NoBuild'
    Assert-True ($global:InstallLocalTestCargoCalls.Count -eq 0) 'Ambiguous NoBuild started Cargo'
    Write-Host 'PASS: -NoBuild requires an explicit executable instead of guessing target configuration'

    $global:InstallLocalTestCargoCalls.Clear()
    $global:InstallLocalTestReportedTarget = $outside
    Assert-Throws { & $installer -Destination $destination -SkipVerify } 'refusing to write outside'
    Assert-True ($global:InstallLocalTestCargoCalls.Count -eq 1) 'unexpected build after metadata reported an outside target'
    $global:InstallLocalTestReportedTarget = $targetRoot
    Write-Host 'PASS: an outside metadata target is rejected before the build'

    $global:InstallLocalTestCargoCalls.Clear()
    & $installer -Destination $destination -SkipVerify
    Assert-True ($global:InstallLocalTestCargoCalls.Count -eq 2) 'expected metadata followed by one build'
    $build = $global:InstallLocalTestCargoCalls[1]
    Assert-True ($build.Arguments[0] -eq 'build') 'metadata was not followed by a build'
    $targetIndex = [Array]::IndexOf($build.Arguments, '--target-dir')
    $manifestIndex = [Array]::IndexOf($build.Arguments, '--manifest-path')
    Assert-True ($targetIndex -ge 0 -and $build.Arguments[$targetIndex + 1] -eq $targetRoot) 'build did not pin --target-dir'
    Assert-True ($manifestIndex -ge 0 -and $build.Arguments[$manifestIndex + 1] -eq (Join-Path $repoRoot 'Cargo.toml')) 'build did not pin --manifest-path'
    Assert-True ($build.Arguments -contains '--message-format=json-render-diagnostics') 'build did not request executable artifact evidence'
    $installed = Join-Path $destination 'codeness.exe'
    Assert-True ((Get-FileHash -LiteralPath $installed).Hash -eq (Get-FileHash -LiteralPath $qualifiedBinary).Hash) 'Installer copied the stale unqualified executable instead of Cargo artifact'
    Assert-True ((Get-FileHash -LiteralPath $installed).Hash -ne (Get-FileHash -LiteralPath (Join-Path $targetRoot 'release\codeness.exe')).Hash) 'Target-qualified build selected stale unqualified bytes'
    Write-Host 'PASS: build pins manifest/target and installs Cargo target-qualified executable artifact'

    $installedHash = (Get-FileHash -LiteralPath $installed).Hash
    $validArtifact = $global:InstallLocalTestArtifacts[0]
    $siblingBinary = Join-Path $testRoot 'outside-target\codeness.exe'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $siblingBinary) | Out-Null
    Set-Content -LiteralPath $siblingBinary -Value 'ambiguous executable; never executed' -Encoding Ascii
    foreach ($case in @(
        @{ Artifacts = @(); Pattern = 'did not report exactly one executable' },
        @{ Artifacts = @(@{ reason = 'compiler-artifact'; package_id = 'another-package'; target = @{ name = 'codeness'; kind = @('bin') }; executable = $qualifiedBinary }); Pattern = 'did not report exactly one executable' },
        @{ Artifacts = @(@{ reason = 'compiler-artifact'; package_id = $global:InstallLocalTestPackageId; target = @{ name = 'another-bin'; kind = @('bin') }; executable = $qualifiedBinary }); Pattern = 'did not report exactly one executable' },
        @{ Artifacts = @(@{ reason = 'compiler-artifact'; package_id = $global:InstallLocalTestPackageId; target = @{ name = 'codeness'; kind = @('lib') }; executable = $qualifiedBinary }); Pattern = 'did not report exactly one executable' },
        @{ Artifacts = @(@{ reason = 'compiler-artifact'; package_id = $global:InstallLocalTestPackageId; target = @{ name = 'codeness'; kind = @('bin') }; executable = 'C:\outside\codeness.exe' }); Pattern = 'refusing to write outside' },
        @{ Artifacts = @(@{ reason = 'compiler-artifact'; package_id = $global:InstallLocalTestPackageId; target = @{ name = 'codeness'; kind = @('bin') }; executable = $siblingBinary }); Pattern = 'outside the pinned target directory' },
        @{ Artifacts = @(@{ reason = 'compiler-artifact'; package_id = $global:InstallLocalTestPackageId; target = @{ name = 'codeness'; kind = @('bin') }; executable = (Join-Path $targetRoot 'missing\codeness.exe') }); Pattern = 'binary is missing' }
    )) {
        $global:InstallLocalTestArtifacts = $case.Artifacts
        Assert-Throws { & $installer -Destination $destination -SkipVerify } $case.Pattern
        Assert-True ((Get-FileHash -LiteralPath $installed).Hash -eq $installedHash) 'Rejected artifact replaced installed bytes'
        Assert-True (@(Get-ChildItem -LiteralPath $destination -Filter 'codeness.exe.new-*').Count -eq 0) 'Rejected artifact left a staged executable'
    }
    $secondBinary = Join-Path $targetRoot 'second\codeness.exe'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $secondBinary) | Out-Null
    Set-Content -LiteralPath $secondBinary -Value 'second executable; never executed' -Encoding Ascii
    $global:InstallLocalTestArtifacts = @($validArtifact, @{
        reason = 'compiler-artifact'; package_id = $global:InstallLocalTestPackageId
        target = @{ name = 'codeness'; kind = @('bin') }; executable = $secondBinary
    })
    Assert-Throws { & $installer -Destination $destination -SkipVerify } 'did not report exactly one executable'
    Assert-True ((Get-FileHash -LiteralPath $installed).Hash -eq $installedHash) 'Ambiguous artifact replaced installed bytes'
    $global:InstallLocalTestArtifacts = @($validArtifact)
    Write-Host 'PASS: missing, wrong-package/bin/kind, outside, target-escaping and ambiguous artifacts preserve installed bytes'

    $global:InstallLocalTestCargoCalls.Clear()
    $global:InstallLocalTestBuildExitCode = 37
    Assert-Throws { & $installer -Destination $destination -SkipVerify } 'cargo build failed with exit code 37'
    Assert-True ($env:TEMP -eq $beforeTemp) 'failed build did not restore TEMP'
    Assert-True ($env:npm_config_cache -eq $beforeNpmCache) 'failed build did not restore the npm cache'
    Write-Host 'PASS: failed builds restore the calling environment'
    $testSucceeded = $true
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
    if ($null -ne $originalCargo) {
        Set-Item -LiteralPath 'Function:\global:cargo' -Value $originalCargo.ScriptBlock
    }
    else {
        Remove-Item -LiteralPath 'Function:\cargo' -ErrorAction SilentlyContinue
    }
    Remove-Variable -Name InstallLocalTestCargoCalls, InstallLocalTestReportedTarget, InstallLocalTestBuildExitCode, InstallLocalTestPackageId, InstallLocalTestArtifacts -Scope Global
    $resolvedTestRoot = [IO.Path]::GetFullPath($testRoot)
    $workspacePrefix = [IO.Path]::GetFullPath($repoRoot).TrimEnd('\') + '\'
    if (-not $resolvedTestRoot.StartsWith($workspacePrefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "refusing to remove a test directory outside the repository: $resolvedTestRoot"
    }
    if ($testSucceeded -and (Test-Path -LiteralPath $resolvedTestRoot)) {
        Remove-Item -LiteralPath $resolvedTestRoot -Recurse -Force
    }
    elseif (Test-Path -LiteralPath $resolvedTestRoot) {
        Write-Warning "Failed installer fixture evidence retained at $resolvedTestRoot"
    }
}
