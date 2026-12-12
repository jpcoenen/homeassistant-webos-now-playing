#!/bin/sh
# Install an IPK on the TV through webOS's developer install service (run on the TV as root).
# Usage: sh install-on-tv.sh /tmp/app.ipk
IPK=${1:?ipk path}
OUT=$(mktemp)
luna-send -i -w 60000 luna://com.webos.appInstallService/dev/install \
  "{\"id\":\"com.ares.defaultName\",\"ipkUrl\":\"$IPK\",\"subscribe\":true}" > "$OUT" 2>&1 &
LS=$!
i=0
while [ $i -lt 60 ]; do
  grep -q -E '"state": ?"(installed|install failed)"|"returnValue": ?false' "$OUT" && break
  sleep 1; i=$((i + 1))
done
kill $LS 2>/dev/null
grep -o -E '"(state|errorText|details)": ?("[^"]*"|\{[^}]*\})' "$OUT" | tail -4
rm -f "$OUT"
