#!/usr/bin/env bash
# Package a universal or host-only plug-in for local testing. No installation or signing.
set -euo pipefail
cd "$(dirname "$0")/.."

bundle=NTSCRT.ofx.bundle
contents="build/$bundle/Contents"
pkg=dist/NTSCRT-OpenFX.pkg
binary="$contents/MacOS/NTSCRT.ofx"
library="$contents/Frameworks/librashader.dylib"
if [[ ! -f "$contents/Info.plist" || ! -x "$binary" || ! -f "$library" ]]; then
  echo "Missing $bundle. Run scripts/build-ofx.sh first." >&2
  exit 1
fi
version=$(plutil -extract CFBundleShortVersionString raw "$contents/Info.plist")
identifier=$(plutil -extract CFBundleIdentifier raw "$contents/Info.plist")
architectures=$(lipo -archs "$binary")
read -r -a slices <<< "$architectures"
lipo "$library" -verify_arch "${slices[@]}" || { echo "librashader needs $architectures" >&2; exit 1; }
codesign --verify --deep --strict "build/$bundle"

tmp=$(mktemp -d "$PWD/build/ofx-package.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/root" dist
ditto --norsrc "build/$bundle" "$tmp/root/$bundle"
# Never relocate an update to the copy in the developer's build directory.
plutil -convert xml1 -o "$tmp/components.plist" - <<EOF
[{"RootRelativeBundlePath":"$bundle", "BundleIsRelocatable":false,
  "BundleIsVersionChecked":true, "BundleHasStrictIdentifier":true, "BundleOverwriteAction":"upgrade"}]
EOF
pkgbuild --root "$tmp/root" --component-plist "$tmp/components.plist" \
  --identifier "$identifier.pkg" --version "$version" \
  --install-location /Library/OFX/Plugins "$tmp/installer.pkg"

# Check that every file in the signed plug-in made it into the payload.
export LC_ALL=C
(cd "$tmp/root" && find "$bundle" -type f ! -name .DS_Store | sort) > "$tmp/expected"
pkgutil --payload-files "$tmp/installer.pkg" | sed 's|^\./||' | sort > "$tmp/actual"
comm -23 "$tmp/expected" "$tmp/actual" > "$tmp/missing"
if [[ -s "$tmp/missing" ]]; then
  echo "Installer payload is missing files" >&2
  cat "$tmp/missing" >&2
  exit 1
fi
mv -f "$tmp/installer.pkg" "$pkg"
echo "Built $pkg ($version, $architectures, local unsigned installer)"
