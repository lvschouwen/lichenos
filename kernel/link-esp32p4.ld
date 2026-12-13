/* v3 kernel image for the ESP32-P4, RAM only: loaded by the v3 boot stage from a kernel slot, or by the ROM download mode
 * (esptool load-ram); no segment outside L2MEM. The map (#662) is the __map_* symbols below: platform/esp32p4/src/mem.rs
 * has the same numbers, v3/tools/check_image.py reads these symbols from the ELF and compares them with its own table,
 * and docs/v3-memory-map.md names the assert behind each row.
 *  - LOAD   0x4FF01000 up to 0x4FF3ABD0 (#740; the end is #658's, IDF's bound below the ROM stack): what gets copied
 *           in. It covers the window the ROM loads the boot stage into; the stage stages the kernel at NOLOAD_BASE and
 *           its trampoline (in the handoff page at 0x4FF00000, below) copies it here (#615). That download mode
 *           leaves 0x4FF00000..0x4FF10000 alone is what the #740 probe-low image checks on the badge; esptool's own
 *           rev1 stub keeps its text at 0x4FF10000.
 *  - NOLOAD from 0x4FF40000 up to the L2 cache carve (0x4FF80000 for the 256 KB reset-state cache; the kernel reads
 *           the real size at boot and CHECKs it): the kernel's bss and stacks. Only a check image (build.rs defines
 *           __lichen_check for it) has the fixed L2MEM app slots, from 0x4FF60000, and ends bss and stacks below them.
 *           Every other image's apps run in PSRAM (#662b, #659) and its bss and stacks may run into that range (#852).
 *           Zeroed by the kernel itself, untouched while loading.
 * .text.trap stays in the script so #612 does not have to edit it. */
OUTPUT_ARCH(riscv)
ENTRY(_start)
/* The L2MEM regions in address order (absolute symbols, no image bytes). */
__map_l2mem = 0x4FF00000;     /* the base of L2MEM; nothing is free below the handoff page since #740 */
__map_handoff = 0x4FF00000;   /* the stage's handoff page, BootInfo at 0x4FF00C00 */
__map_load = 0x4FF01000;      /* loaded kernel */
__map_rom = 0x4FF3ABD0;       /* ROM data and stack, never written */
__map_ram_intact = 0x4FF38FC0; /* the highest end of a RAM-downloaded image the ROM leaves intact (#792, #800): the ROM zeroes the
                                  16 bytes 0x4FF38FC0..0x4FF38FD0 after the download (padded-image bisect, docs/v3-memory-map.md),
                                  so load-ram images end at or below it; flashed (stage-copied) images are bound by __map_rom.
                                  The one source of the bound: check_image.py and v3_load_ram_check.py read it, bench/src/image.rs
                                  mirrors it (tools/test_check_image.py pins the copy). */
__map_noload = 0x4FF40000;    /* kernel bss and stacks */
__map_slots = 0x4FF60000;     /* fixed L2MEM app slots (U data page at 0x4FF70000) */
__map_l2cache = 0x4FF80000;   /* L2 cache carve */
__map_l2mem_end = 0x4FFC0000;
/* #793: KCOLD, the kernel's cold code in PSRAM (cached alias of palloc::KCOLD, 0x240000..0x280000, one 256 KB NAPOT region). It is
   not part of the loaded image: build.sh dumps `.text.kcold` into a blob that the kernel copies from the booted slot's flash,
   verifies and locks R+X (kcore::kcold); an image with a non-empty `.text.kcold` that is not so built fails
   tools/check_image.py. Empty today: nothing is placed here until a tenant moves in. */
