#!/bin/sh
# Builds the shared library (capi) for Linux so that it loads on systems
# older than the one it is built on: against glibc 2.31, with zig as the
# linker. Needs zig and cargo-zigbuild. Run in the build container.
#
#   tools/build-portable.sh            -> target-portable/<target>/release/librustyamp.so
set -e
cd "$(dirname "$0")/.."
# Where the build output goes.
TARGETS=${RUSTYAMP_TARGETS:-.}
TARGET="${1:-x86_64-unknown-linux-gnu}"
CARGO_TARGET_DIR=$TARGETS/target-portable cargo zigbuild --release -p rustyamp-capi --target "$TARGET.2.31"
OUT="$TARGETS/target-portable/$TARGET/release/librustyamp.so"
echo "$OUT: needs $(objdump -T "$OUT" | grep -oE 'GLIBC_2\.[0-9]+' | sort -t. -k2 -n -u | tail -1) or newer"
