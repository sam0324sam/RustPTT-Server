@echo off
rem RustPTT-Server for Windows. Double-click to run; press Ctrl+C or close the window to stop.
rem   start.bat        run in this window
rem   start.bat /log   append the server output to data\server.log instead (for Task Scheduler)
rem When the server exits with an error (a panic ends the whole process), it is started again
rem after 5 s. A clean stop (Ctrl+C) ends this script.
rem See README-windows.txt for the firewall and for starting the server at boot.
setlocal
cd /d "%~dp0"

rem ---- Settings: edit these, then start the server again ----------------------------------

rem Where the server keeps its state (TLS certificate, SuperUser password hash, channels),
rem uploaded logs, location history and APK updates. Keep this folder when upgrading.
set "RUSTPTT_DATA_DIR=%~dp0data"

rem Password the radios need to join. Empty means no password.
set "MUMBLE_CONFIG_SERVERPASSWORD="

rem SuperUser (admin) password. Set it, start the server once, then empty it again: the
rem server keeps only a hash in data\rustptt-server.json, and while this is set it resets the
rem SuperUser password on every start.
set "MUMBLE_SUPERUSER_PASSWORD="

rem TCP and UDP port. Allow both through Windows Firewall (README-windows.txt).
set "MUMBLE_CONFIG_PORT=64738"

rem Server-side noise suppression (DPDFNet). Set to false to relay voice unprocessed.
set "RUSTPTT_DENOISE_ENABLED=true"

rem Log level: info, or debug for more detail.
set "RUSTPTT_LOG=info"

rem ------------------------------------------------------------------------------------------

if not exist "%RUSTPTT_DATA_DIR%" mkdir "%RUSTPTT_DATA_DIR%"

set "log_mode="
if /i "%~1"=="/log" set "log_mode=1"

:run
if defined log_mode (
  "%~dp0rustptt-server.exe" >>"%RUSTPTT_DATA_DIR%\server.log" 2>&1
) else (
  "%~dp0rustptt-server.exe"
)
set "rc=%errorlevel%"
rem 0: stopped cleanly (Ctrl+C). -1073741510 (STATUS_CONTROL_C_EXIT): Ctrl+C before the
rem server could handle it. Both mean the user wants it stopped.
if "%rc%"=="0" exit /b 0
if "%rc%"=="-1073741510" exit /b 0
call :note "rustptt-server exited with code %rc%, after a panic or a fatal error; restarting in 5 s"
rem About 5 s; unlike timeout.exe this also works without a console (Task Scheduler).
ping -n 6 127.0.0.1 >nul
goto run

:note
if defined log_mode >>"%RUSTPTT_DATA_DIR%\server.log" echo %date% %time% %~1
if not defined log_mode echo %date% %time% %~1
exit /b 0
