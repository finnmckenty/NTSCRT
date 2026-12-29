#!/usr/bin/env bash
# Both builds use the same revision and expose shader controls in declaration order.
# These two checkouts are generated build inputs.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
PIN=07ac790cdb9826f37cf8e1daf5011f03e3c4daa7 # librashader-v0.12.1
patches=("$root/licenses/librashader-parameter-order.patch")
case "${1:-}" in
  metal) dest="$root/build/librashader-src" ;;
  wgpu)
    dest="$root/port/vendor/librashader"
    patches+=("$root/port/librashader-wgpu-serial-gl.patch")
    ;;
  *) echo "Usage: $0 metal|wgpu" >&2; exit 2 ;;
esac
upstream=https://github.com/SnowflakePowered/librashader.git
if [ ! -d "$dest/.git" ]; then
  mkdir -p "$(dirname "$dest")"
  git clone --quiet --no-checkout --depth 1 --branch librashader-v0.12.1 "$upstream" "$dest"
fi
# A checkout from an earlier build may predate the new pin. Once the
# commit is present, subsequent runs and patch changes work offline.
if ! git -C "$dest" cat-file -e "${PIN}^{commit}" 2>/dev/null; then
  git -C "$dest" fetch --quiet --no-tags "$upstream" "$PIN"
fi
if [ "$(git -C "$dest" rev-parse HEAD)" = "$PIN" ] && git -C "$dest" -c core.autocrlf=false apply --reverse --check "${patches[@]}" 2>/dev/null; then
  echo "librashader $PIN: patch already applied"
else
  git -C "$dest" -c core.autocrlf=false checkout --quiet --force --detach "$PIN"
  git -C "$dest" -c core.autocrlf=false apply "${patches[@]}"
  echo "librashader $PIN: patched"
fi
