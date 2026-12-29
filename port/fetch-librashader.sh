#!/bin/bash
# Prepare the Rust port's pinned librashader and wgpu-hal sources.
# librashader 0.12.1 includes the push-constant fix. Keep serial pipeline
# creation on OpenGL to avoid a context-lock timeout on cold starts.
set -euo pipefail
PIN=07ac790cdb9826f37cf8e1daf5011f03e3c4daa7 # librashader-v0.12.1
here="$(cd "$(dirname "$0")" && pwd)"
dest="$here/vendor/librashader"
# Parameter grouping follows declaration order on both platforms.
patches=("$here/../licenses/librashader-parameter-order.patch" "$here/librashader-wgpu-serial-gl.patch")
upstream=https://github.com/SnowflakePowered/librashader.git
if [ ! -d "$dest/.git" ]; then
  mkdir -p "$here/vendor"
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

# A one-second Vulkan presentation stall can lose the window device (#41).
# Remove this and the Cargo patch when using a release with gfx-rs/wgpu#11000.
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
