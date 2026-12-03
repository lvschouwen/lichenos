# v3 memory map (ESP32-P4)

Today's layout (#662a). The source of truth is `v3/kernel/link-esp32p4.ld` (the `__map_*` symbols), with the same
numbers in `v3/platform/esp32p4/src/mem.rs` and the `MAP` table of `v3/tools/check_image.py`. Every row names what
enforces it:

- **ld:** a link-time `ASSERT` in the script.
- **mem.rs:** a `const` assert in the platform crate, or in `kernel/src/bringup_map.rs`. Both cost no image bytes.
- **check_image:** `check_image.py <elf> <bin>` on every esp32p4 image in the gate.
- **row:** a CHECK row of the check images. `map.table` runs in both check-a and check-b, right after the PMA is
  programmed in their shared preamble. `map.nc-store` runs in check-a, after the PSRAM rows.
- **host:** a host test.

**Profiles (#662b).** Prod runs its apps in PSRAM (#659), so prod links nothing into the L2MEM app slots: the 128 KB at
0x4FF60000 stay free (internal RAM freed, nothing placed there yet). The check images keep the slots for their
fixed-slot rows. The link script keys on `__lichen_check`, which `kernel/build.rs` defines for `check` builds only.

## L2MEM (0x4FF00000-0x4FFC0000, 768 KB)

| range | use | enforced by |
|---|---|---|
| 0x4FF00000-0x4FF0F000 | free: nothing linked | ld (region order), check_image (no section outside its region) |
| 0x4FF0F000-0x4FF10000 | stage handoff page: trampoline, its stack, BootInfo at 0x4FF0FC00 | mem.rs (BootInfo inside the page), check_image |
| 0x4FF10000-0x4FF3ABD0 | kernel LOAD: `.text` (`.text.boot`, then `.text.ram`), `.utext`, `.rodata`, `.data` | ld (`ORIGIN`/`LENGTH`, `_load_end`, `.text.ram` inside), check_image (sections, segments, bin), row `map.table` |
| 0x4FF3ABD0-0x4FF40000 | ROM data and stack (rev < 3), never written | ld, check_image |
| 0x4FF40000-0x4FF60000 | kernel NOLOAD: `.bss`, both harts' kernel, trap and fault stacks | ld (`_noload_start`, `_noload_end`), check_image, row `map.table` |
| 0x4FF60000-0x4FF80000 | **check images:** fixed L2MEM app slots, 2 × 32 KB text and data (`kcore::slots`), with the `.udata` U page at 0x4FF70000. **prod:** free, nothing linked | ld (`_udata`; prod: `_eudata == _udata`), mem.rs (`slots` constants), check_image (check: only `.udata` here; prod: `--prod`, no section in the range), host (`ProdProfileTests`), row `map.table` |
| 0x4FF40000-0x4FF6ABD0 (boot only) | the stage's staging copy of the kernel (`STAGING` in boot-esp32p4 `hw.rs`), over NOLOAD and the slots; the kernel zeroes or overwrites it | ld (staging below the cache carve), host (`test_check_image`: the stage's `HANDOFF`, `WINDOW`, `ROM_RESERVED`, `STAGING` literals) |
| 0x4FF80000-0x4FFC0000 | L2 cache (256 KB at reset) | ld (`NOLOAD` ends here), check_image, row `l2.fit` (live cache size) |

**DMA (today):** the kernel hands an engine only buffers inside its image through `_noload_end`, minus the U stub
page. It refuses the slots, the stub page and the PSRAM cached window: these are what a process can be granted
(`kernel/src/dma.rs`, platform `dma.rs`). This is enforced by host tests (platform `dma`) and row `dma.policy`. No kernel
driver uses DMA yet. The free range below the handoff page is not a DMA pool yet.

