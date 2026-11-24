@echo off
setlocal
cd /d "%~dp0"
where pythonw >nul 2>nul
if %ERRORLEVEL% EQU 0 (
  start "" pythonw "%~dp0plc_simulator.py"
) else (
  python "%~dp0plc_simulator.py"
)
