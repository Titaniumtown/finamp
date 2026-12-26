#!/bin/bash
# Runs a Jellyfin for the streaming check, in the dev container: on this
# machine only, and unable to reach anything else.
#   serve.sh <folder for its data>
# The folder needs config/network.xml to bind it to 127.0.0.1.
set -e
cd "$1"
mkdir -p data cache config log
# Whatever the server would ask of the outside world goes nowhere.
export HTTP_PROXY=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
export http_proxy=$HTTP_PROXY https_proxy=$HTTPS_PROXY NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost
exec jellyfin --datadir "$PWD/data" --cachedir "$PWD/cache" --configdir "$PWD/config" --logdir "$PWD/log" \
  --ffmpeg /usr/lib/jellyfin-ffmpeg/ffmpeg --nowebclient > log/stdout.txt 2>&1
