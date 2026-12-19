# Checks a Windows release zip the way a user runs it: unzips it to a temporary folder, runs
# `start.bat /log` (data folder next to it, port 64738), waits for the server to come up, then
# checks TCP, the UDP ping, denoise and the state file, and stops it. Also checks the exe needs
# no DLLs beyond those Windows ships (no Visual C++ Redistributable).
#
#   smoke-test.ps1 -Zip rust\dist\rustptt-server-0.1.0-windows-x86_64.zip [-TimeoutSec 30]
param(
    [Parameter(Mandatory = $true)][string]$Zip,
    [int]$TimeoutSec = 30
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$port = 64738

$work = Join-Path ([IO.Path]::GetTempPath()) ("rustptt-smoke-" + [guid]::NewGuid())
Expand-Archive -Path $Zip -DestinationPath $work
$dir = (Get-ChildItem $work -Directory | Select-Object -First 1).FullName
$exe = Join-Path $dir 'rustptt-server.exe'
foreach ($f in 'rustptt-server.exe', 'start.bat', 'README-windows.txt', 'VERSION') {
    if (-not (Test-Path (Join-Path $dir $f))) { throw "zip is missing $f" }
}
Write-Output "zip contents:"
Get-ChildItem $dir | ForEach-Object { Write-Output ("  {0,-22} {1,10}" -f $_.Name, $_.Length) }

# DLL imports: only system DLLs (no vcruntime140.dll / msvcp140.dll / opus.dll).
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$dumpbin = if (Test-Path $vswhere) {
    & $vswhere -latest -products * -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe' | Select-Object -First 1
}
if ($dumpbin) {
    $dlls = & $dumpbin /nologo /dependents $exe | Where-Object { $_ -match '^\s+\S+\.dll\s*$' } | ForEach-Object { $_.Trim() }
    Write-Output "imports: $($dlls -join ', ')"
    $bad = $dlls | Where-Object { $_ -match '^(vcruntime|msvcp|opus)' }
    if ($bad) { throw "exe needs non-system DLLs: $($bad -join ', ')" }
} else {
    Write-Output "dumpbin not found, DLL import check skipped"
}

$log = Join-Path $dir 'data\server.log'
$proc = Start-Process -FilePath 'cmd.exe' -ArgumentList '/c', 'start.bat', '/log' -WorkingDirectory $dir -WindowStyle Hidden -PassThru
$sw = [Diagnostics.Stopwatch]::StartNew()
$failed = @()
try {
    while (-not ((Test-Path $log) -and (Select-String -Path $log -Pattern ' listening' -Quiet))) {
        if ($proc.HasExited) { throw "start.bat exited with $($proc.ExitCode) before the server was listening" }
        if ($sw.Elapsed.TotalSeconds -gt $TimeoutSec) { throw "server not listening after $TimeoutSec s" }
        Start-Sleep -Milliseconds 200
    }
    Write-Output ("listening after {0:N1} s" -f $sw.Elapsed.TotalSeconds)

    $tcp = New-Object Net.Sockets.TcpClient
    try { $tcp.Connect('127.0.0.1', $port); Write-Output "ok   TCP connect 127.0.0.1:$port" }
    catch { $failed += "TCP connect: $_" } finally { $tcp.Dispose() }

    # Legacy server-info ping: 12 bytes in (last byte 1), 24 bytes out.
    $udp = New-Object Net.Sockets.UdpClient
    try {
        $udp.Client.ReceiveTimeout = 3000
        $udp.Connect('127.0.0.1', $port)
        [void]$udp.Send([byte[]](0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1), 12)
        $from = New-Object Net.IPEndPoint([Net.IPAddress]::Any, 0)
        $reply = $udp.Receive([ref]$from)
        if ($reply.Length -eq 24) { Write-Output "ok   UDP ping answered (24 bytes)" } else { $failed += "UDP ping: $($reply.Length) bytes" }
    } catch { $failed += "UDP ping: $_" } finally { $udp.Dispose() }

    if (Select-String -Path $log -Pattern 'denoise: DPDFNet loaded' -Quiet) { Write-Output "ok   denoise loaded" }
    else { $failed += 'denoise not loaded' }
    if (Test-Path (Join-Path $dir 'data\rustptt-server.json')) { Write-Output "ok   state file data\rustptt-server.json" }
    else { $failed += 'no data\rustptt-server.json' }
} finally {
    # start.bat first: it would restart a server that ends with a non-zero code.
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    Get-Process rustptt-server -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe } | Stop-Process -Force
    Start-Sleep -Milliseconds 500
    Write-Output '--- data\server.log'
    if (Test-Path $log) { Get-Content $log | Select-Object -Last 30 }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
if ($failed) { throw "smoke test failed: $($failed -join '; ')" }
Write-Output 'smoke test passed'
