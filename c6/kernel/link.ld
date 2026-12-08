/* Lichen v3 C6 kernel (#735): RAM is boot_core::c6::KERNEL_WINDOW (HP SRAM below the stage), which the stage copies
 * the RAM sections into; bss and the stack are cleared and set by start.S. Code and read-only data run from flash
 * (XIP, owner decision 2A): IROM and DROM are the two halves of the 16 MB cache window, the stage maps them through
 * the MMU (boot_core::c6xip), and esptool elf2image puts each one's data on its address's offset within a 64 KB page.
 * In RAM stay the entry and the trap vectors (start.S, before and around the cache) and `.rwtext` (k_trap and
 * k_access_fault): a latency choice, not a correctness one, since the C6 never turns the cache off at runtime
 * (v3/docs/c6-memory.md). Their non-inlined callees still run from flash. */
OUTPUT_ARCH(riscv)
ENTRY(_start)
MEMORY {
  RAM (rwx) : ORIGIN = 0x40800000, LENGTH = 0x6E610
  /* +0x20: the image header (24 B) and the segment header (8 B) before the first flash segment's data, as IDF's
   * irom_seg/drom_seg, so elf2image needs no padding page for it */
  IROM (rx) : ORIGIN = 0x42000020, LENGTH = 0x800000 - 0x20
  DROM (r) : ORIGIN = 0x42800020, LENGTH = 0x800000 - 0x20
}
SECTIONS {
  .text : { KEEP(*(.text.start)) *(.text.trap) *(.rwtext .rwtext.*) } > RAM
  .data : ALIGN(4) { *(.data .data.*) *(.sdata .sdata.*) . = ALIGN(4); } > RAM
  .bss (NOLOAD) : ALIGN(16) { _sbss = .; *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON) . = ALIGN(16); _ebss = .; } > RAM
  /* 256-aligned: its lowest 256 B are the kernel stack's PMP guard (#754, lichen_c6_sched::guard::GUARD) */
  .stack (NOLOAD) : ALIGN(256) { _stack_bottom = .; . += 16K; _stack_top = .; } > RAM
  .flash.text : { _flash_text_start = .; *(.text .text.*) _flash_text_end = .; } > IROM
  .flash.rodata : ALIGN(4) { _flash_rodata_start = .; *(.rodata .rodata.*) *(.srodata .srodata.*) _flash_rodata_end = .; } > DROM
  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.riscv.attributes) }
  ASSERT(_stack_top <= 0x4086E610, "the kernel overflows its window into the stage")
}
