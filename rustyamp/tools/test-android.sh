#!/bin/bash
# Runs the tests of the Android output on a device or an emulator that adb
# is connected to (64-bit; ANDROID_SERIAL chooses among several). They play a
# quiet tone for a few seconds.
#
#   tools/test-android.sh [aarch64|x86_64]
set -e
cd "$(dirname "$0")/.."
NDK=${ANDROID_NDK_HOME:-$HOME/toolchains/android-ndk-r27c}
BIN=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
target=${1:-x86_64}-linux-android; under=${target//-/_}; upper=$(echo "$under" | tr a-z A-Z)
export ANDROID_NDK_HOME=$NDK "CARGO_TARGET_${upper}_LINKER=$BIN/${target}26-clang" CARGO_TARGET_DIR=${RUSTYAMP_TARGETS:-.}/target-android
export "CC_${under}=$BIN/${target}26-clang" "CXX_${under}=$BIN/${target}26-clang++" "AR_${under}=$BIN/llvm-ar"
test=$(cargo test --release --lib --no-run --target "$target" --message-format=json \
  | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)
adb push "$test" /data/local/tmp/rustyamp-test > /dev/null
adb shell "chmod 755 /data/local/tmp/rustyamp-test; /data/local/tmp/rustyamp-test --nocapture --test-threads=1 aaudio offload output"
adb shell rm /data/local/tmp/rustyamp-test
