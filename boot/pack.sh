#!/usr/bin/env bash
# Pack the stage ELF into an ESP image (esptool elf2image stays the packer, #615): pack.sh <elf> <out.bin>.
# Variants, each `./pack.sh --<variant> [--<variant>...] <out.bin>`:
# The default build (no variant, and --slice) is the cutover build (#681): handover (a 10 s RWDT at the jump; the
# kernel feeds it since #659 phase 2) and download-on-fail (no bootable slot: ROM download mode, review-615b C1).
#   --slice        THE image for the 0x2000..0x7FFF slice: the default build, padded with 0xFF to exactly 24576 B so
#                  the whole slice is written
#   --no-handover  the RWDT is switched off at the jump (a kernel that does not feed it: a RAM run of an old kernel)
#   --park-on-fail no bootable slot: park with the RWDT off instead of ROM download mode
# Bench variants (load-ram only, never for the slice):
#   --trace        every failing ROM flash read is printed
#   --low          linked at 0x4FF10000 instead of 0x4FF28ED0 (the kernel then lands on the stage's own text)
#   --wdttest      write the LP_STORE13 marker, feed the RWDT for 8 s, then stop: the chip must reset about 4 s later
#                  and the flashed stage must print the marker line (review-615b B1)
#   --verbose      the diagnostic build (#784): the PMP/PMA, watchdog, entry, layout, BootInfo and partition prints and
#                  the step: lines; load-ram only, check.sh keeps it out of the slice
#   --dltest       force download boot and reset at once: the ROM must stay in download mode; then a second plain
#                  reset must boot normally again (main's bench step, review-615 L1)
set -euo pipefail
cd "$(dirname "$0")"
TARGET=riscv32imac-unknown-none-elf
SLICE=24576
# BootInfo stage_build: the commit the stage is built from (8 hex digits)
export LICHEN_STAGE_BUILD=${LICHEN_STAGE_BUILD:-$(git rev-parse --short=8 HEAD 2>/dev/null || echo 0)}
feat=() tag='' pad='' handover=1 dlfail=1
while [ $# -gt 0 ]; do
  case $1 in
    --slice) tag+=$1; pad=1; shift ;;
    --no-handover) handover=''; tag+=$1; shift ;;
    --park-on-fail) dlfail=''; tag+=$1; shift ;;
    --trace|--wdttest|--dltest|--verbose) feat+=(--features "${1#--}"); tag+=$1; shift ;;
    --low) export LICHEN_BOOT_BASE=0x4FF10000; tag+=$1; shift ;;
    *) break ;;
  esac
done
if [ -n "$pad" ] && [ "$tag" != --slice ]; then echo "--slice takes no other variant" >&2; exit 2; fi
if [ -z "$handover" ] || [ -z "$dlfail" ]; then
  feat+=(--no-default-features)
  [ -z "$handover" ] || feat+=(--features handover)
  [ -z "$dlfail" ] || feat+=(--features download-on-fail)
fi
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
