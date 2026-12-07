#!/usr/bin/env bash
# Pack an ESP32-C6 ELF (the C6 stage, or the v3/c6 kernel) into an ESP image with esptool elf2image (#735), host only:
# pack-c6.sh <elf> <out.bin>. Header bytes 2-3 as the known-good esp_hosted C6 bootloader and app the badge runs
# (02 30: DIO, 8 MB; elf2image writes the 80 MHz setting as 0 on the C6, IDF-6709), chip revisions 0.0..0.99 as
# theirs. check.sh asserts the bytes; the stage switches the flash itself, so the header only covers the ROM's read.
set -euo pipefail
[ $# -eq 2 ] || { echo "usage: pack-c6.sh <elf> <out.bin>" >&2; exit 2; }
ESPTOOL=${ESPTOOL:-$(ls ~/.espressif/python_env/idf6.1_py3.*_env/bin/esptool 2>/dev/null | head -1 || true)}
[ -x "${ESPTOOL:-}" ] || ESPTOOL=$(command -v esptool || true)
[ -x "${ESPTOOL:-}" ] || { echo "esptool not found: set ESPTOOL" >&2; exit 2; }
"$ESPTOOL" --chip esp32c6 elf2image --flash-mode dio --flash-freq 80m --flash-size 8MB \
  --min-rev-full 0 --max-rev-full 99 -o "$2" "$1" >/dev/null
echo "packed $2: $(stat -c %s "$2") bytes"