**DMA, the one PSRAM exception (#684):** the display framebuffer. `buf` still refuses it (row `dma.policy`); only
`DmaMap::display`, given the once-per-boot core-0 `DisplayFb` capability (`kernel/src/dma.rs::scanout`), returns it, as a
`ScanoutBuf` the descriptor helpers do not take. It is checked against the exact process-grantable ranges (stub page,
slots, both arenas). No hardware fence backs it: DMA_PMS is not a fence on rev v1.0 (APM-560/885) and stays as the ROM
left it; HP_PERI_PMS gates CPU register access only. The fence is software: only core-0 kernel code programs the
scan-out engine (U has no MMIO: PMP, plus the UM bits of DW-GDMA and DSI; the DSI/CSI bridge FIFOs at 0x50104000 have
no UM bit, rows `u.deny.*brg-*`), and its source address comes from `ScanoutBuf`. The CPU draws through the cached
alias and calls `dma::fb_writeback` (L1D+L2 write-back) before the DMA may show the pixels; a timeout there is
display-local and leaves palloc's sync flag alone. A master's refused access latches the ICM SYS addrhole record
(raw master id and bits 8/9, printed in every fault dump; which id is the DW-GDMA and what bit 8 means is bench-owed).

All rows also rely on two more checks:

- ld and mem.rs: the regions tile L2MEM in order.
- check_image: no two allocated sections overlap.

## PSRAM (32 MB chip, physical offsets)

| offset | use | enforced by |
|---|---|---|
| 0x000000-0x400000 | exec arena (`palloc::EXEC_ARENA`) | host (palloc) |
| 0x400000-0x540000 | kernel PSRAM (`palloc::KERNEL_PSRAM`): no arena may overlap it (`Palloc::configure`) and no U region may touch it in either alias (`u_region_ok`, #684) | host (palloc: `configure_refuses_bad_arenas`, `kernel_psram_and_the_framebuffer_are_never_a_u_region`, the `u_regions_never_reach_the_uncached_alias` proptest, the P4 sequence proptest's invariants) |
| 0x400000-0x410000 | guard page: kernel PSRAM, unused, between the exec arena's top and the framebuffer | mem.rs (`palloc::DISPLAY_FB` asserts) |
| 0x410000-0x510000 | **display framebuffer** (`palloc::DISPLAY_FB`, platform `mem::PSRAM_DISPLAY_FB`, #684): 16 whole 64 KB pages, 720x720 RGB565 = 1,036,800 B used; scan-out DMA source | mem.rs (fits, page-aligned, in kernel PSRAM, outside both arenas, below the hole, kcore = platform, `bringup_map.rs`), host (platform `dma`), rows `dma.policy`, `u.deny.fb-*` |
| 0x510000-0x540000 | kernel PSRAM, free; the `map.nc-store` row's scratch word is at 0x530000 (moved from 0x500000 by #684) | mem.rs (`bringup_map.rs`: outside both arenas and the framebuffer, below the hole) |
| 0x540000-0x5C0000 | hole (#620), MMU pages unmapped | mem.rs (`kernel/src/psram.rs`: palloc's hole = `map::EXCLUDED_*`), host (`psram::map`, palloc) |
| 0x5C0000-0x2000000 | data arena (`palloc::DATA_ARENA`) | mem.rs (`psram.rs`: `PSRAM_BYTES` = `MAPPED_BYTES`), host (palloc) |

## Aliases and PMA

| window | path | M | U | enforced by |
|---|---|---|---|---|
| 0x48000000 + 64 MB | PSRAM cached: the only CPU write path | RWX, cacheable (PMA 2) | tagged grants only (#664) | host (pma, palloc), row `map.table` |
| 0x88000000 + 64 MB | PSRAM uncached | R only, non-cacheable (PMA 6): a store traps | never | host (`alias_rule_ok`), rows `map.table` and `map.nc-store` |
| 0x4FF00000 + 1 MB | L2MEM cached | RWX, cacheable (PMA 0) | PMP views only | host |
| 0x8FF00000 + 768 KB | L2MEM uncached | reads only by rule (mailbox evidence), no PMA entry | PMP and APM deny | rows `u.deny.uncached`, APM |
| 0x40000000 + 64 MB | flash: not mapped at runtime (no XIP) | RWX (PMA 1), nothing mapped | never | — |

The alias rule is that every physical range has at most one path M can write it through. PSRAM keeps it in hardware:
`pma::alias_rule_ok` holds for the live table (row `map.table`), and a deliberate store through the uncached alias
traps (row `map.nc-store`). For L2MEM it is a code rule only.

## Per-hart PMA and L2 maintenance

- **One table for both harts.** The PMA is per hart. Core 1 programs `pma::core1_entries()` itself (W2-A), which is
  core 0's table. A host test checks that both give the same attributes at every 64 KB.
- **No L2 maintenance for the table.** The table changes no cacheability inside the windows the L2 cache serves, so
  programming it on either hart needs none (`pma::l2_sync_needed`, host). Core 1 can program it while core 0 already
  has PSRAM live.
- **The boot invalidate.** The L2 tags are undefined after a download-mode boot. `psram::up` invalidates all of L2
  before the first PSRAM map. That map comes after core 0's PMA is programmed in prod (`prod/boot.rs`: `pma()`,
  then `psram::up()`) and in check-a (the shared preamble, then the PSRAM rows). check-b does not bring PSRAM up.
- **Remaps.** A remap writes back and invalidates the old pages, then invalidates the new ones (`psram::map::map_pages`).
