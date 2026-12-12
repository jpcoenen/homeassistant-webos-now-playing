#!/bin/bash
# Build the Homebrew Channel IPK. Run in WSL/Linux from the project folder after
# `cargo build --release` has been copied to dist/nowplaying.
set -euo pipefail
ID=dev.homebrew.webosnowplaying
VER=$(sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' app/appinfo.json)
BIN=${BIN:-dist/nowplaying}
OUT=dist/${ID}_${VER}_arm.ipk

W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
A=$W/data/usr/palm/applications/$ID
P=$W/data/usr/palm/packages/$ID
mkdir -p "$A" "$P" "$W/control"

cp app/appinfo.json app/index.html app/app.js app/icon.png app/largeIcon.png app/autostart.sh "$A/"
cp "$BIN" "$A/nowplaying"
sed -i 's/\r$//' "$A/autostart.sh"
chmod 644 "$A"/*
chmod 755 "$A/nowplaying" "$A/autostart.sh"

cat > "$P/packageinfo.json" <<EOF
{
  "app": "$ID",
  "id": "$ID",
  "loc_name": "webOS Now Playing",
  "package_format_version": 2,
  "vendor": "Homebrew",
  "version": "$VER"
}
EOF

cat > "$W/control/control" <<EOF
Package: $ID
Version: $VER
Section: misc
Priority: optional
Architecture: arm
Installed-Size: $(du -sk "$W/data" | cut -f1)
Maintainer: webos-now-playing
Description: Reports what's playing on this TV to Home Assistant
webOS-Package-Format-Version: 2
webOS-Packager-Version: x.y.x
EOF
echo 2.0 > "$W/debian-binary"

tar --owner=0 --group=0 --numeric-owner -C "$W/control" -czf "$W/control.tar.gz" ./control
tar --owner=0 --group=0 --numeric-owner -C "$W/data" -czf "$W/data.tar.gz" .
# Classic Debian-style ar archive. GNU ar appends "/" to member names, which webOS's
# installer rejects ("Failed to extract package"), so write the headers ourselves.
now=$(date +%s)
{
  printf '!<arch>\n'
  for f in debian-binary control.tar.gz data.tar.gz; do
    size=$(stat -c %s "$W/$f")
    printf '%-16s%-12s%-6s%-6s%-8s%-10s`\n' "$f" "$now" 0 0 100644 "$size"
    cat "$W/$f"
    [ $((size % 2)) -eq 1 ] && printf '\n'
  done
} > "$W/pkg.ipk"
mkdir -p dist
cp "$W/pkg.ipk" "$OUT"
echo "$OUT ($(du -k "$OUT" | cut -f1) KB)"
