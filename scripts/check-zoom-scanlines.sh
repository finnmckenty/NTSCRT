#!/bin/bash
# Regression check: scanlines must survive zooming in with integer scale on.
#
# The integer-scale path renders at a whole-multiple floor (so the shader has
# room to draw scanlines) and box-averages down to the display size. That
# average can flatten scanlines almost completely (a 6x -> 2x fit leaves ~4%
# of the modulation). Request a fractional zoom close to 6x. The picture
# must snap to 6x the fit and retain the detail of the full render.
#
# Measures the drawable's own pixels via CRT_COMPOSITE_DUMP — never
# `screencapture`, which returns a 1x image of a 2x window and halves the
# scanline detail it's supposed to measure. Metric: mean adjacent-row
# luminance delta at the dump center. Measured at this config: fixed build
# ~7-9, v0.10.0 behavior ~2.7 — threshold 4.5.
#
# Needs a GUI session. Not part of the release gate (GUI launches don't
# belong in one); run it by hand when touching PreviewView.composite() or
# PreviewScaling.
#
# Usage: scripts/check-zoom-scanlines.sh [source-image]
set -euo pipefail
cd "$(dirname "$0")/.."

SRC="${1:-docs/header.webp}"
BIN=".build/release/crt-app"
[ -f "$BIN" ] || { echo "build first: swift build -c release --product crt-app"; exit 1; }
[ -f "$SRC" ] || { echo "no source image: $SRC"; exit 1; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"; kill $APP_PID 2>/dev/null || true' EXIT

# Pin the configuration used to calibrate the threshold. The app now
# starts at 640 with the CRT off, which would measure the photo itself.
cat > "$TMP/look.json" <<'JSON'
{
  "version": 4,
  "downscale": {"enabled": true, "width": 320, "method": "nearest"},
  "glitch": {"enabled": false},
  "ntsc": {"enabled": false},
  "shader": {"enabled": true, "preset": "glow_gauss"},
  "view": {"integerScale": true, "compare": false, "animate": true}
}
JSON

# 1200pt wide keeps the preview drawable under 6x the 320px downscale
# on both 1x and 2x displays, so the render/display split (the code path
# under test) is actually active — verified against the app's own scale log.
CRT_SOURCE="$SRC" CRT_LOOK="$TMP/look.json" CRT_ZOOM=5.96 \
  CRT_WINDOW_SIZE=1200x1100 CRT_SCALE_LOG=1 \
  CRT_COMPOSITE_DUMP="$TMP/dump.png" "$BIN" > "$TMP/app.log" 2>&1 &
APP_PID=$!
disown $APP_PID

for _ in $(seq 1 30); do
  [ -f "$TMP/dump.png" ] && break
  sleep 1
done
kill $APP_PID 2>/dev/null || true
[ -f "$TMP/dump.png" ] || { echo "FAIL: no composite dump appeared"; exit 1; }

sips -s format bmp "$TMP/dump.png" --out "$TMP/dump.bmp" >/dev/null

python3 - "$TMP/dump.bmp" "$TMP/app.log" <<'EOF'
import re, struct, sys
lines = [line.strip() for line in open(sys.argv[2]) if '[scale] drawable' in line]
match = re.search(r'render (\d+)x(\d+) .*display (\d+)x(\d+) \(x(\d+)\).*picture (\d+)x(\d+)', lines[-1]) if lines else None
if not match:
    sys.exit("FAIL: missing render, fit or zoomed picture in the scale log")
print(lines[-1])
rw, rh, fw, fh, multiple, pw, ph = map(int, match.groups())
if (rw, rh) == (fw, fh) or not multiple or fw != 320 * multiple:
    sys.exit("FAIL: expected a 320-wide integer fit smaller than the render")
if (pw, ph) != (6 * fw, 6 * fh):
    sys.exit("FAIL: integer zoom did not snap to six times the fit")
d = open(sys.argv[1], 'rb').read()
off = struct.unpack('<I', d[10:14])[0]
w, h = struct.unpack('<ii', d[18:26])
bpp = struct.unpack('<H', d[28:30])[0] // 8
absh = abs(h); row = (w*bpp + 3) & ~3
def lum(x, y):
    yy = (absh-1-y) if h > 0 else y
    i = off + yy*row + x*bpp
    return 0.2126*d[i+2] + 0.7152*d[i+1] + 0.0722*d[i]
total = n = 0
for x in range(w//2-80, w//2+80, 4):
    for y in range(absh//2-200, absh//2+200):
        total += abs(lum(x, y) - lum(x, y+1)); n += 1
m = total/n
print(f"row modulation: {m:.2f} (threshold 4.5)")
if m <= 4.5:
    sys.exit("FAIL: zoomed preview has no scanline modulation")
print("PASS: integer zoom snapped and retained scanlines")
EOF
