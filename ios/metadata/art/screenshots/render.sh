#!/usr/bin/env bash
# Renders each App Store screenshot panel for the large (1320x2868) and medium (1206x2622) Dynamic
# Island iPhones, then strips alpha
#
# App Store Connect requires the medium size and doesn't scale it from the large one, and the two
# aspect ratios differ by under 0.1%, so the medium set is a resize of the large render
set -euo pipefail
cd "$(dirname "$0")"
CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
LARGE=../../en-US/screenshots/iphone-6.9
MEDIUM=../../en-US/screenshots/iphone-6.3
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$LARGE" "$MEDIUM"

n=1
for panel in keys hardware backup; do
  "$CHROME" --headless=new --disable-gpu --hide-scrollbars --force-device-scale-factor=1 \
    --allow-file-access-from-files --virtual-time-budget=3000 \
    --window-size=1320,2868 --screenshot="$TMP/$panel.png" "file://$PWD/panel.html#$panel" >/dev/null 2>&1
  magick "$TMP/$panel.png" -background '#040a1e' -alpha remove -alpha off -define png:color-type=2 "$LARGE/$n-$panel.png"
  magick "$LARGE/$n-$panel.png" -filter Lanczos -resize '1206x2622!' -define png:color-type=2 "$MEDIUM/$n-$panel.png"
  n=$((n + 1))
done
