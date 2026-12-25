# Builds the engine for 64-bit ARM and runs the stretcher tests (NEON kernels) and the
# decoder tests (with libopus cross-built) under emulation.
# Needs the aarch64 Rust target, aarch64-linux-gnu-gcc and qemu-aarch64 (all in the dev container).
cd "$(dirname "$0")/.."
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu"
for feat in "" "fast-stretch"; do
  echo "== aarch64 ${feat:-double precision}"
  CARGO_TARGET_DIR=target-arm cargo test --release --target aarch64-unknown-linux-gnu --lib --no-default-features --features "$feat" -- render 2>&1 | grep -E '^error|test result|FAILED|panicked|could not|linker' -A8 | head -30
  CARGO_TARGET_DIR=target-arm cargo test --release --target aarch64-unknown-linux-gnu --lib --no-default-features --features "$feat" -- --ignored stretcher_speed --nocapture 2>&1 | grep -E '^stretcher kernels'
done
echo "== aarch64 decoding"
CARGO_TARGET_DIR=target-arm cargo test --release --target aarch64-unknown-linux-gnu --lib --no-default-features --features opus -- decode 2>&1 | grep -E '^error|test result|FAILED|panicked|could not|linker' -A8 | head -30
