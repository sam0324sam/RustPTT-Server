# Runs cargo for rust/rustptt-server on Windows (x86_64-pc-windows-msvc) with libopus from vcpkg,
# so the `denoise` feature links. Used by CI (tests on every push, release builds).
#
#   cargo-windows.ps1 test --locked --features denoise
#   cargo-windows.ps1 build --release --locked --features denoise
#
# The binary is fully static: libopus (vcpkg triplet x64-windows-static) and the C runtime
# (+crt-static) are linked in, so it runs without the Visual C++ Redistributable. --target is
# always passed, which keeps these flags off build scripts; output goes to
# target\x86_64-pc-windows-msvc\. vcpkg comes from VCPKG_INSTALLATION_ROOT (GitHub runners) or
# VCPKG_ROOT.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$target = 'x86_64-pc-windows-msvc'
$triplet = 'x64-windows-static'

$vcpkgRoot = $env:VCPKG_INSTALLATION_ROOT
if (-not $vcpkgRoot) { $vcpkgRoot = $env:VCPKG_ROOT }
if (-not $vcpkgRoot -or -not (Test-Path (Join-Path $vcpkgRoot 'vcpkg.exe'))) {
    throw 'vcpkg not found: set VCPKG_ROOT to a vcpkg checkout'
}

$opusLib = Join-Path $vcpkgRoot "installed\$triplet\lib\opus.lib"
if (-not (Test-Path $opusLib)) {
    # Classic mode, run from the vcpkg root so no vcpkg.json manifest above the cwd is picked up.
    Push-Location $vcpkgRoot
    try {
        & .\vcpkg.exe install "opus:$triplet" --classic
        if ($LASTEXITCODE -ne 0) { throw "vcpkg install opus:$triplet failed ($LASTEXITCODE)" }
    } finally { Pop-Location }
}
$libDir = Split-Path $opusLib

# CARGO_ENCODED_RUSTFLAGS (0x1f-separated) keeps a lib path with spaces in one piece.
$env:CARGO_ENCODED_RUSTFLAGS = (@('-C', 'target-feature=+crt-static', '-L', "native=$libDir") -join [char]0x1f)

$crate = Resolve-Path (Join-Path $PSScriptRoot '..\..')
Push-Location $crate
try {
    # --target right after the subcommand, so it never lands behind a `--`.
    if ($args.Count -lt 1) { throw 'usage: cargo-windows.ps1 <cargo subcommand> [args...]' }
    $cargoArgs = @($args[0], '--target', $target) + @($args | Select-Object -Skip 1)
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo $($cargoArgs -join ' ') failed ($LASTEXITCODE)" }
} finally { Pop-Location }
