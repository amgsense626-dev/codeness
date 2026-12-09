@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0.." || exit /b 1

set "targets="
set "harness="
if not "%~3"=="" goto invalid
if /i "%~1"=="unit" goto unit
if /i "%~1"=="integration" goto integration
if /i "%~1"=="specific" goto specific
if /i "%~1"=="serial" goto serial
if /i "%~1"=="serial-groups" goto serial_groups
if not "%~2"=="" goto invalid
if "%~1"=="" goto run
if /i "%~1"=="all" goto run
if /i "%~1"=="verbose" goto verbose
if /i "%~1"=="nocapture" goto nocapture
if /i "%~1"=="help" goto help
if /i "%~1"=="--help" goto help
goto invalid

:unit
set "targets=--bin codeness"
if "%~2"=="" goto run
goto named

:integration
set "targets=--test *"
if "%~2"=="" goto run
set "targets=--test"
goto named

:specific
if "%~2"=="" goto invalid
set "harness=-- --nocapture"
goto named

:serial
set "targets=--bin codeness"
set "harness=-- --test-threads=1"
if "%~2"=="" goto run
goto named

:serial_groups
if not "%~2"=="" goto invalid
call :clear_host_env
set "rc=0"
for /f "usebackq eol=# tokens=* delims=" %%G in ("scripts\serial-groups.txt") do (
    if not "%%G"=="" (
        echo.
        echo [serial] %%G
        powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run test --locked --all-features --bin codeness "%%G" -- --test-threads=1
        if errorlevel 1 (
            set "rc=1"
            goto finish
        )
    )
)
goto finish

:verbose
set "harness=-- --nocapture --test-threads=1"
goto run

:nocapture
set "harness=-- --nocapture"
goto run

:help
echo Usage: test.bat [mode] [name]
echo   all                    Run all tests ^(default^)
echo   unit [filter]          Run unit tests in the codeness binary
echo   integration [target]   Run all integration targets or one named target
echo   specific filter        Run matching tests across targets, with output
echo   serial [filter]        Run binary unit tests with one test thread
echo   serial-groups          Run every filter in scripts\serial-groups.txt
echo   verbose                Show test output and use one test thread
echo   nocapture              Show test output with normal parallelism
echo   See scripts\nextest.bat for grouped nextest runs ^(slow-timeouts^).
set "rc=0"
goto finish

:invalid
>&2 echo Invalid test arguments. Run test.bat --help for usage.
set "rc=2"
goto finish

:named
call :clear_host_env
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run test --locked %targets% "%~2" %harness%
set "rc=%errorlevel%"
goto finish

:run
call :clear_host_env
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0workspace.ps1" run test --locked %targets% %harness%
set "rc=%errorlevel%"
goto finish

:clear_host_env
REM Match CI: provider/model choices and credentials from the host must not
REM change test behavior. Values are cleared, never printed.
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

:finish
popd
exit /b %rc%
