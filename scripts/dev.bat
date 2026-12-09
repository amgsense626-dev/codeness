@echo off
REM Quick development workflow script

setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0.." || exit /b 1
set "rc=0"

echo ========================================
echo CodeNess Development Helper
echo ========================================
echo.

if "%1"=="" goto usage
if "%1"=="build" goto build
if "%1"=="run" goto run
if "%1"=="test" goto test
if "%1"=="check" goto check
if "%1"=="fmt" goto fmt
if "%1"=="clippy" goto clippy
if "%1"=="clean" goto clean
if "%1"=="doc" goto doc
goto usage

:usage
echo Usage: dev.bat [command]
echo.
echo Commands:
echo   build   - Build debug version (fast)
echo   run     - Build and run with args (e.g., dev run -- --help)
echo   test    - Run all tests
echo   check   - Quick compile check (no codegen)
echo   fmt     - Format code
echo   clippy  - Run linter
echo   clean   - Clean build artifacts
echo   doc     - Generate and open documentation
echo.
echo Examples:
echo   dev build
echo   dev run -- --model claude-sonnet-4-20250514 -p "test"
echo   dev test
goto end

:build
echo Building debug version...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run build --locked
set "rc=%errorlevel%"
goto end

:run
echo Building and running...
REM The helper's first argument is already Cargo's `run` command.
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" -Interactive run %*
set "rc=%errorlevel%"
goto end

:test
echo Running tests...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run test --locked -- --nocapture
set "rc=%errorlevel%"
goto end

:check
echo Running quick compile check...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run check --locked
set "rc=%errorlevel%"
goto end

:fmt
echo Formatting code...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run fmt
if errorlevel 1 goto failed
echo Checking formatting...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run fmt -- --check
set "rc=%errorlevel%"
goto end

:clippy
echo Running clippy linter...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run clippy --locked --all-targets --all-features
set "rc=%errorlevel%"
goto end

:clean
echo Cleaning build artifacts...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" clean -CargoTarget
set "rc=%errorlevel%"
goto end

:doc
echo Generating documentation...
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run doc --locked --no-deps --open
set "rc=%errorlevel%"
goto end

:failed
set "rc=%errorlevel%"

:end
popd
exit /b %rc%
