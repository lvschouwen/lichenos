/* #740 step 1: the low-range probe, loaded by the P4 ROM download mode (load-ram), never written to flash.
 * LOW (0x4FF00000..0x4FF10000, the 64 KB #740 adds to the kernel's window, the handoff page included) holds only the
 * pattern the ROM loads; the code sits at 0x4FF10000 as every load-ram probe does, so a ROM that scribbles on LOW
 * still leaves a probe that can say so. The stack sits in NOLOAD memory the ROM does not touch while loading. */
OUTPUT_ARCH(riscv)
ENTRY(_start)
MEMORY {
  LOW    (rw)  : ORIGIN = 0x4FF00000, LENGTH = 0x10000
  LOAD   (rwx) : ORIGIN = 0x4FF10000, LENGTH = 0x8000
  NOLOAD (rw)  : ORIGIN = 0x4FF40000, LENGTH = 0x8000
}
SECTIONS {
  .lowpat : { _low_start = .; KEEP(*(.lowpat)) _low_end = .; } > LOW
  .text : { KEEP(*(.text.boot)) *(.text.trap) *(.text .text.*) } > LOAD
  .rodata : ALIGN(4) { *(.rodata .rodata.*) *(.srodata .srodata.*) } > LOAD
  .data : ALIGN(4) { *(.data .data.*) *(.sdata .sdata.*) . = ALIGN(4); _load_end = .; } > LOAD
  .bss (NOLOAD) : ALIGN(4) { _sbss = .; *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON) . = ALIGN(4); _ebss = .; } > NOLOAD
  .stack (NOLOAD) : ALIGN(16) { . += 8K; _stack_top = .; . += 2K; _trap_stack_top = .; } > NOLOAD
  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.riscv.attributes) }
  ASSERT(_low_start == 0x4FF00000 && _low_end == 0x4FF10000, "the pattern must cover all of 0x4FF00000..0x4FF10000")
}
