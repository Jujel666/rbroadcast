@echo off
title rbroadcast perf log - Ctrl+C to stop
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0perflog.ps1" %*
pause
