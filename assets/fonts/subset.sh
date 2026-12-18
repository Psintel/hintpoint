#!/bin/sh
# Regenerates the embedded label font: a subset of DejaVu Sans Bold.
#
# The result is committed, so this only needs to run when the character set changes.
# It needs fontTools (`python3 -m pip install fonttools`); nothing else in the build does.
#
# License: DejaVu fonts are (c) Bitstream, with DejaVu changes in the public domain.
# The license permits modified versions under names that contain neither "Bitstream" nor "Vera";
# see LICENSE-DejaVu.txt next to this script.
set -eu

SRC="${1:-/usr/share/fonts/TTF/DejaVuSans-Bold.ttf}"
OUT="$(dirname "$0")/DejaVuSans-Bold-hintpoint.ttf"

# ASCII, Latin-1, basic Cyrillic, typographic quotes and dashes, arrows, multiplication sign.
UNICODES="U+0020-007E,U+00A0-00FF,U+0400-045F,U+2013,U+2018-201D,U+2022,U+2026,U+2190-2193"

pyftsubset "$SRC" \
    --output-file="$OUT" \
    --unicodes="$UNICODES" \
    --layout-features='' \
    --no-hinting \
    --notdef-outline \
    --recommended-glyphs \
    --name-IDs='*'

echo "wrote $OUT ($(wc -c < "$OUT") bytes)"
