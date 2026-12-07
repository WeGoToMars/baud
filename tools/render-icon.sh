#!/bin/sh
# Renders assets/baud.icon (from XCode Icon Composer)
# Needs Xcode and Python 3 with Pillow.
set -eu
cd "$(dirname "$0")/.."
ictool="$(xcode-select -p)/../Applications/Icon Composer.app/Contents/Executables/ictool"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
"$ictool" assets/baud.icon --export-image --output-file "$tmp/body.png" \
  --platform macOS --rendition Default --width 824 --height 824 --scale 1 >/dev/null
python3 - "$tmp/body.png" assets/icon.png <<'PY'
import sys
from PIL import Image
body = Image.open(sys.argv[1]).convert("RGBA").resize((412, 412), Image.LANCZOS)
icon = Image.new("RGBA", (512, 512), (0, 0, 0, 0))
icon.alpha_composite(body, (50, 50))
icon.save(sys.argv[2], optimize=True)
PY
