#!/usr/bin/env bash
# Damaged-input check: makes a short file in every format the engine reads,
# then decodes many randomly damaged copies of them. Passes when none makes
# the decoder panic, hang or run away.
#
#   tools/fuzz/run.sh [RUNS_PER_ROUND] [ROUNDS]
#
# Environment: FUZZ_TRACKS (folder of NNNN.flac tracks), FUZZ_TMP (work
# folder), FUZZ_ENGINE (folder holding the built tools).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
runs="${1:-20000}"
rounds="${2:-4}"
tracks="${FUZZ_TRACKS:-$root/music-work/tracks}"
tmp="${FUZZ_TMP:-$root/music-work/fuzz-tmp}"
engine="${FUZZ_ENGINE:-$here/../../target/release}"
mkdir -p "$tmp/seeds" "$tmp/failures"
src="$tracks/0008.flac"
make() { [ -s "$tmp/seeds/$1" ] || ffmpeg -v error -y -ss 40 -t 2 -i "$src" "${@:2}" "$tmp/seeds/$1"; }
make a.flac -c:a flac
make a.wav -c:a pcm_s16le
make a24.wav -c:a pcm_s24le
make a.opus -c:a libopus -b:a 96k
make a.mp3 -c:a libmp3lame -b:a 128k
make a.m4a -c:a aac -b:a 128k
make alac.m4a -c:a alac
make a.ogg -c:a libvorbis -q:a 4
make a.webm -c:a libopus -b:a 96k
make a.mka -c:a flac
make a.aiff -c:a pcm_s16be
make a.caf -c:a pcm_s16le
make mono.opus -ac 1 -c:a libopus -b:a 48k
make wide.opus -af "pan=5.1|FL=c0|FR=c1|FC=c0|LFE=c1|BL=c0|BR=c1" -c:a libopus -b:a 128k
# AAC of the kinds that go through the FDK library: 7.1, and HE-AAC, which
# ffmpeg does not encode: made with the decode check's small tool, where
# there is a libfdk-aac to build it with.
make wide71.m4a -af "pan=7.1|FL=c0|FR=c1|FC=c0|LFE=c1|BL=c0|BR=c1|SL=c0|SR=c1" -c:a aac -b:a 256k
if [ -x "$tmp/fdkenc" ] || gcc -O2 -o "$tmp/fdkenc" "$here/../decode-check/fdkenc.c" -lfdk-aac 2>/dev/null; then
  for kind in 5:48000 29:32000; do
    name="he${kind%%:*}"
    if [ ! -s "$tmp/seeds/$name.m4a" ]; then
      ffmpeg -v error -ss 40 -t 2 -i "$src" -f s16le -ac 2 -ar 44100 - \
        | "$tmp/fdkenc" "${kind%%:*}" "${kind##*:}" 44100 2 2 0 > "$tmp/seeds/$name.aac"
      ffmpeg -v error -y -i "$tmp/seeds/$name.aac" -c copy "$tmp/seeds/$name.m4a"
    fi
  done
else
  echo "no libfdk-aac to make HE-AAC files with: those are left out"
fi
status=0
# A limit on memory, so that a file that makes the decoder ask for
# gigabytes fails at once instead of filling the machine.
ulimit -v "${FUZZ_MEMORY_KB:-4000000}"
for round in $(seq 1 "$rounds"); do
  # A time limit as well: a hang inside one run would otherwise go on for
  # ever. To find the run that hung or died, run the round again with
  # RUSTYAMP_FUZZ_TRACE=1, which names each run before it starts.
  timeout 3600 "$engine/rustyamp-fuzz" --runs "$runs" --seed "$round" --save "$tmp/failures" "$tmp"/seeds/* || {
    status=$?
    echo "round $round ended with status $status"
    break
  }
done
[ "$status" = 0 ] && echo "PASS  no damaged file made the decoder panic, hang or run away" || echo "FAIL  see $tmp/failures (status $status)"
exit "$status"
