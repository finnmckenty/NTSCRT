#!/usr/bin/env bash
# Build the same pinned Metal library for the Dock app and for releases.
set -euo pipefail
cd "$(dirname "$0")/.."
./scripts/prepare-librashader.sh metal

# Use the stable toolchain directly when present, like build-ntscrs.sh.
# A host-only Rust install still works for local development.
tc="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin"
if [[ -x "$tc/bin/cargo" ]]; then
  export PATH="$tc/bin:$PATH" RUSTC="$tc/bin/rustc"
fi
export CARGO_TARGET_DIR="$PWD/build/librashader-src/target"
parts=()
for target in aarch64-apple-darwin x86_64-apple-darwin; do
  if [[ -d "$("${RUSTC:-rustc}" --print target-libdir --target "$target")" ]]; then
    (cd build/librashader-src && cargo build --locked --release -p librashader-capi --features stable --target "$target")
    parts+=("$CARGO_TARGET_DIR/$target/release/liblibrashader_capi.dylib")
  fi
done
if [[ ${#parts[@]} -eq 0 ]]; then
  echo 'Install a macOS Rust target to build librashader (see DEVELOPMENT.md).' >&2
  exit 1
fi

# Never overwrite a library mapped by a running copy of the app in place.
mkdir -p Vendor/librashader
stage=$(mktemp -d "$PWD/build/.librashader-XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
lib="$stage/librashader.dylib"
lipo -create "${parts[@]}" -output "$lib"
install_name_tool -id @rpath/librashader.dylib "$lib"
codesign --force --sign - "$lib"
codesign --verify --strict --all-architectures "$lib"
echo "Built librashader for $(lipo -archs "$lib")"
mv "$lib" Vendor/librashader/librashader.dylib
