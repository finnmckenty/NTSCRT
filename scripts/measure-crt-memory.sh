#!/bin/bash
# Run each bundled CRT in a fresh Metal process. Compare the last column
# across libraries on the same Mac to check all twelve frames per preset.
# Usage: scripts/measure-crt-memory.sh path/to/librashader.dylib [crt-hyllian ...]
set -euo pipefail

if [[ $# -lt 1 || ! -f "$1" ]]; then
  echo "Usage: $0 path/to/librashader.dylib [preset basename ...]" >&2
  exit 2
fi
lib=$1
shift
if [[ $lib != /* ]]; then lib="$PWD/$lib"; fi
cd "$(dirname "$0")/.."
if [[ $# -eq 0 ]]; then
  set -- crt-aperture crt-easymode crtglow_gauss crtglow_lanczos crt-hyllian crt-royale crtsim
fi

scratch=$(mktemp -d "${TMPDIR:-/tmp}/ntscrt-memory.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
export TMPDIR="$scratch/" HOME="$scratch" CFFIXED_USER_HOME="$scratch" XDG_CACHE_HOME="$scratch/cache"
export CLANG_MODULE_CACHE_PATH="$scratch/modules"
xcrun clang -O2 -fobjc-arc -I Sources/CrtAppBridge/include \
  scripts/measure-crt-memory.m Sources/CrtAppBridge/LibrashaderBridge.m \
  -framework Foundation -framework Metal -framework MetalKit -o "$scratch/probe"

printf 'preset\tdevice\tbefore_bytes\tafter_12_bytes\tdelta_bytes\tdelta_MiB\tsha256_bgra_frames_1_to_12\n'
for preset in "$@"; do
  path="Vendor/slang-shaders/crt/$preset.slangp"
  [[ -f $path ]] || { echo "Missing shader: $path" >&2; exit 2; }
  "$scratch/probe" "$lib" TestAssets/testpattern.png "$path"
done
