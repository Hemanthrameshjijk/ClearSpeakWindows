@echo off
rem Double-click to install ClearSpeak: asks for administrator rights, fixes the TEMP folder access Windows
rem Installer needs (error 2503 / 2502), and writes a log to C:\ProgramData\ClearSpeak.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0Install-ClearSpeak.ps1" %*
