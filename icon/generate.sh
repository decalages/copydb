#!/bin/bash
# Regenerates copydb.icns, copydb.ico and copydb.png from copydb.svg, tray.png
# from tray.svg and tray-color.png from copydb.svg. macOS only; needs Python.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
sips -s format png copydb.svg --out "$tmp/icon.png" > /dev/null
mkdir "$tmp/copydb.iconset"
for size in 16 32 128 256 512; do
  sips -z $size $size "$tmp/icon.png" --out "$tmp/copydb.iconset/icon_${size}x${size}.png" > /dev/null
  sips -z $((size * 2)) $((size * 2)) "$tmp/icon.png" --out "$tmp/copydb.iconset/icon_${size}x${size}@2x.png" > /dev/null
done
iconutil -c icns "$tmp/copydb.iconset" -o copydb.icns
# Elsewhere than in the macOS app, the tile has no margin.
sips --cropToHeightWidth 856 856 "$tmp/icon.png" --out "$tmp/tile.png" > /dev/null
sips -z 256 256 "$tmp/tile.png" --out copydb.png > /dev/null
sips -z 32 32 "$tmp/tile.png" --out tray-color.png > /dev/null
sips -s format png tray.svg --out tray.png > /dev/null
sizes="16 20 24 32 40 48 64 128 256"
for size in $sizes; do
  sips -z $size $size "$tmp/tile.png" --out "$tmp/$size.png" > /dev/null
done
python3 - "$tmp" $sizes <<'PY'
import struct, sys
folder, *sizes = sys.argv[1:]
images = [open(f"{folder}/{size}.png", "rb").read() for size in sizes]
header, offset = struct.pack("<3H", 0, 1, len(images)), 6 + 16 * len(images)
for size, image in zip(sizes, images):
    header += struct.pack("<4B2H2I", int(size) % 256, int(size) % 256, 0, 0, 1, 32, len(image), offset)
    offset += len(image)
open("copydb.ico", "wb").write(header + b"".join(images))
PY
