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
~/venv-train/bin/python tools/jellyfin-check/check.py "$WORK/session.json" "$WORK/../jellyfin-tmp" '"${1:-quick}"
