#!/bin/bash
# Builds everything for 64-bit ARM and runs every test under emulation:
# the unit tests (NEON kernels, the stretcher in both precisions, the
# decoders with libopus and FDK AAC cross-built), the player tests, and a comparison
# of what the ARM build decodes with what this machine's build decodes.
#
#   tools/test-arm.sh [quick]
#
# Run inside the dev container: it needs the aarch64 Rust target,
# aarch64-linux-gnu-gcc and qemu-aarch64. Without the audio device
# backend, which would need the target's ALSA libraries.
# `quick` leaves out the tests that play in real time.
cd "$(dirname "$0")/.." || exit 1
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
export CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu"
export CARGO_TARGET_DIR=target-arm
TARGET=aarch64-unknown-linux-gnu
# Everything but the device output: every format, and both C decoders
# (libopus and FDK AAC) cross-built.
ALL=opus,mp3,aac,fdk-aac,alac,vorbis,matroska,more-formats
failed=0
run() {
  # $1: what it is; the rest: cargo arguments.
  local what=$1; shift
  local out
  out=$(cargo "$@" 2>&1)
  local code=$?
  local passed
  passed=$(echo "$out" | grep -E '^test result' | sed -E 's/.* ([0-9]+) passed.*/\1/' | paste -sd+ | bc 2>/dev/null)
  if [ $code -eq 0 ]; then
    echo "PASS  $what${passed:+: $passed tests}"
  else
    echo "FAIL  $what"
    echo "$out" | grep -E '^error|FAILED|panicked|failed|could not|linker' -A6 | head -40
    failed=1
  fi
}

run "everything builds (library, tools, tests)" build --release --target $TARGET --no-default-features --features $ALL --all-targets
run "unit tests" test --release --target $TARGET --no-default-features --features $ALL --lib
run "stretcher in single precision" test --release --target $TARGET --no-default-features --features fast-stretch --lib -- render
if [ "$1" != quick ]; then
  # One at a time: under emulation the machine is several times slower,
  # and these play against the clock.
  run "player tests" test --release --target $TARGET --no-default-features --features $ALL --tests -- --test-threads 1
fi
cargo test --release --target $TARGET --lib --no-default-features --features $ALL -- --ignored stretcher_speed --nocapture 2>&1 | grep -E '^stretcher kernels' | sed 's/^/      /'

# The same file through both builds.
W=../music-work
NATIVE=${NATIVE_DECODE:-target-dev/release/rustyamp-decode}
ARM="qemu-aarch64 -L /usr/aarch64-linux-gnu target-arm/$TARGET/release/rustyamp-decode"
S=$(mktemp -d)
if [ -x "$NATIVE" ] && [ -d $W/decode-tmp ]; then
  for f in $W/tracks/0000.flac $W/decode-tmp/0000.128.opus $W/decode-tmp/0000.join.a.mp3 $W/decode-tmp/0000.join.a.ogg $W/decode-tmp/0000.join.a.m4a $W/decode-tmp/0000.he5.m4a $W/decode-tmp/0000.he29.m4a $W/decode-tmp/0000.wide.7.1.m4a; do
    [ -f "$f" ] || continue
    $NATIVE "$f" --out $S/native.raw --frames 2000000 >/dev/null 2>&1
    $ARM "$f" --out $S/arm.raw --frames 2000000 >/dev/null 2>&1
    if cmp -s $S/native.raw $S/arm.raw; then
      echo "PASS  $(basename "$f") decodes to the same samples on both"
    else
      # Lossy decoders round differently from one processor to another.
      worst=$(python3 -I - $S/native.raw $S/arm.raw <<'PY'
import sys, array
a = array.array('f'); b = array.array('f')
with open(sys.argv[1], 'rb') as f: a.frombytes(f.read())
with open(sys.argv[2], 'rb') as f: b.frombytes(f.read())
if len(a) != len(b) or not a:
    print('length', len(a) // 2, 'against', len(b) // 2)
else:
    import math
    worst = max(abs(x - y) for x, y in zip(a, b))
    print('%.1f' % (20 * math.log10(worst) if worst > 0 else -999))
PY
)
      case "$worst" in
        length*) echo "FAIL  $(basename "$f"): $worst frames"; failed=1 ;;
        *) # The FDK library works in fixed point, and on ARM it chooses
           # shorter multiplications: its output there is its own, a
           # little further from this machine's than rounding alone.
           limit=-90
           case "$f" in *.he5.*|*.he29.*|*.wide.7.1.m4a) limit=-50 ;; esac
           if [ "$(echo "$worst < $limit" | bc)" = 1 ]; then
             echo "PASS  $(basename "$f") decodes alike on both (largest difference $worst dB)"
           else
             echo "FAIL  $(basename "$f"): largest difference $worst dB"; failed=1
           fi ;;
      esac
    fi
  done
else
  echo "      (no native build or test files here: decoding not compared)"
fi
rm -rf "$S"
[ $failed -eq 0 ] && echo "all passed" || echo "SOMETHING FAILED"
exit $failed
