#!/usr/bin/env bash
# Draw the panel's button icons into assets/icons/ as 128 px PNGs.
#
# The shapes are tayama's own, on a 24-unit grid and drawn white: the
# transport glyphs filled with softly rounded corners, the modes as 2-unit
# strokes. The PNGs are committed; run this again only after changing a shape.
# Needs rsvg-convert. A redrawn icon reaches Discord on the bot's next start,
# since each emoji's name carries a fingerprint of its image.
set -euo pipefail
cd "$(dirname "$0")/../assets/icons"

FILLED='fill="#fff" stroke="#fff" stroke-width="1.5" stroke-linejoin="round" stroke-linecap="round"'
STROKED='fill="none" stroke="#fff" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"'

draw() {
  local name=$1 style=$2 body=$3
  printf '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" %s>%s</svg>' "$style" "$body" \
    | rsvg-convert -w 128 -h 128 -o "$name.png"
  echo "  $name.png"
}

# A triangle pointing right.
draw play "$FILLED" '<path d="M7 4.2 19.6 12 7 19.8Z"/>'
# Two bars with a gap as wide as one of them.
draw pause "$FILLED" '<rect x="5.75" y="4.5" width="4.25" height="15" rx="0.9"/><rect x="14" y="4.5" width="4.25" height="15" rx="0.9"/>'
draw stop "$FILLED" '<rect x="5.75" y="5.75" width="12.5" height="12.5" rx="1.8"/>'
# A smaller triangle against a bar: mirror images of each other.
draw previous "$FILLED" '<path d="M18.8 5.2 9.2 12 18.8 18.8Z"/><rect x="4.6" y="5.2" width="2.8" height="13.6" rx="0.7"/>'
draw next "$FILLED" '<path d="M5.2 5.2 14.8 12 5.2 18.8Z"/><rect x="16.6" y="5.2" width="2.8" height="13.6" rx="0.7"/>'
# Two arcs of one circle, each ending in an arrowhead: round and round.
draw repeat "$STROKED" '<path d="M19.5 12a7.5 7.5 0 0 1-12.6 5.5"/><path d="M4.5 12a7.5 7.5 0 0 1 12.6-5.5"/><path d="M17.6 3.2v3.6h-3.6"/><path d="M6.4 20.8v-3.6h3.6"/>'
# A figure of eight on its side: it keeps going.
draw autoplay "$STROKED" '<path d="M12 12c-1.9-2.6-3.5-3.9-5.4-3.9a3.9 3.9 0 0 0 0 7.8c1.9 0 3.5-1.3 5.4-3.9s3.5-3.9 5.4-3.9a3.9 3.9 0 0 1 0 7.8c-1.9 0-3.5-1.3-5.4-3.9Z"/>'
