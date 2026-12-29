#!/bin/bash
# Prepare the Rust port's pinned librashader and wgpu-hal sources.
# librashader 0.12.1 includes the push-constant fix. Keep serial pipeline
# creation on OpenGL to avoid a context-lock timeout on cold starts.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
"$here/../scripts/prepare-librashader.sh" wgpu

# A one-second Vulkan presentation stall can lose the window device (#41).
# The Vulkan patch can be removed once gfx-rs/wgpu#11000 ships. The WARP
# patch separately prevents hardware adapter probing in software safe mode.
package=wgpu-hal-30.0.1
checksum=b6b7fb58561a792bc237628ba0792e332de418fefe145f13b5ed8201e6d52f58
dest="$here/vendor/$package"
patch="$here/wgpu-hal-vulkan-acquire.patch"
warp="$here/wgpu-hal-warp-only.patch"
if [ -d "$dest" ] && git -C "$dest" -c core.autocrlf=false apply --no-index --reverse --check "$patch" 2>/dev/null; then
  if ! git -C "$dest" -c core.autocrlf=false apply --no-index --reverse --check "$warp" 2>/dev/null; then
    git -C "$dest" -c core.autocrlf=false apply --no-index "$warp"
  fi
  echo "$package: patches already applied"
  exit 0
fi

# Never modify Cargo's registry. Verify the published .crate before
# unpacking it, whether from the local cache or directly from crates.io.
stage="$(mktemp -d "$here/vendor/.wgpu-hal.XXXXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
archive="$stage/$package.crate"
for cached in "${CARGO_HOME:-$HOME/.cargo}"/registry/cache/*/"$package.crate"; do
  if [ -f "$cached" ]; then
    cp "$cached" "$archive"
    break
  fi
done
if [ ! -f "$archive" ]; then
  curl --fail --location --retry 3 --output "$archive" "https://static.crates.io/crates/wgpu-hal/$package.crate"
fi
if command -v sha256sum >/dev/null; then
  actual="$(sha256sum < "$archive")"
else
  actual="$(shasum -a 256 < "$archive")"
fi
if [ "${actual%% *}" != "$checksum" ]; then
  echo "$package: wrong SHA-256 for the crate archive" >&2
  exit 1
fi
tar -xzf "$archive" -C "$stage"
git -C "$stage/$package" -c core.autocrlf=false apply --no-index "$patch" "$warp"
if [ -e "$dest" ]; then
  echo "$dest already exists with different contents. Move it aside before retrying." >&2
  exit 1
fi
mv "$stage/$package" "$dest"
echo "$package: Vulkan acquisition and WARP-only enumeration patches applied"
