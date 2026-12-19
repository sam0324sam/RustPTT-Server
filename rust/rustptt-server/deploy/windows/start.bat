@echo off
rem RustPTT-Server for Windows. Double-click to run; press Ctrl+C or close the window to stop.
rem   start.bat        run in this window
rem   start.bat /log   append the server output to data\server.log instead (for Task Scheduler)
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

if /i not "%~1"=="/log" goto interactive
"%~dp0rustptt-server.exe" >>"%RUSTPTT_DATA_DIR%\server.log" 2>&1
exit /b %errorlevel%

:interactive
"%~dp0rustptt-server.exe"
if errorlevel 1 (
  echo.
  echo rustptt-server stopped with an error, see the messages above.
  pause
)
