#!/usr/bin/env bash
# Both the local build and the signed release update the same Finder/Dock
# bookmark. Never rename or delete the outer .app directory.
set -euo pipefail
cd "$(dirname "$0")/.."

source_app="${1:?expected a completed NTSCRT.app}"
app="$PWD/build/NTSCRT.app"
mkdir -p build
stage="$(mktemp -d "$PWD/build/.install-XXXXXXXX")"
trap 'rm -rf "$stage"' EXIT
candidate="$stage/NTSCRT.app"
ditto "$source_app/Contents" "$candidate/Contents"
test -x "$candidate/Contents/MacOS/NTSCRT"
if [[ "$(plutil -extract CFBundleIdentifier raw "$candidate/Contents/Info.plist")" != academy.urm.ntscrt ]]; then
    echo "Unexpected NTSCRT bundle identifier. Keeping the current Dock build." >&2
    exit 1
fi
codesign --verify --deep --strict "$candidate"

# Keep the working build available until its replacement is complete. Swap
# both Contents directories in one filesystem operation, even if the app
# is open. The exit trap then removes the old contents.
mkdir -p "$app"
if [[ -d "$app/Contents" ]]; then
    /usr/bin/python3 -I - "$candidate/Contents" "$app/Contents" <<'PY'
import ctypes, os, sys
rename = ctypes.CDLL(None, use_errno=True).renamex_np
rename.argtypes = (ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint)
RENAME_SWAP = 0x00000002
if rename(os.fsencode(sys.argv[1]), os.fsencode(sys.argv[2]), RENAME_SWAP):
    err = ctypes.get_errno()
    raise OSError(err, os.strerror(err))
PY
else
    mv "$candidate/Contents" "$app/Contents"
fi

touch "$app"
register=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
# Only the stable path should be registered, never a packaging copy.
for stale in "$PWD/dist/NTSCRT.app" "$PWD/dist/dmg-stage/NTSCRT.app"; do
    "$register" -u "$stale" >/dev/null 2>&1 || true
done
"$register" -f -R -trusted "$app" || echo "Could not refresh Launch Services for $app" >&2
echo "Updated $app ($(plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist"))"
