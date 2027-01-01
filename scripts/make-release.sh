#!/usr/bin/env bash
# Build a distributable, self-contained, signed + notarized NTSCRT release.
#
#   ./scripts/make-release.sh <version> [--adhoc]
#   ./scripts/make-release.sh <version> --openfx
#   ./scripts/make-release.sh <version> --openfx-dmg
#
#   <version>   e.g. 0.1.0 — stamped into the bundle and the DMG name.
#   --adhoc     skip Developer ID signing + notarization (local testing of
#               the self-contained bundle only; NOT distributable).
#
# Requirements for a real release:
#   - A "Developer ID Application" certificate in the login keychain
#     (create at developer.apple.com → Certificates, or via Xcode).
#   - notarytool credentials stored once via:
#       xcrun notarytool store-credentials ntscrt-notary \
#           --apple-id YOU@EXAMPLE.COM --team-id TEAMID
#     (uses an app-specific password from appleid.apple.com)
#
# Output: dist/NTSCRT-<version>.dmg or dist/NTSCRT-OpenFX-<version>.{pkg,dmg}

set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="${1:?usage: make-release.sh <version> [--adhoc|--openfx|--openfx-dmg]}"
MODE="${2:-}"
case "$MODE" in
  ""|--adhoc|--openfx|--openfx-dmg) ;;
  *) echo "Unknown release mode: $MODE" >&2; exit 1 ;;
esac
PROFILE="ntscrt-notary"
APP=dist/NTSCRT.app
DMG="dist/NTSCRT-$VERSION.dmg"

# ---- signing identity ----
if [[ "$MODE" == "--adhoc" ]]; then
  IDENTITY="-"
  echo "== ad-hoc mode: no notarization, local testing only =="
else
  IDENTITY=$(security find-identity -v -p codesigning \
    | awk -F'"' '/Developer ID Application/ {print $2; exit}')
  if [[ -z "$IDENTITY" ]]; then
    echo "no 'Developer ID Application' certificate found in the keychain." >&2
    echo "create one at developer.apple.com → Certificates, or run with --adhoc." >&2
    exit 1
  fi
  echo "== signing as: $IDENTITY =="
fi

