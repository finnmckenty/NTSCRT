# Builds the NTSCRT OpenFX plugin and assembles the bundle Resolve installs.
#
#   powershell -ExecutionPolicy Bypass -File port\ofx-plugin\package.ps1
#
# Needs the repo's submodules (git submodule update --init --recursive), and
# the Rust toolchain the build guide sets up.

$ErrorActionPreference = "Stop"

$port = Split-Path -Parent $PSScriptRoot           # port\
$repo = Split-Path -Parent $port                   # the NTSCRT checkout

# The port's engine builds against a pinned, patched librashader checkout
# that fetch-librashader.sh creates (port\vendor\librashader). Run it once,
# automatically, if it hasn't been.
if (-not (Test-Path (Join-Path $port "vendor\librashader\Cargo.toml"))) {
    Write-Host "Fetching librashader (one-time setup, port\fetch-librashader.sh)..."
    bash (Join-Path $port "fetch-librashader.sh")
    if ($LASTEXITCODE -ne 0) { throw "fetch-librashader.sh failed - run it from Git Bash and check its error" }
}

# cargo must run from the port folder (where Cargo.toml lives), no matter
# which folder the script was started from.
Set-Location $port

cargo build --release -p ntscrt-ofx-plugin
if ($LASTEXITCODE -ne 0) { throw "cargo build failed - see the errors above" }

$ofx = Join-Path $port "target\release\ntscrt_ofx_plugin.dll"
if (-not (Test-Path $ofx)) { throw "expected $ofx to exist" }

$bundle = Join-Path $port "target\NTSCRT.ofx.bundle"
if (Test-Path $bundle) { Remove-Item -Recurse -Force $bundle }
$win64 = Join-Path $bundle "Contents\Win64"
$res = Join-Path $bundle "Contents\Resources"
New-Item -ItemType Directory -Force -Path $win64, $res | Out-Null

Copy-Item $ofx (Join-Path $win64 "NTSCRT.ofx") -Force

# The shaders the Windows app's zip ships: crt/ + include/ + the parts of
# blurs/ crt-royale needs.
New-Item -ItemType Directory -Force -Path (Join-Path $res "shaders\blurs\shaders") | Out-Null
Copy-Item -Recurse -Force (Join-Path $repo "Vendor\slang-shaders\crt") (Join-Path $res "shaders\crt")
Copy-Item -Recurse -Force (Join-Path $repo "Vendor\slang-shaders\include") (Join-Path $res "shaders\include")
Copy-Item -Recurse -Force (Join-Path $repo "Vendor\slang-shaders\blurs\shaders\royale") (Join-Path $res "shaders\blurs\shaders\royale")

# The looks (presets), licenses and notices, as the app's zip has them.
New-Item -ItemType Directory -Force -Path (Join-Path $res "presets") | Out-Null
Copy-Item -Recurse -Force (Join-Path $repo "presets\*") (Join-Path $res "presets")
Copy-Item -Force (Join-Path $repo "LICENSE") $res
Copy-Item -Force (Join-Path $repo "THIRD_PARTY_NOTICES.md") $res
if (Test-Path (Join-Path $port "licenses")) {
    Copy-Item -Recurse -Force (Join-Path $port "licenses") (Join-Path $res "licenses")
}

Write-Host ""
Write-Host "Bundle ready:  $bundle"
Write-Host "Install:       copy NTSCRT.ofx.bundle into  C:\Program Files\Common Files\OFX\Plugins\"
Write-Host "               (create the Plugins folder if it isn't there), then restart Resolve."
