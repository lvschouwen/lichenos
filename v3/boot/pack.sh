#!/usr/bin/env bash
# Pack the stage ELF into an ESP image (esptool elf2image stays the packer, #615): pack.sh <elf> <out.bin>.
# Variants, each `./pack.sh --<variant> [--<variant>...] <out.bin>`:
#   --slice        THE image for the 0x2000..0x7FFF slice: the no-handover build, padded with 0xFF to exactly 24576 B so
#                  the whole slice is written. No-handover because no kernel feeds the RWDT yet (#659 wires that); a
#                  handed-over 10 s RWDT would reset every stage-booted kernel (review-615 H3). Drop it when #659 lands.
#   --no-handover  the RWDT is switched off at the jump (kernels that do not feed it yet)
# Bench variants (load-ram only, never for the slice):
#   --trace        every failing ROM flash read is printed
#   --low          linked at 0x4FF10000 instead of 0x4FF28ED0 (the kernel then lands on the stage's own text)
#   --wdttest      feed the RWDT for 8 s, then stop: the chip must reset about 4 s later
#   --dltest       force download boot and reset at once: the ROM must stay in download mode; then a second plain
#                  reset must boot normally again (main's bench step, review-615 L1)
set -euo pipefail
cd "$(dirname "$0")"
TARGET=riscv32imac-unknown-none-elf
SLICE=24576
# BootInfo stage_build: the commit the stage is built from (8 hex digits)
export LICHEN_STAGE_BUILD=${LICHEN_STAGE_BUILD:-$(git rev-parse --short=8 HEAD 2>/dev/null || echo 0)}
feat=() tag='' pad=''
while [ $# -gt 0 ]; do
  case $1 in
    --slice) feat+=(--features no-handover); tag+=$1; pad=1; shift ;;
    --trace|--no-handover|--wdttest|--dltest) feat+=(--features "${1#--}"); tag+=$1; shift ;;
    --low) export LICHEN_BOOT_BASE=0x4FF10000; tag+=$1; shift ;;
    *) break ;;
  esac
done
if [ -n "$pad" ] && [ "$tag" != --slice ]; then echo "--slice takes no other variant" >&2; exit 2; fi
if [ -n "$tag" ]; then
  [ $# -eq 1 ] || { echo "usage: pack.sh [--variant ...] <out.bin>" >&2; exit 2; }
  cargo build --locked -q --release -p boot-esp32p4 "${feat[@]}" --target $TARGET --target-dir "target/variant$tag"
  set -- "target/variant$tag/$TARGET/release/boot-esp32p4" "$1"
fi
[ $# -eq 2 ] || { echo "usage: pack.sh <elf> <out.bin>" >&2; exit 2; }
ESPTOOL=${ESPTOOL:-$(ls ~/.espressif/python_env/idf6.1_py3.*_env/bin/esptool 2>/dev/null | head -1 || true)}
[ -x "${ESPTOOL:-}" ] || ESPTOOL=$(command -v esptool || true)
[ -x "${ESPTOOL:-}" ] || { echo "esptool not found: set ESPTOOL" >&2; exit 2; }
# Header bytes 2-3 as the stock bootloader's (review H1): DIO, 80 MHz, 16 MB = 02 4F. The ROM reads the stage with
# them on a flash boot; elf2image's defaults (00 00: QIO, 40 MHz, 1 MB) do not fit this badge. check.sh asserts them.
"$ESPTOOL" --chip esp32p4 elf2image --flash-mode dio --flash-freq 80m --flash-size 16MB \
  --min-rev-full 0 --max-rev-full 199 -o "$2" "$1" >/dev/null
size=$(stat -c %s "$2")
if [ -n "$pad" ]; then
  [ "$size" -le $SLICE ] || { echo "stage image $size B does not fit the $SLICE B slice" >&2; exit 1; }
  head -c $((SLICE - size)) /dev/zero | tr '\0' '\377' >>"$2"
fi
echo "packed $2: $(stat -c %s "$2") bytes"
