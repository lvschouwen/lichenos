/* Lichen v3 C6 kernel (#735): RAM is boot_core::c6::KERNEL_WINDOW (HP SRAM below the stage), which the stage copies
 * the RAM sections into; bss and the stack are cleared and set by start.S. Code and read-only data run from flash
 * (XIP, owner decision 2A): IROM and DROM are the two halves of the 16 MB cache window, the stage maps them through
 * the MMU (boot_core::c6xip), and esptool elf2image puts each one's data on its address's offset within a 64 KB page.
 * In RAM stay the entry and the trap vectors (start.S, before and around the cache) and `.rwtext` (k_trap and
 * k_access_fault): a latency choice, not a correctness one, since the C6 never turns the cache off at runtime
 * (v3/docs/c6-memory.md). Their non-inlined callees still run from flash.
 *
 * The radio (#735): esp-radio's blobs and esp-hal put their IRAM code (`.iram1`, `.wifi*iram`, `.phyiram`, ...) and
 * `#[ram]` functions in RAM next to `.rwtext`, the blobs' `.dram1` data with `.data`, their log strings
 * (`.rodata_wlog_*`) with the rodata in flash; esp-hal's names for these sections (esp-hal 1.2.3 ld/sections). The
 * PAC's interrupt vector `__EXTERNAL_INTERRUPTS` (`.rwtext.interrupt`) is written by esp_hal::init, so it is in RAM.
 * esp-hal's runtime (esp-riscv-rt: `_start`, its trap entry and vector table) is never kept: nothing references it
 * from `lichen_start`, so --gc-sections drops it; the symbols it names are defined at the end only so it links. */
OUTPUT_ARCH(riscv)
ENTRY(lichen_start)
MEMORY {
  RAM (rwx) : ORIGIN = 0x40800000, LENGTH = 0x6E610
  /* +0x20: the image header (24 B) and the segment header (8 B) before the first flash segment's data, as IDF's
   * irom_seg/drom_seg, so elf2image needs no padding page for it */
  IROM (rx) : ORIGIN = 0x42000020, LENGTH = 0x800000 - 0x20
  DROM (r) : ORIGIN = 0x42800020, LENGTH = 0x800000 - 0x20
}
SECTIONS {
  .text : {
    KEEP(*(.text.start)) *(.text.trap)
    *(.rwtext .rwtext.*)
    /* esp-rom-sys's patched SPI-flash ROM functions, as esp-hal's rwtext.x (none expected: the C6 never writes flash) */
    *:esp_rom_spiflash.*(.text .text.*)
    *(.wifi0iram .wifi0iram.* .wifirxiram .wifirxiram.* .wifislprxiram .wifislprxiram.* .wifislpiram .wifislpiram.*)
    *(.phyiram .phyiram.* .iram1 .iram1.* .wifiextrairam.* .coexiram.* .high_perf_code_iram* .coexsleepiram*)
    *(.wifiorslpiram* .isr_iram* .conn_iram* .sleep_iram*)
  } > RAM
  .data : ALIGN(4) {
    *(.data .data.* .data1) *(.sdata .sdata.* .sdata2 .sdata2.*) *(.dram1 .dram1.*)
    . = ALIGN(4);
  } > RAM
  .bss (NOLOAD) : ALIGN(16) {
    _sbss = .;
    *(.bss .bss.*) *(.sbss .sbss.* .sbss2 .sbss2.*) *(.scommon .dynbss .dynsbss .share.mem) *(COMMON)
    *(.noinit .noinit.* .uninit .uninit.*)
    . = ALIGN(16);
    _ebss = .;
  } > RAM
  /* 256-aligned: its lowest 256 B are the kernel stack's PMP guard (#754, lichen_c6_sched::guard::GUARD) */
  .stack (NOLOAD) : ALIGN(256) { _stack_bottom = .; . += 16K; _stack_top = .; } > RAM
  /* .adv_fast_execute_code_iram1.*: the Bluetooth controller's fast advertising (#873, test build only), one section per
   * function. In flash as with esp-hal's scripts: nothing here advertises. */
  .flash.text : { _flash_text_start = .; *(.text .text.*) *(.adv_fast_execute_code_iram1.*) _flash_text_end = .; } > IROM
  .flash.rodata : ALIGN(4) {
    _flash_rodata_start = .;
    *(.rodata .rodata.*) *(.srodata .srodata.*) *(.rodata_wlog_*.*)
    _flash_rodata_end = .;
  } > DROM
  /* the stage loads RAM and XIP segments only; RTC fast memory holds the crash-loop record, nothing of this image */
  .rtc_fast (NOLOAD) : { _rtc_fast_start = .; *(.rtc_fast.*) _rtc_fast_end = .; } > RAM
  ASSERT(_rtc_fast_end == _rtc_fast_start, "something placed code or data in RTC fast memory")
  /* esp-riscv-rt's entry (.init) and trap entry and vectors (.trap): the kernel's own are start.S's */
  /DISCARD/ : {
    *(.eh_frame*) *(.comment) *(.riscv.attributes) *(.espressif.metadata) *(.flash.appdesc*)
    *(.init .init.*) *(.trap .trap.*)
  }
  ASSERT(_stack_top <= 0x4086E610, "the kernel overflows its window into the stage")
}
