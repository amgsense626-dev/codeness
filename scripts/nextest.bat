@echo off
REM Run the cargo-nextest suite with a clean environment.
REM
REM The serial groups live in .config/nextest.toml; this wrapper only clears
REM host-injected provider variables; workspace.ps1 owns storage/retention.
REM It never retries: a flaky test fails the lane.
REM
REM Usage:
REM   scripts\nextest.bat            Run the whole suite
REM   scripts\nextest.bat unit       Run the codeness binary's unit tests only
REM   scripts\nextest.bat clean      Remove expired owned scratch and exit
REM   scripts\nextest.bat help       Show this text

setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0.." || exit /b 1

set "mode=%~1"
if "%mode%"=="" set "mode=all"
if /i "%mode%"=="help" goto help
if /i "%mode%"=="--help" goto help
if /i "%mode%"=="clean" goto clean
if /i "%mode%"=="all" goto check_tool
if /i "%mode%"=="unit" goto check_tool
if /i "%mode%"=="bin" goto check_tool
goto invalid

:check_tool
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run nextest --version >nul 2>&1
if errorlevel 1 (
    >&2 echo cargo-nextest is not installed.
    >&2 echo Install it with: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\workspace.ps1 run install cargo-nextest --locked
    set "rc=3"
    goto finish
)

call :clear_host_env

REM The unit tests, including the shell-background group, live in the codeness
REM binary target; integration harnesses run in the cargo lanes.
if /i "%mode%"=="all" (
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run nextest run --locked --all-features
) else (
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run nextest run --locked --all-features -E "binary(codeness)"
)
set "rc=%errorlevel%"
goto finish

:clean
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" clean
set "rc=%errorlevel%"
goto finish

:clear_host_env
REM A developer shell or runner image can inject provider/model/effort
REM variables that change resolution before product code runs. Clear them so
REM the suite sees the same environment as CI. Never print their values.
for %%V in (
    CLAUDE_CODE_EFFORT_LEVEL
    CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS
    CLAUDE_CODE_DISABLE_FAST_MODE
    CLAUDE_CODE_SUBAGENT_MODEL
    CLAUDE_CODE_OAUTH_TOKEN
    CLAUDE_CODE_USE_BEDROCK
    CLAUDE_CODE_USE_VERTEX
    CLAUDE_CODE_USE_FOUNDRY
    CLAUDE_CONFIG_DIR
    ANTHROPIC_API_KEY
    ANTHROPIC_AUTH_TOKEN
    ANTHROPIC_BASE_URL
    OPENAI_API_KEY
    OPENAI_BASE_URL
    BEDROCK_BASE_URL
    VERTEX_BASE_URL
    ANTHROPIC_VERTEX_PROJECT_ID
    ANTHROPIC_FOUNDRY_BASE_URL
    ANTHROPIC_FOUNDRY_RESOURCE
    CODENESS_API_KEY
    CODENESS_API_FORMAT
    CODENESS_BASE_URL
    CODENESS_MODEL
    CODENESS_CONFIG_DIR
    CODENESS_BEDROCK_BEARER_TOKEN
    CODENESS_VERTEX_ACCESS_TOKEN
    DOGE_API_KEY
    DOGE_BASE_URL
    MAX_THINKING_TOKENS
) do set "%%V="
exit /b 0

:help
echo Run the cargo-nextest suite with a clean environment.
echo.
echo Usage: nextest.bat [mode]
echo   all    Run every test target (default)
echo   unit   Run only the codeness binary's unit tests
echo   clean  Remove expired workspace-owned scratch and exit
echo   help   Show this text
echo.
echo Serial groups and slow-timeouts: .config/nextest.toml
set "rc=0"
goto finish

:invalid
>&2 echo Invalid nextest mode. Run scripts\nextest.bat help for usage.
set "rc=2"
goto finish

:finish
popd
exit /b %rc%
