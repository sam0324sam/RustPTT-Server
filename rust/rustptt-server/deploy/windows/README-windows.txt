RustPTT-Server for Windows (x64)
================================

Contents
  rustptt-server.exe   the server; denoise (DPDFNet) built in, no other files or runtimes needed
  start.bat            starts the server with its settings (data folder, passwords, port)
  VERSION              build version

Runs on 64-bit Windows 10 / 11 and Windows Server 2016 or newer.


1. Settings
-----------
Open start.bat in Notepad and set:
  MUMBLE_CONFIG_SERVERPASSWORD   password the radios need to join (empty = none)
  MUMBLE_SUPERUSER_PASSWORD      SuperUser (admin) password: set it, start once, then empty it
  MUMBLE_CONFIG_PORT             TCP and UDP port, default 64738
Everything the server stores goes to the "data" folder next to start.bat.


2. Start
--------
Double-click start.bat. The window shows the server log; "listening" means it is ready.
Press Ctrl+C (or close the window) to stop it.

If the server ends with an error (a panic ends the whole process), start.bat logs a line
"rustptt-server exited with code N ... restarting in 5 s" and starts it again: in the window,
or in data\server.log with /log. Voice drops for a few seconds and the radios reconnect by
themselves. A clean stop (Ctrl+C) does not restart it. A server that fails at every start (for
example a wrong setting) is retried every 5 s, so read the log and fix the setting.


3. Firewall
-----------
The radios connect on TCP and UDP port 64738 (or the port set in start.bat). When Windows asks
on the first start, allow access. Or add the rules yourself in an administrator PowerShell:

  New-NetFirewallRule -DisplayName "RustPTT-Server TCP" -Direction Inbound -Protocol TCP -LocalPort 64738 -Action Allow
  New-NetFirewallRule -DisplayName "RustPTT-Server UDP" -Direction Inbound -Protocol UDP -LocalPort 64738 -Action Allow

Behind a router, forward TCP and UDP 64738 to this PC as well. On a cloud server, also open
both in the provider's security group.


4. Start at boot (Task Scheduler)
---------------------------------
rustptt-server.exe is a console program, not a Windows service. To start it at boot without
anyone logging in, register a scheduled task in an administrator PowerShell. Change $dir to
the folder holding start.bat:

  $dir = "C:\RustPTT-Server"
  $action   = New-ScheduledTaskAction -Execute "$dir\start.bat" -Argument "/log" -WorkingDirectory $dir
  $trigger  = New-ScheduledTaskTrigger -AtStartup
  $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
  Register-ScheduledTask -TaskName "RustPTT-Server" -Action $action -Trigger $trigger -Settings $settings -User "SYSTEM" -RunLevel Highest

With /log the server output is appended to data\server.log (no window). Manage the task with:
  Start-ScheduledTask -TaskName "RustPTT-Server"
  Stop-ScheduledTask -TaskName "RustPTT-Server"
  Unregister-ScheduledTask -TaskName "RustPTT-Server"
After changing start.bat, stop and start the task again. Delete data\server.log now and
then; it is not rotated.


5. Upgrade
----------
Stop the server, replace rustptt-server.exe with the new one, start it again. Keep the data
folder and your start.bat settings.
