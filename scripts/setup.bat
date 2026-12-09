@echo off
REM First-time setup script for CodeNess development

setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0.." || exit /b 1

echo ========================================
echo CodeNess Development Setup
echo ========================================
echo.

REM Check Rust installation
echo [1/5] Checking Rust installation...
rustc --version >nul 2>&1
if errorlevel 1 (
    echo ERROR: Rust is not installed.
    echo Please install from https://rustup.rs/
    popd
    exit /b 1
)
echo Rust version:
rustc --version
echo.

REM Check Rust version
echo [2/5] Checking Rust version...
for /f "tokens=2" %%i in ('rustc --version') do set RUST_VERSION=%%i
echo Current version: %RUST_VERSION%
echo Required: 1.98+ (Cargo.toml rust-version; rust-toolchain.toml pins the exact build toolchain)
for /f "tokens=1,2 delims=." %%a in ("%RUST_VERSION%") do (
    if "%%a"=="1" if %%b LSS 98 (
        echo ERROR: Rust 1.98 or newer is required, found %RUST_VERSION%.
        echo Run rustup toolchain install to get the pinned toolchain from rust-toolchain.toml.
        popd
        exit /b 1
    )
)
echo.

REM Install the pinned toolchain if requested (never floats to latest stable)
set /p UPDATE="Install pinned Rust toolchain from rust-toolchain.toml? (y/n): "
if /i "%UPDATE%"=="y" (
    echo Installing pinned toolchain...
    rustup toolchain install
    if errorlevel 1 goto failed
    echo.
)

REM Install cargo tools
echo [3/5] Installing useful cargo tools...
echo.
echo These tools are optional but recommended:
echo   - cargo-watch: Auto-rebuild on file changes
echo   - cargo-outdated: Check for outdated dependencies
echo   - cargo-audit: Security vulnerability scanning
echo.
set /p INSTALL_TOOLS="Install cargo tools? (y/n): "
if /i "%INSTALL_TOOLS%"=="y" (
    echo Installing cargo-watch...
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run install --locked cargo-watch
    if errorlevel 1 goto failed
    echo Installing cargo-outdated...
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run install --locked cargo-outdated
    if errorlevel 1 goto failed
    echo Installing cargo-audit...
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run install --locked cargo-audit
    if errorlevel 1 goto failed
    echo.
)

REM Setup config directory
echo [4/5] Setting up config directory...
set CODENESS_DIR=%USERPROFILE%\.codeness
if not exist "%CODENESS_DIR%" (
    mkdir "%CODENESS_DIR%"
    echo Created %CODENESS_DIR%
)
if not exist "%CODENESS_DIR%\sessions" (
    mkdir "%CODENESS_DIR%\sessions"
    echo Created %CODENESS_DIR%\sessions
)
echo Config directory ready.
echo.

REM Check for API key
echo [5/5] Checking API key...
if "%ANTHROPIC_API_KEY%"=="" (
    echo WARNING: ANTHROPIC_API_KEY environment variable not set.
    echo.
    echo To set it temporarily (this session only):
    echo   set ANTHROPIC_API_KEY=sk-ant-your-key-here
    echo.
    echo To set it permanently:
    echo   1. Search "Environment Variables" in Windows
    echo   2. Add ANTHROPIC_API_KEY with your key
    echo   3. Restart terminal
    echo.
    echo Or add to config file: %CODENESS_DIR%\config.json
    echo   {"anthropicApiKey": "sk-ant-your-key-here"}
    echo.
) else (
    echo API key found in environment.
)
echo.

REM Initial build
echo ========================================
echo Setup complete! Ready to build.
echo ========================================
echo.
set /p BUILD="Run initial build? (y/n): "
if /i "%BUILD%"=="y" (
    echo Building...
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run build --locked
    if errorlevel 1 goto failed
    echo.
    echo Build complete!
    echo.
)

echo ========================================
echo Next Steps:
echo ========================================
echo.
echo Development:
echo   scripts\dev.bat build        - Build debug version
echo   scripts\dev.bat run -- -p "test"  - Run with args
echo   scripts\dev.bat test         - Run tests
echo.
echo Quick start:
echo   scripts\dev.bat run -- --help
echo   scripts\dev.bat run -- --model claude-sonnet-4-20250514
echo.
echo See README.md for setup details.
echo.

popd
exit /b 0

:failed
set "rc=%errorlevel%"
popd
exit /b %rc%
