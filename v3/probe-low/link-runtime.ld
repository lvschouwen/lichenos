/* #740 step 1: the low-range probe, loaded by the P4 ROM download mode (load-ram), never written to flash.
 * Runtime modes (arm, verify): nothing is loaded below 0x4FF10000, so the image passes the pre-#740 load-ram gate;
 * the probe writes (arm) or reads (verify) 0x4FF00000..0x4FF10000 itself. */
OUTPUT_ARCH(riscv)
ENTRY(_start)
MEMORY {
  LOAD   (rwx) : ORIGIN = 0x4FF10000, LENGTH = 0x8000
  NOLOAD (rw)  : ORIGIN = 0x4FF40000, LENGTH = 0x8000
}
SECTIONS {
  .text : { KEEP(*(.text.boot)) *(.text.trap) *(.text .text.*) } > LOAD
  .rodata : ALIGN(4) { *(.rodata .rodata.*) *(.srodata .srodata.*) } > LOAD
  .data : ALIGN(4) { *(.data .data.*) *(.sdata .sdata.*) . = ALIGN(4); _load_end = .; } > LOAD
  .bss (NOLOAD) : ALIGN(4) { _sbss = .; *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON) . = ALIGN(4); _ebss = .; } > NOLOAD
  .stack (NOLOAD) : ALIGN(16) { . += 8K; _stack_top = .; . += 2K; _trap_stack_top = .; } > NOLOAD
  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.riscv.attributes) }
}
