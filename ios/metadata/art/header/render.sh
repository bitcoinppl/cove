#!/usr/bin/env bash
# Renders the product page header at Apple's exact size (3840x1646), then strips alpha
#
# GUIDES=1 draws Apple's safe area so the lockup can be checked against it
set -euo pipefail
cd "$(dirname "$0")"
CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
OUT=../../en-US/product-page-header.png
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# the safe area is the centered 1646x661 region from Apple's header template
hash="w=3840&h=1646&sx=1097&sy=493&sw=1646&sh=661${GUIDES:+&guides=1}"
"$CHROME" --headless=new --disable-gpu --hide-scrollbars --force-device-scale-factor=1 \
  --allow-file-access-from-files --virtual-time-budget=3000 \
  --window-size=3840,1646 --screenshot="$TMP/header.png" "file://$PWD/art.html#$hash" >/dev/null 2>&1
magick "$TMP/header.png" -background '#050c22' -alpha remove -alpha off -define png:color-type=2 "$OUT"
