#!/usr/bin/env bash
# Measures what playback costs: processor seconds per hour of playback,
# wakeups per second and memory on the heap (at the end, and the most at
# any time), in a few standard situations. Each one plays in real
# time to an output that goes nowhere, so the whole run takes a few minutes.
#
#   tools/efficiency/run.sh [SECONDS_PER_CASE]
#
# Environment: EFF_TRACKS (folder of NNNN.flac tracks), EFF_TMP (scratch
# folder), EFF_ENGINE (folder holding the built tools), EFF_OUT (where the
# result is saved as JSON; default: EFF_TMP/efficiency.json).
# Run it on an otherwise idle machine: the numbers are small enough for
# other work to disturb them.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
secs="${1:-30}"
tracks="${EFF_TRACKS:-$root/music-work/tracks}"
tmp="${EFF_TMP:-$root/music-work/efficiency-tmp}"
engine="${EFF_ENGINE:-$here/../../target/release}"
out="${EFF_OUT:-$tmp/efficiency.json}"
mkdir -p "$tmp"
python="${PYTHON:-python3}"

# Two 44.1 kHz tracks, and the first one as Opus.
a="$tracks/0001.flac"
b="$tracks/0002.flac"
opus="$tmp/0001.opus"
[ -s "$opus" ] || ffmpeg -v error -y -i "$a" -c:a libopus -b:a 128k "$opus"

play() { "$engine/rustyamp-play" --cache "$tmp/cache" --report 100000 --for "$secs" "$@" 2>/dev/null | tail -1; }

# Analyse the two tracks beforehand, so that the transition case measures
# playing and not analysis.
"$engine/rustyamp-play" --cache "$tmp/cache" --for 1 --output null:44100 --fade sweeter "$a" "$b" >/dev/null 2>&1 || true

{
  echo "flac_native $(play --output null:44100 --no-analysis --start 30 "$a")"
  echo "flac_resampled $(play --output null:48000 --no-analysis --start 30 "$a")"
  echo "opus_native $(play --output null:48000 --no-analysis --start 30 "$opus")"
  echo "sweeter_transition $(play --output null:44100 --fade sweeter --tail "$((secs / 2))" "$a" "$b")"
  echo "paused $(play --output null:44100 --no-analysis --start 30 --paused "$a")"
} > "$tmp/efficiency.lines"

"$python" - "$tmp/efficiency.lines" "$out" "$secs" <<'PY'
import json, sys, time
lines, out, secs = sys.argv[1:4]
cases = {}
for line in open(lines):
    name, _, body = line.partition(" ")
    cases[name] = json.loads(body)
print(f"{'case':<20}{'cpu s per hour':>16}{'wakeups per s':>15}{'underrun frames':>17}{'heap MB':>9}{'peak MB':>9}")
for name, c in cases.items():
    print(f"{name:<20}{c['cpu_s_per_hour']:>16.2f}{c['wakeups_per_s']:>15.2f}{c['underrun_frames']:>17}"
          f"{c.get('heap_mb', 0):>9.1f}{c.get('heap_peak_mb', 0):>9.1f}")
    for thread, t in sorted(c["threads"].items()):
        print(f"    {thread:<16}{t['cpu_s_per_hour']:>16.2f}{t['wakeups_per_s']:>15.2f}")
json.dump({"taken": time.strftime("%Y-%m-%dT%H:%M:%S"), "seconds_per_case": float(secs), "cases": cases}, open(out, "w"), indent=1)
print("saved", out)
PY
