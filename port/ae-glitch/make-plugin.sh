#!/bin/bash
# Build "NTSCRT Glitch.plugin" (universal, signed) into port/target/ae-glitch/.
# Install: ./make-plugin.sh --install  (copies into Adobe's shared MediaCore
# folder, which After Effects and Premiere Pro both read; needs sudo).
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"
NAME="NTSCRT Glitch"
OUT="target/ae-glitch/$NAME.plugin"
for t in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --release -p ntscrt-ae-glitch --lib --target "$t"
done
rm -rf "$OUT"
mkdir -p "$OUT/Contents/MacOS" "$OUT/Contents/Resources"
R=target/aarch64-apple-darwin/release
cp "$R/ntscrt-ae-glitch.rsrc" "$OUT/Contents/Resources/$NAME.rsrc"
cp "$R/ntscrt-ae-glitch_PkgInfo" "$OUT/Contents/PkgInfo"
cp "$R/ntscrt-ae-glitch_Info.plist" "$OUT/Contents/Info.plist"
/usr/libexec/PlistBuddy -c 'Set :CFBundleIdentifier "com.ntscrt.ae-glitch"' "$OUT/Contents/Info.plist"
lipo -create -output "$OUT/Contents/MacOS/$NAME" \
  target/{aarch64,x86_64}-apple-darwin/release/libntscrt_ae_glitch.dylib
# AE and Premiere 25.2+ refuse unsigned plug-ins.
ID=$(security find-identity -v -p codesigning | grep -m1 "Developer ID Application" | awk '{print $2}' || true)
codesign --force --options runtime --timestamp --sign "${ID:--}" "$OUT"
codesign --verify --strict "$OUT" && echo "Built $OUT"
if [ "${1:-}" = "--install" ]; then
  sudo rm -rf "/Library/Application Support/Adobe/Common/Plug-ins/7.0/MediaCore/$NAME.plugin"
  sudo cp -R "$OUT" "/Library/Application Support/Adobe/Common/Plug-ins/7.0/MediaCore/"
  echo "Installed. Quit and reopen After Effects / Premiere Pro."
fi
