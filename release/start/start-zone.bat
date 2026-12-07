@echo off
rem Starts the zone in this folder. Close this window to stop it.
cd /d "%~dp0"
"%~dp0oss-server.exe" --zone "%~dp0zone"
pause
