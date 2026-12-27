#!/bin/bash
# Plays from a real Jellyfin through a link that changes speed. Run on the
# host; it enters the dev container, where jellyfin-server and
# jellyfin-ffmpeg are installed.
#   tools/jellyfin-check/run.sh [quick|full]
# The server runs on this machine only, cannot reach anything else, and is
# given copies of a few tracks with their tags taken off.
HERE="$(cd "$(dirname "$0")" && pwd)"
exec distrobox enter finamp-dev -- bash -lc '
set -e
cd "'"$HERE"'/../.."
WORK="$PWD/../music-work/jellyfin"
cargo build --release 2>&1 | grep -E "^(error|warning)" -A8 || true
mkdir -p "$WORK/config" "$WORK/library/Test Artist/Test Album"
cp -n tools/jellyfin-check/network.xml "$WORK/config/network.xml"
for i in 0 1 2 3 4 5; do
  to="$WORK/library/Test Artist/Test Album/0$((i+1)) - Track $((i+1)).flac"
  [ -f "$to" ] || ffmpeg -v error -y -i "$WORK/../tracks/000$i.flac" -map 0:a:0 -map_metadata -1 -c copy "$to"
done
started=""
if ! curl -s -m 2 -o /dev/null http://127.0.0.1:18096/System/Info/Public; then
  tools/jellyfin-check/serve.sh "$WORK" &
  started=$!
  trap "kill $started 2>/dev/null" EXIT
fi
~/venv-train/bin/python tools/jellyfin-check/setup.py http://127.0.0.1:18096 "$WORK/library" "$WORK/session.json"
# A server that has sat idle takes most of a second over its first
# answer, which is not what the start times below are about.
~/venv-train/bin/python - "$WORK/session.json" <<WARM
import json, sys, urllib.request
session = json.load(open(sys.argv[1]))
for track in session["tracks"][:2]:
    ask = urllib.request.Request(session["server"] + "/Items/" + track["id"] + "/File",
                                 headers={"Authorization": "MediaBrowser Token=\"" + session["token"] + "\"", "Range": "bytes=0-65535"})
    urllib.request.urlopen(ask, timeout=20).read()
WARM
cargo build --release -p rustyamp-capi 2>&1 | grep -E "^(error|warning)" -A8 || true
~/venv-train/bin/python tools/jellyfin-check/downloads.py target/release/librustyamp.so "$WORK/session.json"
~/venv-train/bin/python tools/jellyfin-check/check.py "$WORK/session.json" "$WORK/../jellyfin-tmp" '"${1:-quick}"
