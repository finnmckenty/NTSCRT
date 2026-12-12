#!/usr/bin/env bash
# Build a distributable, self-contained, signed + notarized NTSCRT release.
#
#   ./scripts/make-release.sh <version> [--adhoc]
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
# Output: dist/NTSCRT-<version>.dmg

set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="${1:?usage: make-release.sh <version> [--adhoc]}"
ADHOC="${2:-}"
PROFILE="ntscrt-notary"
APP=dist/NTSCRT.app
DMG="dist/NTSCRT-$VERSION.dmg"

# ---- signing identity ----
if [[ "$ADHOC" == "--adhoc" ]]; then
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

# ---- regression gates ----
# Preview sizing has broken silently before (integer scale quietly stopped
# snapping). Cheap to check, so check every release.
echo "== running tests =="
./scripts/test.sh

# ---- build everything ----
echo "== building dylibs + app (release) =="
if [[ ! -f Vendor/librashader/librashader.dylib ]]; then
  echo "Vendor/librashader/librashader.dylib missing — see README build steps." >&2
  exit 1
fi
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
    echo 'librashader: build both targets and lipo (see DEVELOPMENT.md); ntscrs: install rustup stable + x86_64 target, re-run scripts/build-ntscrs.sh' >&2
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
cp ../LICENSE THIRD_PARTY_NOTICES.md "$APP/Contents/Resources/"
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

# The local bundle (what the Desktop shortcut launches) becomes the
# shipped app, bit for bit — so "I'm still seeing the bug" can never again
# mean "the shortcut points at last week's build".
# The folder itself stays (only its contents are replaced): the Dock, the
# Desktop link and Finder aliases hold on to it, and deleting it each release
# left a Dock item that no longer opened the app (2026-11-19).
mkdir -p build/NTSCRT.app
rm -rf build/NTSCRT.app/Contents
cp -R "$APP/Contents" build/NTSCRT.app/Contents
touch build/NTSCRT.app
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f -R -trusted build/NTSCRT.app 2>/dev/null || true
# Only that bundle stays registered: the dist/ copies share its app ID and
# are deleted next release, so the Dock could end up pointing at one.
for stale in "$PWD/dist/NTSCRT.app" "$PWD/$STAGE/NTSCRT.app"; do
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -u "$stale" 2>/dev/null || true
done
echo "refreshed build/NTSCRT.app with the released app"

echo
echo "done: $DMG"
if [[ "$IDENTITY" == "-" ]]; then
  echo "(ad-hoc build — for local testing only, will not pass Gatekeeper elsewhere)"
else
  echo "publish with: gh release create v$VERSION $DMG --title \"NTSCRT $VERSION\""
fi
