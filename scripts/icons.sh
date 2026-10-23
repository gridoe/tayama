#!/usr/bin/env bash
# Draw the panel's button icons into assets/icons/ as 128 px PNGs.
#
# The shapes are Lucide icons (https://lucide.dev, ISC licence), drawn white:
# the transport glyphs filled, the modes as 2 px strokes. The PNGs are
# committed; run this again only after changing a shape. Needs rsvg-convert.
# The bot uploads each icon once, by name, so a redrawn icon only reaches
# Discord after the old emoji is deleted in the developer portal.
set -euo pipefail
cd "$(dirname "$0")/../assets/icons"

FILLED='fill="#fff" stroke="#fff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"'
STROKED='fill="none" stroke="#fff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"'

draw() {
  local name=$1 style=$2 body=$3
  printf '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" %s>%s</svg>' "$style" "$body" \
    | rsvg-convert -w 128 -h 128 -o "$name.png"
  echo "  $name.png"
}

draw shuffle "$STROKED" '<path d="m18 14 4 4-4 4"/><path d="m18 2 4 4-4 4"/><path d="M2 18h1.973a4 4 0 0 0 3.3-1.7l5.454-7.6a4 4 0 0 1 3.3-1.7H22"/><path d="M2 6h1.972a4 4 0 0 1 3.6 2.2"/><path d="M22 18h-6.041a4 4 0 0 1-3.3-1.8l-.359-.45"/>'
draw previous "$FILLED" '<polygon points="19 20 9 12 19 4 19 20"/><line x1="5" x2="5" y1="19" y2="5"/>'
draw play "$FILLED" '<polygon points="6 3 20 12 6 21 6 3"/>'
draw pause "$FILLED" '<rect x="14" y="4" width="4" height="16" rx="1"/><rect x="6" y="4" width="4" height="16" rx="1"/>'
draw next "$FILLED" '<polygon points="5 4 15 12 5 20 5 4"/><line x1="19" x2="19" y1="5" y2="19"/>'
draw repeat "$STROKED" '<path d="m17 2 4 4-4 4"/><path d="M3 11v-1a4 4 0 0 1 4-4h14"/><path d="m7 22-4-4 4-4"/><path d="M21 13v1a4 4 0 0 1-4 4H3"/>'
draw autoplay "$STROKED" '<path d="M12 12c-2-2.67-4-4-6-4a4 4 0 1 0 0 8c2 0 4-1.33 6-4Zm0 0c2 2.67 4 4 6 4a4 4 0 0 0 0-8c-2 0-4 1.33-6 4Z"/>'
draw stop "$FILLED" '<rect x="6" y="6" width="12" height="12" rx="2"/>'
