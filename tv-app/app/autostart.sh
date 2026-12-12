#!/bin/sh
# Boot hook, symlinked as /var/lib/webosbrew/init.d/60-webos-now-playing by the app on connect.
# Starts the reporter from the app folder; the connection lives outside it so updates keep it.
A=$(dirname "$(readlink -f "$0")")
C=/home/root/webos-now-playing/config.json
[ -f "$C" ] || exit 0
pidof nowplaying >/dev/null && exit 0
nohup nice -n 10 "$A/nowplaying" --config "$C" >> /tmp/webos-now-playing.log 2>&1 &
