@echo off
rem One-shot entry for a fresh Windows box: bypasses the PowerShell execution policy
rem (default Restricted blocks unsigned .ps1) and forwards every argument to install.ps1.
rem Usage: scripts\install.cmd [ys-agent^|weixin-channel^|all] [-DryRun] [-Dest DIR] [-Uninstall] [-NoPath]
rem NOTE: keep this file ASCII-only -- cmd.exe decodes it with the console code page.
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1" %*
set "RC=%ERRORLEVEL%"
endlocal & exit /b %RC%
