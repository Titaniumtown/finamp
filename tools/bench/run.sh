#!/usr/bin/env bash
# One command for all the engine's timings: decoding each format,
# resampling, loudness, analysis, rendering transitions, and what playing
# costs in processor time, wakeups and memory. Saves the run and compares
# it with the one before.
#
#   tools/bench/run.sh [quick]
#
# `quick` leaves out the real-time playback cases (about two minutes).
# Every timing is the best of three either way: a single go straight
# after the machine was idle comes out as much as a third slow.
#
# Needs ffmpeg (to make the test files, once) and python3. Environment:
# BENCH_ENGINE (folder holding the tools built with --release; default
# target/release), BENCH_TRACKS (folder of NNNN.flac tracks), BENCH_TMP
# (scratch folder), BENCH_OUT (where runs are kept), PYTHON.
# Run it on an otherwise idle machine and compare runs of the same machine
# only.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
engine="${BENCH_ENGINE:-$here/../../target/release}"
tracks="${BENCH_TRACKS:-$root/music-work/tracks}"
tmp="${BENCH_TMP:-$root/music-work/bench-tmp}"
out="${BENCH_OUT:-$root/music-work/bench}"
goes=3
play=20
if [ "${1:-}" = quick ]; then play=0; fi
exec "${PYTHON:-python3}" "$here/bench.py" "$engine" "$tracks" "$tmp" "$out" "$goes" "$play"
