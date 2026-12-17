@echo off
setlocal DisableDelayedExpansion
if "%~1"=="" goto usage
if "%~2"=="" goto usage
if not exist "%~f1" (
    echo Build akort-desktop.exe or pass its installed path. 1>&2
    exit /b 2
)
if not exist "%~f2\session.token" (
    echo Start akortd with the same state directory. The session token file is missing. 1>&2
    exit /b 2
)
"%~f1" --backend grpc://127.0.0.1:50051 --token-file "%~f2\session.token"
exit /b %errorlevel%

:usage
echo Usage: Launch-AkortWindows.cmd ^<desktop.exe^> ^<state directory^> 1>&2
exit /b 2
