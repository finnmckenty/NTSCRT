#!/usr/bin/env bash
# Assemble an independent, locally signed Mac OpenFX bundle. With both Rust
# targets installed this builds a universal plug-in, even with just the CLT.
set -euo pipefail
cd "$(dirname "$0")/.."
sdk=Vendor/ntsc-rs/crates/openfx-plugin/vendor/openfx/include
if [[ ! -f "$sdk/ofxImageEffect.h" ]]; then
  echo 'Missing OpenFX SDK. Run git submodule update --init --recursive.' >&2
  exit 1
fi
./scripts/build-librashader.sh
tmp=$(mktemp -d "$PWD/build/ofx-build.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
bundle=NTSCRT.ofx.bundle
contents="$tmp/$bundle/Contents"
resources="$contents/Resources"
mkdir -p "$contents/MacOS" "$contents/Frameworks" "$resources/slang-shaders/blurs/shaders"
cp Vendor/librashader/librashader.dylib "$contents/Frameworks/"
cp -R Vendor/slang-shaders/crt Vendor/slang-shaders/include "$resources/slang-shaders/"
cp -R Vendor/slang-shaders/blurs/shaders/royale "$resources/slang-shaders/blurs/shaders/"
cp -R LICENSE THIRD_PARTY_NOTICES.md licenses "$resources/"
cp "$sdk/../LICENSE.md" "$resources/licenses/OpenFX.md"
cp OFX/Info.plist "$contents/"

# Keep the inspector in sync with the app. Only the schema and the shader
# runtime ship in this bundle. The installed effects never launch NTSCRT.
swift build -c release --product crt-app
bin=$(swift build -c release --show-bin-path)
CRT_PRESETS="$resources/slang-shaders" CRT_LIBRASHADER="$contents/Frameworks/librashader.dylib" \
  "$bin/crt-app" describe crt --crt all > "$tmp/schema.json"
plutil -extract stages.crt.presets json -o "$resources/shaders.json" "$tmp/schema.json"

swiftlib="$(dirname "$(xcrun --find swiftc)")/../lib/swift/macosx"
parts=()
for arch in $(lipo -archs "$contents/Frameworks/librashader.dylib"); do
  args=(-c release)
  if [[ "$arch" != "$(uname -m)" ]]; then
    scratch="build/ofx-$arch"
    if [[ "$arch" == x86_64 ]]; then scratch=".build-x86"; fi
    args+=(--triple "$arch-apple-macosx" --scratch-path "$scratch")
  fi
  swift build "${args[@]}" --product NTSCRTOFX
  bin=$(swift build "${args[@]}" --show-bin-path)
  # Use an MH_BUNDLE, with only the two OFX discovery symbols exported.
  clang++ -std=c++17 -O3 -Wall -Wextra -arch "$arch" -mmacosx-version-min=14.0 \
    -bundle -I "$sdk" OFX/Plugin.cpp "$bin/libNTSCRTOFX.a" -L"$swiftlib" \
    -Wl,-exported_symbol,_OfxGetNumberOfPlugins -Wl,-exported_symbol,_OfxGetPlugin \
    -o "$tmp/$arch.ofx"
  parts+=("$tmp/$arch.ofx")
done
lipo -create "${parts[@]}" -output "$contents/MacOS/NTSCRT.ofx"
codesign --force --sign - "$tmp/$bundle"
codesign --verify --deep --strict --all-architectures "$tmp/$bundle"
if [[ -d "build/$bundle" ]]; then mv "build/$bundle" "$tmp/previous"; fi
mv "$tmp/$bundle" build/
echo "Built build/$bundle ($(lipo -archs "build/$bundle/Contents/MacOS/NTSCRT.ofx"))"
