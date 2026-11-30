#!/bin/bash
# Build a signed, notarized installer for the plugin:
#   port/target/ae-glitch/NTSCRT-Glitch-AE-<version>-mac.pkg
# It installs "NTSCRT Glitch.plugin" into Adobe's shared MediaCore folder
# (read by After Effects and Premiere Pro), replacing any earlier copy.
#
#   ./make-pkg.sh <version>
#
# Needs a "Developer ID Installer" certificate in the login keychain and the
# ntscrt-notary notarytool profile (see scripts/make-release.sh).
set -euo pipefail
VERSION="${1:?usage: make-pkg.sh <version>}"
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="$HERE/../target/ae-glitch"
PLUGIN="$OUT/NTSCRT Glitch.plugin"
PKG="$OUT/NTSCRT-Glitch-AE-$VERSION-mac.pkg"
DEST="Library/Application Support/Adobe/Common/Plug-ins/7.0/MediaCore"
ID="com.ntscrt.ae-glitch"

APP_SIGN=$(security find-identity -v -p codesigning | awk -F'"' '/Developer ID Application/ {print $2; exit}')
PKG_SIGN=$(security find-identity -v | awk -F'"' '/Developer ID Installer/ {print $2; exit}')
[ -n "$PKG_SIGN" ] || { echo "no Developer ID Installer certificate in the keychain" >&2; exit 1; }

# The plugin itself, signed and notarized (its ticket stapled).
"$HERE/make-plugin.sh"
ditto -c -k --keepParent "$PLUGIN" "$OUT/plugin-notarize.zip"
xcrun notarytool submit "$OUT/plugin-notarize.zip" --keychain-profile ntscrt-notary --wait
rm "$OUT/plugin-notarize.zip"
xcrun stapler staple "$PLUGIN"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/root/$DEST" "$WORK/pkgs"
ditto "$PLUGIN" "$WORK/root/$DEST/NTSCRT Glitch.plugin"

# Not relocatable: otherwise Installer "updates" any copy of a bundle with
# this identifier wherever it finds one (a build folder, the Downloads
# folder) instead of installing where Adobe looks.
pkgbuild --analyze --root "$WORK/root" "$WORK/components.plist" >/dev/null
/usr/libexec/PlistBuddy -c "Add :0:BundleIsRelocatable bool false" "$WORK/components.plist"
# The plugin's Info.plist has no version for Installer to compare: always
# replace what's there.
/usr/libexec/PlistBuddy -c "Set :0:BundleIsVersionChecked false" "$WORK/components.plist"
pkgbuild --root "$WORK/root" --component-plist "$WORK/components.plist" \
  --identifier "$ID" --version "$VERSION" --install-location / \
  "$WORK/pkgs/ntscrt-glitch.pkg"

cat > "$WORK/distribution.xml" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>NTSCRT Glitch for After Effects $VERSION</title>
    <welcome mime-type="text/plain"><![CDATA[This installs the NTSCRT Glitch effect for After Effects and Premiere Pro.

Afterwards, quit and reopen After Effects. The effect is under Effect > NTSCRT > NTSCRT Glitch.]]></welcome>
    <options customize="never" require-scripts="false" hostArchitectures="arm64,x86_64"/>
    <domains enable_anywhere="false" enable_currentUserHome="false" enable_localSystem="true"/>
    <choices-outline>
        <line choice="default"><line choice="$ID"/></line>
    </choices-outline>
    <choice id="default"/>
    <choice id="$ID" visible="false"><pkg-ref id="$ID"/></choice>
    <pkg-ref id="$ID" version="$VERSION" onConclusion="none">ntscrt-glitch.pkg</pkg-ref>
</installer-gui-script>
EOF
productbuild --distribution "$WORK/distribution.xml" --package-path "$WORK/pkgs" --sign "$PKG_SIGN" "$PKG"

xcrun notarytool submit "$PKG" --keychain-profile ntscrt-notary --wait
xcrun stapler staple "$PKG"
spctl -a -vv -t install "$PKG"
echo "Built $PKG"
