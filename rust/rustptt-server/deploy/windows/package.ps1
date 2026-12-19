# Builds rustptt-server.exe (release, denoise) and zips it with start.bat and README-windows.txt:
#   <OutDir>\<Name>.zip, holding the folder <Name>\
#
#   package.ps1 -Name rustptt-server-0.1.0-windows-x86_64 -OutDir rust\dist
# Prints the path of the zip.
param(
    [Parameter(Mandatory = $true)][string]$Name,
    [Parameter(Mandatory = $true)][string]$OutDir
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

& (Join-Path $PSScriptRoot 'cargo-windows.ps1') build --release --locked --features denoise

$crate = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$exe = Join-Path $crate 'target\x86_64-pc-windows-msvc\release\rustptt-server.exe'
$commit = (git -C $crate rev-parse --short HEAD).Trim()
$version = (Select-String -Path (Join-Path $crate 'Cargo.toml') -Pattern '^version = "(.*)"$' | Select-Object -First 1).Matches[0].Groups[1].Value

New-Item -ItemType Directory -Force $OutDir | Out-Null
$OutDir = (Resolve-Path $OutDir).Path
$stage = Join-Path ([IO.Path]::GetTempPath()) ("rustptt-pkg-" + [guid]::NewGuid())
$dir = Join-Path $stage $Name
New-Item -ItemType Directory -Force $dir | Out-Null
try {
    Copy-Item $exe, (Join-Path $PSScriptRoot 'start.bat'), (Join-Path $PSScriptRoot 'README-windows.txt') $dir
    [IO.File]::WriteAllText((Join-Path $dir 'VERSION'), "rustptt-server-windows-x86_64-$version-$commit`r`n")
    $zip = Join-Path $OutDir "$Name.zip"
    Remove-Item $zip -ErrorAction SilentlyContinue
    Compress-Archive -Path $dir -DestinationPath $zip
} finally {
    Remove-Item -Recurse -Force $stage
}
Write-Output $zip
