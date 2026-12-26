#!/bin/bash
# Builds the engine for the systems it is not developed on, to see that
# it builds: Windows, Android (three processors) and, as far as can be
# done without Apple's own tools, macOS and iOS.
#
#   tools/build-others.sh
#
# Run inside the dev container. Needs the Rust targets named below,
# mingw-w64-gcc for Windows, and the Android NDK (ANDROID_NDK_HOME, by
# default ~/toolchains/android-ndk-r27c). Nothing built here is run.
cd "$(dirname "$0")/.." || exit 1
# Where the build output goes.
TARGETS=${RUSTYAMP_TARGETS:-.}
NDK=${ANDROID_NDK_HOME:-$HOME/toolchains/android-ndk-r27c}
# Android 8.0: the first with the audio interface the device output uses.
API=26
failed=0
try() {
  local what=$1; shift
  local out
  if out=$("$@" 2>&1); then
    local warnings
    warnings=$(echo "$out" | grep -c '^warning')
    echo "PASS  $what$([ "$warnings" -gt 0 ] && echo " ($warnings warnings)")"
    echo "$out" | grep '^warning' -A6 | head -30
  else
    echo "FAIL  $what"
    echo "$out" | grep -E '^error|panicked|could not|not found|undefined' -A8 | head -50
    failed=1
  fi
}

# Windows, whole: the engine, the device output, Opus, every tool and test.
CARGO_TARGET_DIR=$TARGETS/target-win try "Windows (x86-64): everything" \
  cargo build --release --target x86_64-pc-windows-gnu --all-targets --features fdk-aac

CARGO_TARGET_DIR=$TARGETS/target-win try "Windows (x86-64): the shared library" \
  cargo build --release --target x86_64-pc-windows-gnu -p rustyamp-capi

# Android: the library as an app would link it, with the device output and Opus.
if [ -d "$NDK" ]; then
  BIN=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
  export ANDROID_NDK_HOME=$NDK ANDROID_NDK_ROOT=$NDK ANDROID_NDK=$NDK
  for pair in aarch64-linux-android:aarch64-linux-android armv7-linux-androideabi:armv7a-linux-androideabi x86_64-linux-android:x86_64-linux-android; do
    target=${pair%%:*}; clang=${pair##*:}
    under=${target//-/_}; upper=$(echo "$under" | tr a-z A-Z)
    export "CARGO_TARGET_${upper}_LINKER=$BIN/${clang}${API}-clang"
    export "CC_${under}=$BIN/${clang}${API}-clang" "CXX_${under}=$BIN/${clang}${API}-clang++" "AR_${under}=$BIN/llvm-ar"
    CARGO_TARGET_DIR=$TARGETS/target-android try "Android ($target): library and tools" \
      cargo build --release --target "$target" --lib --bins --features fdk-aac
    CARGO_TARGET_DIR=$TARGETS/target-android try "Android ($target): the shared library" \
      cargo build --release --target "$target" -p rustyamp-capi
  done
else
  echo "      (no Android NDK at $NDK: Android not built)"
fi

# Apple: the engine's own code only. Opus and the device output need
# Apple's compiler and headers, which are not here.
for target in aarch64-apple-darwin aarch64-apple-ios; do
  CARGO_TARGET_DIR=$TARGETS/target-apple try "$target: the engine's own code compiles (no device output, no Opus)" \
    cargo check --target "$target" --lib --no-default-features
done
[ $failed -eq 0 ] && echo "all built" || echo "SOMETHING DID NOT BUILD"
exit $failed
