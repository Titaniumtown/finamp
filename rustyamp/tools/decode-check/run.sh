#!/bin/bash
# Builds the engine and checks its decoding against ffmpeg. Run on the host; it enters the dev container.
#   tools/decode-check/run.sh [quick|full]
# Needs ffmpeg and ffprobe (with libopus), and Python with numpy.
HERE="$(cd "$(dirname "$0")" && pwd)"
exec distrobox enter finamp-dev -- bash -lc '
set -e
cd "'"$HERE"'/../.."
cargo build --release --features fdk-aac 2>&1 | grep -E "^(error|warning)" -A8 || true
~/venv-train/bin/python tools/decode-check/check.py '"${1:-quick}"