# A separate product with its own version, installer, and tag. Leave the
# desktop app's dist files and the Dock bundle alone.
if [[ "$MODE" == "--openfx" || "$MODE" == "--openfx-dmg" ]]; then
  bundle=build/NTSCRT.ofx.bundle
  if [[ "$VERSION" != "$(plutil -extract CFBundleShortVersionString raw OFX/Info.plist)" ]]; then
    echo 'The OpenFX version must match OFX/Info.plist.' >&2
    exit 1
  fi
  if [[ "$MODE" == "--openfx" ]]; then
    installer=$(security find-identity -v | awk -F'"' '/Developer ID Installer/ {print $2; exit}')
    if [[ -z "$installer" ]]; then
      echo 'No Developer ID Installer certificate found. Use --openfx-dmg for manual installation.' >&2
      exit 1
    fi
  fi
  ./scripts/build-ofx.sh
  library="$bundle/Contents/Frameworks/librashader.dylib"
  lipo "$bundle/Contents/MacOS/NTSCRT.ofx" -verify_arch arm64 x86_64
  lipo "$library" -verify_arch arm64 x86_64
  for item in "$library" "$bundle"; do
    codesign --force --timestamp --options runtime --sign "$IDENTITY" "$item"
  done
  codesign --verify --deep --strict --all-architectures "$bundle"
  ./scripts/test-ofx.sh
  mkdir -p dist
  if [[ "$MODE" == "--openfx" ]]; then
    asset="dist/NTSCRT-OpenFX-$VERSION.pkg"
    ./scripts/package-ofx.sh
    productsign --sign "$installer" --timestamp dist/NTSCRT-OpenFX.pkg "$asset"
    pkgutil --check-signature "$asset"
    assess=(--type install)
  else
    asset="dist/NTSCRT-OpenFX-$VERSION.dmg"
    stage=$(mktemp -d "$PWD/build/ofx-dmg.XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    ditto --norsrc "$bundle" "$stage/NTSCRT.ofx.bundle"
    cp OFX/Install.txt "$stage/"
    hdiutil create -volname "NTSCRT OpenFX $VERSION" -srcfolder "$stage" -ov -format UDZO "$asset"
    codesign --force --timestamp --sign "$IDENTITY" "$asset"
    assess=(--type open --context context:primary-signature)
  fi
  xcrun notarytool submit "$asset" --keychain-profile "$PROFILE" --wait
  xcrun stapler staple "$asset"
  xcrun stapler validate "$asset"
  spctl --assess "${assess[@]}" --verbose=2 "$asset"
  echo "done: $asset"
  exit 0
fi

# Run the preview and export tests with the library we will package.
./scripts/build-librashader.sh

# ---- regression gates ----
# Preview sizing has broken silently before (integer scale quietly stopped
# snapping). Cheap to check, so check every release.
echo "== running tests =="
./scripts/test.sh

# ---- build everything ----
echo "== building dylibs + app (release) =="
./scripts/build-ntscrs.sh
# Universal app binary: SPM's multi-arch --arch flags need full Xcode's
# XCBuild; per-triple builds + lipo work with just the Command Line Tools.
swift build -c release --product crt-app
# Every control's strength against the baseline: changes to one panel have
# silently weakened another's controls before (Wear, Flutter, NTSC noise).
echo "== checking control strengths =="
python3 -I scripts/check-control-strength.py
swift build -c release --triple x86_64-apple-macosx --scratch-path .build-x86 --product crt-app
lipo -create .build/release/crt-app \
             .build-x86/x86_64-apple-macosx/release/crt-app \
     -output .build/crt-app-universal

# ---- assemble self-contained bundle ----
echo "== assembling $APP =="
rm -rf dist
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Frameworks" "$APP/Contents/Resources"

cp .build/crt-app-universal "$APP/Contents/MacOS/NTSCRT"
cp Vendor/librashader/librashader.dylib "$APP/Contents/Frameworks/"
cp Vendor/ntscrs-capi/ntscrs_capi.dylib "$APP/Contents/Frameworks/"
cp Assets/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
# Bundled look presets: whatever is in presets/ at build time shows up in the
# Preset menu, so adding one is just dropping a .json file in there.
if [[ -d presets ]]; then
  mkdir -p "$APP/Contents/Resources/presets"
  cp presets/*.json "$APP/Contents/Resources/presets/" 2>/dev/null || true
  # Screen Loop presets keep their own folder.
  if [[ -d "presets/Screen Loop" ]]; then
    mkdir -p "$APP/Contents/Resources/presets/Screen Loop"
    cp "presets/Screen Loop/"*.json "$APP/Contents/Resources/presets/Screen Loop/" 2>/dev/null || true
  fi
fi
install_name_tool -add_rpath '@executable_path/../Frameworks' "$APP/Contents/MacOS/NTSCRT" 2>/dev/null || true

# Releases ship universal - refuse to build a partial one by accident.
for bin in "$APP/Contents/MacOS/NTSCRT" "$APP/Contents/Frameworks/librashader.dylib" "$APP/Contents/Frameworks/ntscrs_capi.dylib"; do
  archs=$(lipo -archs "$bin")
  if [[ "$archs" != *arm64* || "$archs" != *x86_64* ]]; then
    echo "NOT UNIVERSAL: $bin ($archs)" >&2
    echo 'Install rustup stable with both macOS targets and rebuild (see DEVELOPMENT.md).' >&2
    exit 1
  fi
done
echo 'universal check: all binaries arm64 + x86_64' 

# Shader presets: the crt/ tree (presets + shaders + textures), the shared
# include/ headers, and crt-royale's two blur passes, which live in
# blurs/shaders/royale (without them CRT Royale fails to load). ~10 MB.
# The Windows package copies the same three (windows-port.yml).
mkdir -p "$APP/Contents/Resources/slang-shaders/blurs/shaders"
cp -R Vendor/slang-shaders/crt "$APP/Contents/Resources/slang-shaders/"
cp -R Vendor/slang-shaders/include "$APP/Contents/Resources/slang-shaders/"
cp -R Vendor/slang-shaders/blurs/shaders/royale "$APP/Contents/Resources/slang-shaders/blurs/shaders/"
# Licenses: the app's own (MIT) and the notices the bundled libraries and
# shaders require to travel with binary copies (THIRD_PARTY_NOTICES.md).
cp LICENSE THIRD_PARTY_NOTICES.md "$APP/Contents/Resources/"
cp -R licenses "$APP/Contents/Resources/"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>      <string>en</string>
    <key>CFBundleExecutable</key>             <string>NTSCRT</string>
    <key>CFBundleIdentifier</key>             <string>academy.urm.ntscrt</string>
    <key>CFBundleInfoDictionaryVersion</key>  <string>6.0</string>
    <key>CFBundleName</key>                   <string>NTSCRT</string>
    <key>CFBundleDisplayName</key>            <string>NTSCRT</string>
    <key>CFBundlePackageType</key>            <string>APPL</string>
    <key>CFBundleShortVersionString</key>     <string>$VERSION</string>
    <key>CFBundleVersion</key>                <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>         <string>14.0</string>
    <key>LSApplicationCategoryType</key>      <string>public.app-category.graphics-design</string>
    <key>NSHighResolutionCapable</key>        <true/>
    <key>CFBundleIconFile</key>            <string>AppIcon</string>
</dict>
</plist>
PLIST

# ---- sign (inside-out: dylibs first, then the app) ----
echo "== signing =="
SIGN_FLAGS=(--force --timestamp --options runtime)
if [[ "$IDENTITY" == "-" ]]; then
  SIGN_FLAGS=(--force)   # ad-hoc: no timestamp/hardened runtime needed
fi
codesign "${SIGN_FLAGS[@]}" --sign "$IDENTITY" "$APP/Contents/Frameworks/librashader.dylib"
codesign "${SIGN_FLAGS[@]}" --sign "$IDENTITY" "$APP/Contents/Frameworks/ntscrs_capi.dylib"
codesign "${SIGN_FLAGS[@]}" --sign "$IDENTITY" "$APP"
codesign --verify --deep --strict "$APP"
echo "signature verified"

# ---- notarize + staple ----
if [[ "$IDENTITY" != "-" ]]; then
  echo "== notarizing (this takes a minute or two) =="
  ditto -c -k --keepParent "$APP" dist/NTSCRT-notarize.zip
  xcrun notarytool submit dist/NTSCRT-notarize.zip \
      --keychain-profile "$PROFILE" --wait
  xcrun stapler staple "$APP"
  rm dist/NTSCRT-notarize.zip
  spctl --assess --type execute --verbose=2 "$APP" && echo "Gatekeeper: accepted"
fi

# ---- DMG ----
echo "== building DMG =="
STAGE=dist/dmg-stage
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -volname "NTSCRT $VERSION" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"

if [[ "$IDENTITY" != "-" ]]; then
  codesign --force --timestamp --sign "$IDENTITY" "$DMG"
fi

# Give the Dock and Finder aliases the exact app shipped in the DMG.
./scripts/install-local-app.sh "$APP"

echo
echo "done: $DMG"
if [[ "$IDENTITY" == "-" ]]; then
  echo "(ad-hoc build — for local testing only, will not pass Gatekeeper elsewhere)"
else
  echo "publish with: gh release create v$VERSION $DMG --title \"NTSCRT $VERSION\""
fi