__kcold_base = 0x48240000;
__kcold_limit = 0x48280000;
MEMORY {
  LOAD   (rwx) : ORIGIN = 0x4FF01000, LENGTH = 0x39BD0
  NOLOAD (rw)  : ORIGIN = 0x4FF40000, LENGTH = 0x40000
  KCOLD  (rx)  : ORIGIN = 0x48240000, LENGTH = 0x40000
}
SECTIONS {
  /* Cold kernel code (#793): placed at its PSRAM address, never loaded as part of the image. Entry points first (they are
     the call table's targets, kcold::Table), then everything else a cold function has in `.kcold.text.*`. This statement comes before `.text` so that the
     cold globs below, when kernel/build.rs adds them (slot-boot images with the block service, #630), take their `.text.*`
     input sections before `.text` can. The `.kcold.*` names do not start with `.text.`, so they never clashed. */
  .text.kcold : ALIGN(4) { _kcold_start = .; KEEP(*(.kcold.entry .kcold.entry.*)) *(.kcold.text .kcold.text.*) . = ALIGN(4); _kcold_end = .; } > KCOLD
  /* .text.ram: code that must stay in internal RAM even if the rest later moves (cache maintenance, platform psram/map.rs); it
     goes right after the entry code so .text.boot keeps ORIGIN(LOAD), and its range is marked for tools/check_image.py */
  .text : { _load_start = .; KEEP(*(.text.boot)) _ram_text_start = .; *(.text.ram .text.ram.*) _ram_text_end = .; *(.text.trap) *(.text .text.*) } > LOAD
  /* The U stub page exists in check images only; in the others the section is empty, and an empty section's ALIGN(4096) still moved the
     location counter to the next page, padding every image whose text ended just past a page boundary by up to 4 KB (#793). */
  .utext : ALIGN(DEFINED(__lichen_check) ? 4096 : 4) { _utext = .; KEEP(*(.utext)) . = ALIGN(DEFINED(__lichen_check) ? 4096 : 1); _eutext = .; } > LOAD
  .rodata : ALIGN(4) { *(.rodata .rodata.*) *(.srodata .srodata.*) } > LOAD
  /* #793: the cold-code descriptor (48 bytes, all zero in the link; build.sh patches it into the ELF before the image is made). Only
     slot-boot images with the `kcold` feature have the input section; in the others this output section is empty. */
  .lichen.kcold : ALIGN(4) { KEEP(*(.lichen.kcold)) } > LOAD
  .data : ALIGN(4) { *(.data .data.*) *(.sdata .sdata.*) . = ALIGN(4); _load_end = .; } > LOAD
  .bss (NOLOAD) : ALIGN(4) { _noload_start = .; _sbss = .; *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON) . = ALIGN(4); _ebss = .; } > NOLOAD
  .stack (NOLOAD) : ALIGN(16) { . += 16K; _stack_top = .; . += 4K; _trap_stack_top = .; . += 2K; _fault_stack_top = .; } > NOLOAD
  /* Core 1 (#612 checkpoint 3): its own kernel, trap and fault stacks; _start1 and nested_trap pick them by mhartid. */
  .stack1 (NOLOAD) : ALIGN(16) { . += 8K; _stack1_top = .; . += 4K; _trap_stack1_top = .; . += 2K; _fault_stack1_top = .; _noload_end = .; } > NOLOAD
  /* U data page for the stubs (#612): the first data slot of the plan (0x4FF70000), 4 KB of it, check images only: in
     prod the section is empty (#662b). An empty section at a fixed address inside prod's stacks or bss is harmless
     (#852); tools/check_image.py --prod allows only the kernel's own NOLOAD sections there. */
  .udata 0x4FF70000 (NOLOAD) : { _udata = .; . += DEFINED(__lichen_check) ? 4K : 0; _eudata = .; } > NOLOAD
  /* The task vector's kernel-fault stack (trap.S task_kernel_trap): nested_trap's, which cannot run once the harness
     owns the hart (the bring-up vector is no longer installed then). */
  PROVIDE(_kfault_stack_top = _fault_stack_top);
  PROVIDE(_kfault_stack1_top = _fault_stack1_top);
  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.riscv.attributes) }
  /* #662: the regions tile L2MEM in order, and the MEMORY lines are exactly two of them. */
  ASSERT(__map_l2mem == __map_handoff && __map_handoff + 0x1000 == __map_load && __map_load < __map_rom && __map_rom < __map_noload
         && __map_noload < __map_slots && __map_slots < __map_l2cache && __map_l2cache < __map_l2mem_end,
         "the L2MEM regions must be in address order (#662)")
  ASSERT(ORIGIN(LOAD) == __map_load && ORIGIN(LOAD) + LENGTH(LOAD) == __map_rom, "LOAD must be the load region (#662)")
  ASSERT(ORIGIN(NOLOAD) == __map_noload && ORIGIN(NOLOAD) + LENGTH(NOLOAD) == __map_l2cache,
         "NOLOAD must run from the kernel NOLOAD region to the L2 cache carve (#662)")
  /* The stage stages the whole load region at __map_noload (boot-esp32p4 hw.rs STAGING), over NOLOAD and the slots:
     the copy must stay below the cache carve (0x4FF79BD0 since #740). */
  ASSERT(__map_noload + (__map_rom - __map_load) <= __map_l2cache, "the boot staging copy runs into the L2 cache (#662)")
  /* Each output range inside its region. */
  ASSERT(_load_start == __map_load && _load_end <= __map_rom, "loaded image runs into the ROM stack area (#658)")
  /* #740: the stage tells a kernel from before the move by every segment lying at or above 0x4FF10000 (boot-core
     handoff.rs Layout::legacy); this kernel's first segment must start below that, or it would get the old BootInfo. */
  ASSERT(_load_start < 0x4FF10000, "the kernel must start below the pre-#740 window (#740)")
  ASSERT(_ram_text_start >= _load_start && _ram_text_end <= _load_end, ".text.ram must be in the loaded image (#662)")
  ASSERT(_noload_start == __map_noload, "NOLOAD must start at the kernel NOLOAD region (#662)")
  /* #852: only a check image has app slots. Its bss and stacks stay below them; any other image links nothing into them
     (the .udata ASSERT below), so its bss and stacks may run on to the L2 cache carve. */
  ASSERT(DEFINED(__lichen_check) ? _noload_end <= __map_slots : _noload_end <= __map_l2cache,
         "kernel bss and stacks: below the app slots (0x4FF60000) in a check image, below the L2 cache carve (0x4FF80000) else")
  ASSERT(_udata >= __map_slots && _eudata <= __map_l2cache, "the U data page must be in the slots region (#662)")
  ASSERT(_udata == 0x4FF70000, "the U data page must be the first data slot (SLOT_DATA in kcore/src/slots.rs)")
  ASSERT(DEFINED(__lichen_check) || _eudata == _udata, "prod must link nothing into the L2MEM app slots (#662b)")
  ASSERT(ORIGIN(KCOLD) == __kcold_base && ORIGIN(KCOLD) + LENGTH(KCOLD) == __kcold_limit, "KCOLD must be palloc::KCOLD on the cached alias (#793)")
  ASSERT(_kcold_end - _kcold_start <= LENGTH(KCOLD), "cold code runs past KCOLD (#793)")
  ASSERT(_eutext == _utext || (_utext % 4096 == 0 && _eutext - _utext == 4096), "a U stub page must start on a page boundary (the empty-section alignment is dropped outside check images, #793)")
  ASSERT(_eutext - _utext == 4096 || _eutext == _utext, "the U stub page must be one 4 KB NAPOT page, or absent (prod, #659)")
}
