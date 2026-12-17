@echo off
setlocal DisableDelayedExpansion
"%~dp0Akort.exe" %*
exit /b %errorlevel%
