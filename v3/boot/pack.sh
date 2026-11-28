#!/usr/bin/env bash
# Pack the stage ELF into an ESP image (esptool elf2image stays the packer, #615): pack.sh <elf> <out.bin>.
# Bench variants (load-ram only, never for flash), each `./pack.sh --<variant> [--<variant>...] <out.bin>`:
#   --trace        every failing ROM flash read is printed
#   --low          linked at 0x4FF10000 instead of 0x4FF28ED0 (the kernel then lands on the stage's own text)
#   --no-handover  the RWDT is switched off at the jump (kernels that do not feed it yet)
#   --wdttest      feed the RWDT for 8 s, then stop: the chip must reset about 4 s later
#   --dltest       force download boot and reset at once: the ROM must stay in download mode
set -euo pipefail
cd "$(dirname "$0")"
TARGET=riscv32imac-unknown-none-elf
# BootInfo stage_build: the commit the stage is built from (8 hex digits)
export LICHEN_STAGE_BUILD=${LICHEN_STAGE_BUILD:-$(git rev-parse --short=8 HEAD 2>/dev/null || echo 0)}
feat=() tag=''
while [ $# -gt 0 ]; do
  case $1 in
    --trace|--no-handover|--wdttest|--dltest) feat+=(--features "${1#--}"); tag+=$1; shift ;;
    --low) export LICHEN_BOOT_BASE=0x4FF10000; tag+=$1; shift ;;
    *) break ;;
  esac
done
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
echo "packed $2: $(stat -c %s "$2") bytes"
