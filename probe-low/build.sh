#!/usr/bin/env bash
# Build the #740 low-range probe ELF; load-ram converts an ELF itself (elf2image, host-only).
#   ./probe-low/build.sh [load|arm|verify]   -> target/lichen/probe-low/probe-low-<mode>.elf
# load (default) needs a load-ram gate that admits 0x4FF00000..0x4FF10000 (#740); arm and verify pass the old gate.
set -euo pipefail
cd "$(dirname "$0")/.."
TARGET=riscv32imac-unknown-none-elf
OUT=target/lichen/probe-low
mode=${1:-load}
mkdir -p "$OUT"
LICHEN_PROBE_LOW_MODE=$mode cargo build --locked -q --release -p lichen-probe-low --target $TARGET \
    --target-dir "target/probe-low-$mode"
cp "target/probe-low-$mode/$TARGET/release/lichen-probe-low" "$OUT/probe-low-$mode.elf"
echo "probe-low ($mode): $OUT/probe-low-$mode.elf"
