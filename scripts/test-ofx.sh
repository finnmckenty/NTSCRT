#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
plugin="${1:-$PWD/build/NTSCRT.ofx.bundle}/Contents/MacOS/NTSCRT.ofx"
arch="${OFX_TEST_ARCH:-$(uname -m)}"
host="build/ofx-test-$arch"
clang++ -arch "$arch" -std=c++17 -O2 -Wall -Wextra -I Vendor/ntsc-rs/crates/openfx-plugin/vendor/openfx/include \
  Tests/OFX/host.cpp -o "$host"
"$host" "$plugin"
