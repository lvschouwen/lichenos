#!/bin/sh -x

gcc sdk_apps/meshcore_ui/meshcore_ui.c -o build/meshcore_ui.amd64 -I /usr/local/include/SDL3 -L/usr/local/lib -lSDL3


~/.espressif/tools/riscv32-esp-elf/esp-14.2.0_20241119/riscv32-esp-elf/bin/riscv32-esp-elf-gcc \
  -O2 -flto -fPIC -fdata-sections -ffunction-sections \
  -fno-builtin -fno-builtin-function -fno-common -fno-jump-tables \
  -fno-tree-switch-conversion -fstrict-volatile-bitfields -fvisibility=hidden \
  -g3 -mabi=ilp32f -march=rv32imafc_zicsr_zifencei \
  -nostartfiles -nostdlib -shared \
  -Wl,--strip-debug -Wl,--gc-sections -e main \
  -isystem build/sdk_staging/include \
  -o build/app_elfs/meshcore_ui.elf \
  sdk_apps/meshcore_ui/meshcore_ui.c
  
  