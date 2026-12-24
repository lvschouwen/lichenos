# v3 memory map (ESP32-P4)

The layout as built (#662a, #662b, #740). The source of truth is `v3/kernel/link-esp32p4.ld` (the `__map_*` symbols), with the same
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

## Flash (16 MB, layout id 3, #734)

The source of truth is `boot/boot-core/src/layout.rs`; the stage, the kernel and `lichen-bench` take their numbers
from it. A badge with an older table needs stage, table and both kernels written together (no migration).

| offset | size | content |
|---|---|---|
| 0x000000 | 64 KiB | boot area: stage 0x2000, partition table 0x8000, `bootstate` 0x9000, `rsvboot` 0xB000 |
| 0x010000 | 6 MiB | `kernel_a` |
| 0x610000 | 6 MiB | `kernel_b` |
| 0xC10000 | 256 KiB | `sysdata` (docs/sysdata.md) |
| 0xC50000 | 512 KiB | `crash` |
| 0xCD0000 | 512 KiB | `c6rec`: C6 stage and radio-less C6 kernel, for recovery without SD |
| 0xD50000 | 2752 KiB | reserved, in no partition |

Assets, bulk data, app packages and update staging live on the SD card.

Inside a kernel slot (offsets from the slot's start; `layout::SLOT_*`, `kcore::kcold::SLOT_OFFSET`,
`kcore::sysimg::BUNDLE_OFFSET`, `tools/sysbundle.py`, `tools/kcold_pack.py`, `bench/src/bundle.rs`):

| offset | size | content |
|---|---|---|
| 0x000000 | up to 256 KiB | the kernel's ESP image (what the stage verifies and copies) |
| 0x040000 | up to 256 KiB + 256 B | the KCOLD blob, vouched for by the image's descriptor |
| 0x090000 | 3520 KiB | the system bundle (services and core apps); in `c6-dev` the C6 bundle |
| 0x400000 | 2 MiB | the tail: the C6 bundle of this slot's kernel (`layout::SLOT_C6_OFFSET`, #984) |

The blob sits below the bundle so that a slot image is no longer than its content (about 1.5 MB for prod) while the
bundle can grow to the tail. The first installation writes the tail of slot a (`tools/release.py`, which refuses a slot
image that reaches it), an update the tail of the slot it fills (#989; a kernel that reaches it goes in without a copy).

## L2MEM (0x4FF00000-0x4FFC0000, 768 KB)

| range | use | enforced by |
|---|---|---|
| 0x4FF00000-0x4FF01000 | stage handoff page: trampoline, its stack, BootInfo at 0x4FF00C00 (#740) | ld (region order), mem.rs (BootInfo inside the page), check_image (no section outside its region) |
| 0x4FF01000-0x4FF3ABD0 | kernel LOAD, 236,496 B (#740): `.text` (`.text.boot`, then `.text.ram`, the trap vectors `.text.trap`, the rest), `.utext`, `.rodata`, `.data` | ld (`ORIGIN`/`LENGTH`, `_load_end`, `.text.ram` inside), check_image (sections, segments, bin), row `map.table` |
| 0x4FF0F000-0x4FF10000 (boot only, pre-#740 kernels) | inside LOAD: the old handoff page. The stage still uses it for a kernel linked at 0x4FF10000 (every segment at or above 0x4FF10000), with the BootInfo at 0x4FF0FC00 and only 0x4FF10000-0x4FF3ABD0 copied, so a rollback across #740 keeps its trial and watchdog handover | host (boot-core `handoff`, `boot`: the plan per contract, the jump on an L2MEM model, an old stage refusing a new kernel), ld (`_load_start` below 0x4FF10000) |
| 0x4FF3ABD0-0x4FF40000 | ROM data and stack (rev < 3), never written | ld, check_image |
| 0x4FF40000-0x4FF60000 | kernel NOLOAD: `.bss`, both harts' kernel, trap and fault stacks (every other image than a check image may run past it, to 0x4FF80000: #852) | ld (`_noload_start`, `_noload_end`), check_image, row `map.table` |
| 0x4FF60000-0x4FF80000 | **check images:** fixed L2MEM app slots, 2 x 32 KB text and data (`kcore::slots`), with the `.udata` U page at 0x4FF70000; NOLOAD ends at 0x4FF60000. **prod and the other images (#852):** no app slot is linked, no PMP view or loader names the range, and the kernel's `.bss` and stacks may run into it (nothing loaded ever does); the DMA map names no slot span there | ld (`ASSERT` per kind of image; `_udata`; prod: `_eudata == _udata`), `dma.rs` (`slots_span`), check_image (per kind: check keeps `_noload_end <= 0x4FF60000`, `--prod` allows only `.bss`/`.stack`/`.stack1` there), mem.rs (`slots` constants), host (`ProdProfileTests`), row `map.table` |
| 0x4FF40000-0x4FF79BD0 (boot only) | the stage's staging copy of the kernel (`STAGING` in boot-esp32p4 `hw.rs`), over NOLOAD and the slots (the check images' U data page at 0x4FF70000 included, #740); the kernel zeroes or overwrites it | ld, mem.rs and hw.rs (staging below the cache carve), stage `Layout::validate` (against the live carve), host (`test_check_image`: the stage's `HANDOFF`, `LEGACY_HANDOFF`, `WINDOW`, `ROM_RESERVED`, `STAGING` literals) |
| 0x4FF80000-0x4FFC0000 | L2 cache (256 KB at reset) | ld (`NOLOAD` ends here), check_image, row `l2.fit` (live cache size) |

**Migration across #740 (the stage first).** A stage from #740 on boots kernels linked on either side of the move
(the legacy page row above); a stage from before it refuses a kernel linked at 0x4FF01000 at its first segment
(`Reason::Segment`) and boots the other slot. So deploy the stage first, then the kernels: (a) the new stage with the
old kernels, (b) a new kernel in the inactive slot as a trial, then GOOD, (c) a rollback to the old slot still boots,
(d) the other slot new. Done the other way round, the kernel the old stage falls back to marks the new kernel's slot
BAD (Segment; boot-core `bootstate_write::skipped_bad`), and that slot stays refused until it is deployed again after
the stage update. No deploy guard checks the order.

**DMA (today):** the kernel hands an engine only buffers inside its image through `_noload_end`, minus the U stub
page. It refuses the slots, the stub page and the PSRAM cached window: these are what a process can be granted
(`kernel/src/dma.rs`, platform `dma.rs`). This is enforced by host tests (platform `dma`) and row `dma.policy`. No kernel
driver uses DMA yet. Since #740 the image starts at 0x4FF01000, so the span starts there; the handoff page below it is
never a DMA buffer.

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

### Process slots (`MAX_PROCS`, #782 measurement, 2026-12-09; 16 since #792)

The kernel's NOLOAD region (from 0x4FF40000; `_noload_end` at most `__map_slots` in a check image, `__map_l2cache` in any other, #852) holds the bss and stacks, and one
process slot costs about **2.9 KB** of it (`sched::KERNELS`, a `Kernel` per hart: `Pcb`, 32 handles of 12 B, object and IPC
tables, about 1.2 KB per slot and hart; `loader::HANDOFF`, a `Prepared` with its view, 232 B; `ipc::BOUNCE`, 370 B; the
router's per-place tables). The IPC queues must hold more than `2 * MAX_PROCS` notices, so 16 slots need `smp::QLEN` 64
(a power of two, +2 KB).

**#792 raised `MAX_PROCS` to 16 and `QLEN` to 64.** Retiring the static SHM pools freed the check images' NOLOAD (their
pools were 2 x 8 KB; one 8 KB pool for hart 0's direct way is left, prod has none). `_noload_end` per image at 16 slots:
prod 0x4FF5B980 (18.0 KB below the limit), check-a 0x4FF5ECE0 (5.4 KB), check-b and check-c 0x4FF5ECF0 (5.4 KB); the limit
is the fixed L2MEM app-slot region at 0x4FF60000. Services keep indices 3-7 (`procman::SERVICE_BASE`; five since #874, all in use), so SD apps have places
8-15, a whole 8-place group included. **24 slots are ruled out** by two limits: `palloc::OWNERS` is 16 (an owner id is a
process index, so the owner table, not the slot cost, is the limiting resource) and prod's NOLOAD would overflow.

### Load-ram integrity and the SHM build cfg (#792)

The ROM's RAM download (`tools/v3-load-ram.sh`, how the check halves run) **corrupts the tail of what it loads**: check-b at
2ec26bab ended its loaded image at 0x4FF392D0 and booted with libcore's rodata damaged (the decimal digit table and the `0x`
prefix printed blank, then a zeroed pointer was fetched from address 0). A padded check-c ending at 0x4FF394C8 failed the same
way; one ending at 0x4FF370C8 and check-b trimmed to 0x4FF38130 ran every row. `check_image.py --ram-run` (the check halves)
therefore fails an image ending past **0x4FF38FC0** (#800; it was the highest end measured good, 0x4FF38200, until the
bisect below), and `v3_load_ram_check.py` (the front door of `tools/v3-load-ram.sh`) and the Rust bench gate refuse any
loaded byte past it: such an image is flashed (slot-booted) instead, which never goes through the download.

**The bound, measured (#800, RAM only).** A check-c image carrying a known-pattern pad (0x5A, then 0xC3) and a boot-time scan
of it, loaded with the ROM download at pad sizes ending the image at 0x4FF38798, 0x4FF38F98 and 0x4FF397A0: the first two
load clean, the third finds exactly 16 bytes damaged at **0x4FF38FC0..0x4FF38FD0**, zero whatever the pattern (the ROM owns
them and clears them after the download), identical on both patterns. Nothing else up to the pad's end (0x4FF39378) was
touched. A pad ending at 0x4FF39B70 made the ROM itself fault while it wrote the last segment (the same family as the #777
fault at 0x4FF3A9C0), so the ROM keeps live state in 0x4FF39378..0x4FF3A9C0 as well; the limit is therefore the first ROM-owned
byte, 0x4FF38FC0, and a layout that steps over that hole would still hit the ROM state above it. The single source is
`__map_ram_intact` in `kernel/link-esp32p4.ld`: `check_image.py` and `v3_load_ram_check.py` read it, `bench/src/image.rs`
(`LR_LOAD_HI`, in main's installed lichen-bench binary) mirrors it and `tools/test_check_image.py` pins the copy.

Which images fit (loaded end, at the #792 tip): kernel 0x4FF38DF0, c6-dev 0x4FF38E58, crash-test 0x4FF38E78 and crash-test-late
0x4FF38EF8 end under the bound and may be loaded by RAM; gfx-bench 0x4FF392D0, display-bench 0x4FF39E30, sys-dev 0x4FF39F78 and
sys-bench 0x4FF39FF8 do not, and are flashed or slot-booted (shrinking them by 0x310 to 0x1038 bytes is not worth the churn). Since #787 step 5 crash-test-late ends 0x40 past the bound, so crash-test and crash-test-late are flash-only too (check.sh classes).

SHM objects are palloc blocks asked of core 0 (`cfg(shm_palloc)`, set by `kernel/build.rs`) on every P4 image except
health-bench, gfx-bench, c6-dev (test or dev images with no SHM caller, at the loaded-image window's edge) and check-b (it
must stay under the intact end; its SHM rows run on hart 0's pool). There SHM_CREATE answers ENOSYS, which fails closed.

## PSRAM (32 MB chip, 28 MB addressed: offsets on the cache side)

Since #917 the MSPI ECC is on: every 16 data bytes are stored as 18 (16-to-18 mode, 2048 B pages, no group across a
page corner), a single flipped bit is corrected, and the cache side addresses 7/8 of the chip, 0x0000000-0x1C00000
(`palloc::PSRAM_BYTES` = platform `map::MAPPED_BYTES` = 28 MB). The offsets below are those logical addresses; the
controller converts them to chip addresses, so a chip landmark (the #620 hole's cells, the #917 weak band at chip
0xC00000-0xD10000) sits at about 7/8 of its chip offset here. The hole stays where it was in this space (owner #741:
keep it until there is evidence to reclaim it). The MMU pages past 28 MB are written invalid at every map
(`map::entry_update`). The ECC registers survive a warm reset, so the P4 stage puts them back to their reset values
before every kernel jump (boot-core `psramecc`, the platform's `ECC_OFF`): a crash-loop fallback to a kernel from
before #917 starts clean. A RAM-only load bypasses the stage: load such an older kernel only after a power cycle. Errors the ECC counted show in the `mem` reply (`ecc_errors`, `ecc_addr`, `ecc_bit`).

| offset | use | enforced by |
|---|---|---|
| 0x000000-0x280000 | kernel PSRAM (`palloc::KERNEL_PSRAM`, the static-first map of #748 / #741 "Revised map (A)"): no arena may overlap it (`Palloc::configure`) and no U region may touch it in either alias (`u_region_ok`, #684) | palloc const asserts, host (palloc: `the_static_first_map_is_the_741_map`, `configure_refuses_bad_arenas`, `kernel_psram_and_the_framebuffer_are_never_a_u_region`, the `u_regions_never_reach_the_uncached_alias` proptest, the P4 sequence proptest's invariants) |
| 0x000000-0x010000 | K0 guard page: kernel PSRAM, unused, below FB0 | palloc (`DISPLAY_FB` asserts) |
| 0x010000-0x110000 | **display framebuffer FB0** (`palloc::DISPLAY_FB`, platform `mem::PSRAM_DISPLAY_FB`, #684): 16 whole 64 KB pages, 720x720 RGB565 = 1,036,800 B used; scan-out DMA source (cached 0x48010000) | mem.rs (fits, page-aligned, in kernel PSRAM, outside both arenas, below the hole, kcore = platform, `bringup_map.rs`), host (platform `dma`, `tools/test_fb_access.py`), rows `dma.policy`, `u.deny.fb-*` |
| 0x110000-0x120000 | guard page between the framebuffers | palloc (`DISPLAY_FB1` asserts) |
| 0x120000-0x220000 | **framebuffer FB1** (`palloc::DISPLAY_FB1`, #632): reserved, nothing maps or scans it out yet (cached 0x48120000) | palloc const asserts, `bringup_map.rs` (outside both arenas, apart from FB0), `tools/test_fb_access.py` |
| 0x220000-0x240000 | kernel spare (`palloc::KERNEL_SPARE`): the hostile `kpsram` rows' target at 0x220000, the `map.nc-store` scratch word at 0x230000 | palloc and `bringup_map.rs` const asserts (in kernel PSRAM, above FB1, below kcold) |
| 0x240000-0x280000 | kcold (`palloc::KCOLD`), 256 KB NAPOT R+X (#743) | palloc const asserts (NAPOT, above the spare, in kernel PSRAM, below the exec arena), `pma::kcold_entry` and its host tests (#743) |
| 0x280000-0x540000 | exec arena (`palloc::EXEC_ARENA`, 2.75 MB) | host (palloc) |
| 0x280000-0x300000 | in the exec arena: `palloc::SYS_EXEC`, the Q2 system window (#782, #789): the text of five system places by size class (redrawn by #960), S0 fs 256 KB at 0x280000 (its start abuts kcold: the one region closer than a guard page to kernel PSRAM, a named const-assert exception, U never reaches kcold), S1 gfx 64 KB at 0x2D0000, S2 rng 32 KB at 0x2E8000, S3 audio 16 KB at 0x2C4000 (#874), S4 16 KB at 0x2F4000. The window is full: no place of 64 KB or more is left in it. The Bluetooth host will need one of 128 KB, or 256 KB with pairing; app places 3 to 7 (0x360000 to 0x400000) are free today (core apps use 0 to 2, SD apps 8 to 15) and 4 to 7 can be joined for it. It also needs a sixth process index for a service. Reserved from first-fit like the app windows; only `alloc_at` places a block here | palloc const asserts (`sys_table_ok`: NAPOT, inside the range, pairwise `GUARD`), host (palloc: `the_system_place_table_holds_its_rules_and_a_broken_one_does_not`, `the_system_window_is_reserved_from_first_fit`; elf: `every_system_place_enforces_its_own_text_and_data_lengths`), `tools/test_sysbundle.py` (the table in `tools/sysbundle.py` = palloc's) |
| 0x300000-0x500000 | in the exec arena: `palloc::EXEC_LINK`, the 16 text link places of the PSRAM apps (128 KB stride, 64 KB each, #659), 1 MB-aligned; only `alloc_at` places a block here | palloc const asserts, `v3/build.sh` (`PTEXT0`, `PTEND`, `PSTRIDE`, `PLEN`, compared with palloc by `v3/tools/test_link_places.py`), host (`life::link_slot` against the build.sh values, `image::psram_place`, `an_image_linked_for_the_pre_748_places_is_refused`) |
| 0x500000-0x540000 | the exec tail past the app windows (the last 1 MB group block ends at 0x500000): **S5, net's 128 KB text, at 0x520000-0x540000** (`palloc::SYS_TAIL`, #789, owner decision 2026-12-08), GUARD clear of the group block and abutting the hole; 0x501000-0x51F000 (120 KB) is what first-fit exec has left (largest block 32 KB, 15 one-page blocks); the rest of the tail stays unassigned (a 256 KB net place would need 0x500000, which has no guard below it) | palloc const asserts, host (palloc: `the_first_fit_exec_tail_after_the_system_places`) |
| 0x540000-0x5C0000 | hole (#620), MMU pages unmapped | mem.rs (`kernel/src/psram.rs`: palloc's hole = `map::EXCLUDED_*`), host (`psram::map`, palloc) |
| 0x5C0000-0x1C00000 | data arena (`palloc::DATA_ARENA`) | mem.rs (`psram.rs`: `PSRAM_BYTES` = `MAPPED_BYTES`), host (palloc) |
| 0x5C0000-0x600000 | in the data arena: `palloc::SYS_DATA`, the data of the six system places (#782, #789, re-laid out by #840): S0 fs 128 KB at 0x5C0000 (both engines' state and the sectors read last (#830), about 58 KB of statics, and a stack of 64 KB, about 32 KB used at worst; 64 KB in all until #960), 32 KB for S1 gfx at 0x5E8000, 8 KB regions for S2 rng at 0x5E2000, S3 audio at 0x5F2000 (3 KB of stack and the block the kernel copies from; its state is a 64 KB heap block), S4 at 0x5F6000 and S5 net at 0x5FA000; the range is full (S5's was 32 KB until S0 needed the room; net can take a data-arena grant or ask for a larger place; stack, `.data` and `.bss` only, in that order: see "The stack of a process"). Reserved from first-fit | palloc const asserts, host (as the exec rows), the ELF reader refuses a segment past its place's data size |
| 0x600000-0x7F0000 | in the data arena: `palloc::DATA_LINK`, the 16 data link places (same stride and size), 1 MB-aligned, ending with its last place so its guard stays clear of 0x800000; only `alloc_at` places a block here | palloc const asserts, `v3/build.sh` (`PDATA0`, `PDEND`, `v3/tools/test_link_places.py`), host (`life::link_slot`, `image::psram_place`) |
| 0x800000-0x1C00000 | in the data arena: first-fit heaps and stacks (8 MB NAPOT slots at 0x800000 and 0x1000000, a 4 MB one at 0x1800000); heap blocks by origin (#755, #917): system 0x800000-0xFFF000 (at most `SYS_HEAP_MAX` = 4 MB), SD 0x1000000-0x1C00000 (at most `SD_HEAP_MAX` = 8 MB) | host (palloc: `the_p4_arenas_configure_and_first_fit_keeps_off_the_link_windows`) |

`mem`'s pool total is the two arenas: 0x2C0000 + 0x1640000 = 26,214,400 B (30,408,704 B before the ECC of #917, 31,719,424 B before #748).

The whole chip is mapped once at boot (`psram::map::map_identity`, 64 KB MMU pages), except the hole. App memory is
handed out by `lichen_kcore::palloc` in power-of-two NAPOT blocks of 4 KB pages with 4 KB guards (#621).

## Flash (no XIP)

The kernel never runs from flash, and nothing maps flash at runtime. So a flash write needs no cache-off window (the v2
#31 lesson). All kernel code is in L2MEM: the trap vectors, the scheduler, syscall dispatch, the PMP switch, the
mailbox, `.text.ram` (cache maintenance, PSRAM init and map), the console and the timebase.

Image growth is measured rather than planned. The only load limit is the load window (236496 B since #740, the linker's
`LOAD_LIMIT`, checked by `check_image.py`, which prints each image's headroom and warns under 16 KiB). Cold kernel code
lives in KCOLD, an M-only PSRAM segment (#793) of a fixed 256 KiB (a warning under 6 KiB left, #976); since #852 every slot-booted image is a kcold profile and new non-hot
code goes in a `cold` module (docs/psram-architecture.md, "The tier rule").

## Fixed, and verified at boot

Fixed at build time: everything in the tables above. The link script, `mem.rs`, `palloc` and `check_image.py` assert
it, and the PMA table is a `const` (`pma::kernel_entries`). So is the flash layout (boot-core `layout.rs`,
`FLASH_SIZE` 16 MB).

Compared with the chip at boot:

| value | read from | if it disagrees | evidence |
|---|---|---|---|
| PSRAM size against `palloc::PSRAM_BYTES` (28 MB) | MR2 density after init (platform `psram::mspi` `ModeRegs::size_bytes`), 7/8 of it with ECC (`Info::usable_bytes`) | **smaller:** the degraded-boot gate starts no apps. It prints `apps: none (PSRAM down or short)`, and the console's `boot` reply shows `degraded=psram` (kcore `gate.rs`, `prod/boot.rs`). **larger:** fine, the extra stays unused | host (`gate` tests); check-a rows `gate.found`, `gate.psram` |
| Flash capacity against the partition table's end | JEDEC id (RDID); the stage reads it three times (boot-core `jedec_agreed`) | the stage refuses the table (`NoBoot::Capacity`, download mode). An unreadable or implausible id boots without the check | host (boot-core); badge: `flash: jedec 0x000b4018 capacity 0x01000000 table end 0x01000000 ok` (#681) |
| PMA table, each core | read back after programming; core 1 reads its own (`pma::core1_plan`, `core1_outcome`) | either core off the kernel's table: the degraded-boot gate starts no apps (`PMA core N not the kernel's table`) | host (pma, gate); rows `map.table`, `core1.pma`, `gate.pma0`, `gate.pma1` |
| L2 cache size against the 256 KB carve | `CACHE_L2_CACHE_CACHESIZE_CONF` | row FAIL (check images only) | row `l2.fit` |
| Cache line size | `*_BLOCKSIZE_CONF`, read at every sync (`map::line_bytes_from_reg`; a zero read counts as 64 B) | none: syncs follow the live value | host (`psram::map`) |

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

## The stack of a process (#970, #978)

A data place holds, from the bottom up: the stack, the static data, the heap if it is small enough to live there, and
4 KiB that the kernel keeps free (`kcore` `STACK_RESERVE`). Below the place nothing is granted to the process, so a
stack that runs over ends it with a fault. The kernel's line says "probably stack overflow" when the address is at most
32 KiB below a data block of the process (`Palloc::below_data`) and in the frame of the function that ran
(`sched::in_frame`). A heap that is full ends in a failed allocation. The size of the stack is fixed when the image is linked: `lichen_abi::stack!(bytes)` in a service,
`entry!(main, stack = bytes)` in an app (16 KiB when it does not say). The kernel still enters with `sp` at the top of
the place, and `_start` moves it: an image from before keeps its stack up there and runs as it did. The kernel's own
check apps (`apps/app.ld.in`) keep it there too.

`tools/image_stack.py` computes the deepest stack of every service and core app from the image and compares it with that
size, in the gate. net-svc moves to a stack of its own, the lowest 32 KiB of its heap block; the tool compares that one
too. One limit:

- **One large frame can step over the fault.** The target has no stack probes: a function takes its whole frame at once
  and may write to the far end of it first. The tool names every frame over 4 KiB. For an app whatever lies below its place
  is not its own, however far it steps (its text, its heap block and shared windows are elsewhere), so this matters only
  when a frame is larger than the distance to such a grant.
