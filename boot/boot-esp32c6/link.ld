/* Lichen v3 ESP32-C6 boot stage (#735). One region, boot_core::c6::STAGE_RAM (IDF esp32c6 bootloader.memory.ld.in:
 * iram_loader_seg + dram_seg + stack overhead, 0x4086E610..0x4087C610): the loaded image, then bss and the stack.
 * The ROM refuses nothing here and keeps its own data above 0x4087C610. check.sh holds the packed image to the
 * 32 KB flash slot (boot_core::c6::STAGE_SLOT). */
OUTPUT_ARCH(riscv)
ENTRY(_start)
MEMORY {
  STAGE (rwx) : ORIGIN = 0x4086E610, LENGTH = 0xE000
}
SECTIONS {
  .text : { KEEP(*(.text.boot)) *(.text.trap) *(.text .text.*) } > STAGE
  .rodata : ALIGN(4) { *(.rodata .rodata.*) *(.srodata .srodata.*) } > STAGE
  .data : ALIGN(4) { *(.data .data.*) *(.sdata .sdata.*) . = ALIGN(4); } > STAGE
  .bss (NOLOAD) : ALIGN(16) { _sbss = .; *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON) . = ALIGN(16); _ebss = .; } > STAGE
  .stack (NOLOAD) : ALIGN(16) { _stack_bottom = .; . += 8K; _stack_top = .; } > STAGE
  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.riscv.attributes) }
  ASSERT(_stack_top <= 0x4087C610, "the stage's image, bss and stack overflow STAGE_RAM into the ROM's data")
}
