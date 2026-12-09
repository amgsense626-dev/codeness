@echo off
REM Build release version with optimizations

setlocal EnableExtensions DisableDelayedExpansion

set "PRINT_TARGET_DIR="
if /i "%~1"=="--print-target-dir" set "PRINT_TARGET_DIR=1"
if not "%~1"=="" if not defined PRINT_TARGET_DIR goto usage
if not "%~2"=="" goto usage

pushd "%~dp0.." || exit /b 1

if defined PRINT_TARGET_DIR goto release
choice /c YN /n /m "Build the CodeNess release binary? [Y/N] "
set "RC=%ERRORLEVEL%"
if "%RC%"=="2" goto cancelled
if not "%RC%"=="1" goto finish

:release
set "CODENESS_WORKSPACE_WRAPPER=%~dp0workspace.ps1"
powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command ^
  "$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false);" ^
  "$targetDir = (& $env:CODENESS_WORKSPACE_WRAPPER status).Target; if ([string]::IsNullOrWhiteSpace($targetDir)) { throw 'Missing pinned Cargo target directory.' };" ^
  "if ($env:PRINT_TARGET_DIR) { [Console]::WriteLine($targetDir); exit 0 };" ^
  "Write-Host ('Cargo target directory: ' + $targetDir); $artifact = $null;" ^
  "& $env:CODENESS_WORKSPACE_WRAPPER run build --locked --release --bin codeness --message-format=json-render-diagnostics | ForEach-Object {" ^
  "    $message = $_ | ConvertFrom-Json;" ^
  "    if ($message.reason -eq 'compiler-artifact' -and $message.target.name -eq 'codeness' -and $message.target.kind -contains 'bin' -and $message.executable) {" ^
  "        $artifact = $message.executable" ^
  "    }" ^
  "}; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE };" ^
  "if (-not $artifact -or -not (Test-Path -LiteralPath $artifact -PathType Leaf)) { throw 'Cargo did not report an existing codeness executable.' };" ^
  "& $artifact --version; if ($LASTEXITCODE -ne 0) { throw 'Release binary --version smoke test failed.' };" ^
  "Write-Host ('Built: ' + $artifact)"
set "RC=%ERRORLEVEL%"

:finish
popd
exit /b %RC%

:cancelled
echo Cancelled.
set "RC=0"
goto finish

:usage
>&2 echo Usage: release.bat [--print-target-dir]
exit /b 2
