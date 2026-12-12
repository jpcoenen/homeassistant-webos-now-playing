#!/bin/bash
# Write the Homebrew Channel repository index (homebrew/apps.json + manifest.json) for one IPK.
# Usage: tv-app/make-repo-index.sh <ipk> <version>   (run from the repository root)
set -euo pipefail
IPK=${1:?ipk path}
VER=${2:?version}
GH=https://github.com/jpcoenen/homeassistant-webos-now-playing
RAW=https://raw.githubusercontent.com/jpcoenen/homeassistant-webos-now-playing/main
ID=dev.homebrew.webosnowplaying
SHA=$(sha256sum "$IPK" | cut -d' ' -f1)
SIZE=$(stat -c %s "$IPK")

mkdir -p homebrew
MANIFEST=$(cat <<JSON
{
  "id": "$ID",
  "version": "$VER",
  "type": "web",
  "title": "webOS Now Playing",
  "appDescription": "Reports what's playing on this TV (app, title, episode, position) to Home Assistant.",
  "iconUri": "$RAW/tv-app/app/largeIcon.png",
  "sourceUrl": "$GH",
  "rootRequired": true,
  "ipkUrl": "$GH/releases/download/v$VER/$(basename "$IPK")",
  "ipkHash": { "sha256": "$SHA" },
  "ipkSize": $SIZE
}
JSON
)
printf '%s\n' "$MANIFEST" > homebrew/manifest.json
cat > homebrew/apps.json <<JSON
{
  "paging": { "page": 1, "count": 1, "maxPage": 1, "itemsTotal": 1, "prevUrl": null, "nextUrl": null },
  "packages": [
    {
      "id": "$ID",
      "title": "webOS Now Playing",
      "iconUri": "$RAW/tv-app/app/largeIcon.png",
      "manifestUrl": "$RAW/homebrew/manifest.json",
      "manifest": $(printf '%s' "$MANIFEST" | sed '2,$s/^/      /'),
      "category": "utility",
      "shortDescription": "Shows in Home Assistant exactly what's playing on the TV",
      "requirements": { "webosRelease": ">=4.0" }
    }
  ]
}
JSON
echo "homebrew/apps.json: $ID $VER sha256=$SHA"
