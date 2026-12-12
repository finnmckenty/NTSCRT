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
