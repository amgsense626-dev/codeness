@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0.." || exit /b 1

echo CodeNess storage cleanup
echo.
echo   Y - Remove expired workspace scratch and Cargo target build artifacts
echo   N - Remove expired workspace scratch only (Cargo registry cache is kept)
echo.
set /p CLEAN_TARGET="Clean Cargo target artifacts? (y/n): "
echo.

if /i "%CLEAN_TARGET%"=="y" (
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" clean -CargoTarget
) else (
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" clean
)
set "rc=%errorlevel%"
popd
exit /b %rc%
