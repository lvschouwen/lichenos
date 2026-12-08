/* Lichen v3 C6 kernel (#735): one RAM region, boot_core::c6::KERNEL_WINDOW (HP SRAM below the stage). The stage
 * copies the loaded sections there and refuses any segment outside it; bss and the stack are cleared and set by
 * start.S. No flash-mapped (XIP) sections yet: they come with esp-radio's blobs and the cache setup. */
OUTPUT_ARCH(riscv)
ENTRY(_start)
MEMORY {
  RAM (rwx) : ORIGIN = 0x40800000, LENGTH = 0x6E610
}
SECTIONS {
  .text : { KEEP(*(.text.start)) *(.text.trap) *(.text .text.*) } > RAM
  .rodata : ALIGN(4) { *(.rodata .rodata.*) *(.srodata .srodata.*) } > RAM
  .data : ALIGN(4) { *(.data .data.*) *(.sdata .sdata.*) . = ALIGN(4); } > RAM
  .bss (NOLOAD) : ALIGN(16) { _sbss = .; *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON) . = ALIGN(16); _ebss = .; } > RAM
  /* 256-aligned: its lowest 256 B are the kernel stack's PMP guard (#754, lichen_c6_sched::guard::GUARD) */
  .stack (NOLOAD) : ALIGN(256) { _stack_bottom = .; . += 16K; _stack_top = .; } > RAM
  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.riscv.attributes) }
  ASSERT(_stack_top <= 0x4086E610, "the kernel overflows its window into the stage")
}
