#!/bin/bash
# Check out librashader at the commit the Mac app pins (see DEVELOPMENT.md)
# into port/vendor/librashader and apply port/librashader-wgpu-push-constants.patch.
#
# The patch does two things to the wgpu runtime:
# - restores the pipeline-layout entry for push-constant blocks that 5281c781
#   ("Bump wgpu 27 -> 28") dropped; without it every shader fails with
#   "Binding is missing from the pipeline layout". Upstream fixed it in
#   90d88d5a (2026-05-21); drop that hunk if the pin ever moves past that.
# - builds a chain's passes on one thread when the adapter is OpenGL (the
#   engine passes the adapter in the chain's options): wgpu's OpenGL context
#   lock panics after a second's wait, and passes compiled side by side hit it
#   (a black preview on a cold start, NTSCRT 0.30.0).
# Safe to re-run: the checkout is put back to the pin first, so a copy made
# with an older version of the patch is patched again from clean.
set -euo pipefail
PIN=76462c030b75c4f2d56e5386c3d4d7d1128318b8
here="$(cd "$(dirname "$0")" && pwd)"
dest="$here/vendor/librashader"
patch="$here/librashader-wgpu-push-constants.patch"
if [ ! -d "$dest/.git" ]; then
  mkdir -p "$here/vendor"
  git clone --quiet https://github.com/SnowflakePowered/librashader.git "$dest"
fi
if git -C "$dest" apply --reverse --check "$patch" 2>/dev/null && [ "$(git -C "$dest" rev-parse HEAD)" = "$PIN" ]; then
  echo "librashader $PIN: patch already applied"
else
  git -C "$dest" checkout --quiet --force "$PIN"
  git -C "$dest" apply "$patch"
  echo "librashader $PIN: patched"
fi

# The window's Vulkan backend is separate from wgpu 28 in the engine. A one-second
# presentation stall can lose the window device (#41). Remove this and
# the Cargo patch when egui uses a release containing gfx-rs/wgpu#11000.
package=wgpu-hal-30.0.1
checksum=b6b7fb58561a792bc237628ba0792e332de418fefe145f13b5ed8201e6d52f58
dest="$here/vendor/$package"
patch="$here/wgpu-hal-vulkan-acquire.patch"
if [ -d "$dest" ] && git -C "$dest" -c core.autocrlf=false apply --no-index --reverse --check "$patch" 2>/dev/null; then
  echo "$package: patch already applied"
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
git -C "$stage/$package" -c core.autocrlf=false apply --no-index "$patch"
if [ -e "$dest" ]; then
  echo "$dest already exists with different contents. Move it aside before retrying." >&2
  exit 1
fi
mv "$stage/$package" "$dest"
echo "$package: patched"
