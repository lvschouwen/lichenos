# v3 PSRAM memory architecture (#662)

Status: **proposal, not adopted.** #662 closed without it, because it revisits carves the owner had settled (the palloc map, `KERNEL_PSRAM` with its fixed framebuffer, the arenas, the #620 hole; see D1 and D2 in §10). The adopted memory map is `docs/v3-memory-map.md`, and the L2MEM DMA pool moved to #630. Kept on v3 as design input (owner, 2026-12-05). It was written against v3 `09a7c007`; the L2 line it assumes (the ROM's 64 B) changes with #701.

Chip: ESP32-P4 rev v1.0, CPU 360 MHz, 32 MB in-package AP Memory PSRAM (x16, 120 MHz DDR), L2 cache 256 KB, ROM line state 64 B.

The owner's rules were: keep it simple, prefer dynamic allocation over fixed partitions, validate every decision on the hardware, and set baselines.

Evidence tags:
- **V**: validated, by a badge measurement or by source (IDF v6.1 `components/`, cited as relative paths).
- **A**: arithmetic on validated numbers.
- **M-n**: needs badge measurement n (see the last section). Main runs those.

## 1. Summary

| Topic | Today (v3 `09a7c007`) | Proposed |
|---|---|---|
| Allocation | Two fixed arenas: EXEC 0-4 MB, DATA 5.75-32 MB | **One page pool** over the whole chip. Kind (exec or data) is set per block. |
| Kernel PSRAM | Fixed `KERNEL_PSRAM` 4-5.25 MB, holding a fixed 1 MB `DISPLAY_FB` | Kernel-owned page runs from the same pool (first fit, so they land in the low band the link window and hole already break up). Never grantable. |
| Guards | 4 KB between **any** two live blocks | 4 KB between blocks of the **same U owner**, and around every kernel block |
| Hole 0x540000-0x5C0000 (#620) | Excluded, MMU pages unmapped | **Kept**: quarantine of the chip's marginal band |
| Link windows (#659) | EXEC_LINK 0-2 MB, DATA_LINK 5.75-7.75 MB | Kept unchanged. They are the image ABI, reserved places inside the pool, not partitions. |
| MMU | Identity map once at boot, hole unmapped | Unchanged |
| PMA | Entry 2: cached RWX for M. Entry 6: uncached alias R-only for M. | Unchanged |
| Framebuffers | 1 fixed 1 MB carve, no room for a second (#689 N1) | N kernel blocks of 1 MB. N = 1 now, 2 when a renderer exists. |
| DMA on PSRAM | Scan-out reads the fixed FB, checked against a fixed span | Kernel-owned **pinned** blocks only. Pin count in palloc. |
| Reclamation | Reaper on core 0, #664 fence, zero on free | Unchanged, plus a DMA pin and chunked zeroing |

What stays fixed, and why:
- **The hole (512 KB):** it is the chip's weakest band (§7). It costs no large-block capacity (§3.3).
- **The two link windows (2 MB each):** the image ABI. There is no relocation (#659), and moving them relinks every app (`v3/build.sh` PTEXT0/PDATA0, `kcore/src/life.rs:330`).
- **The identity MMU map:** it gives one cached address per physical byte, so the caches never see aliases (§6).

Everything else is allocated at runtime.

## 2. Ownership

| Owner | Holds | Rules |
|---|---|---|
| **Kernel** (core 0, thread context) | Allocator metadata (bss in L2MEM, nothing in-band in PSRAM); kernel blocks (framebuffers, service buffers, later cold kernel text) | One reserved owner id, `KERNEL`, with its own quota. `grant` refuses it, so no U view ever contains a kernel block. M writes only through the cached alias (PMA 6 traps uncached stores). |
| **Services** (core-0 kernel services today: display, process manager) | Kernel blocks, booked to `KERNEL` with a purpose tag for `mem.*` reporting | The same as the kernel. A future U-mode service is an ordinary app owner. |
| **Apps** (U, core 1) | At most `OWNER_BLOCKS` = 4 blocks within their quota: text (exec, at the link place), data (at the link place), stack and heap | Reached only through tagged grants and views (#664, #670). Never the uncached alias, the hole or a kernel block. |
| **DMA engines** (DW-GDMA scan-out, AXI-GDMA, 2D-DMA/PPA) | Nothing. They **borrow** a pinned kernel block. | Only core-0 kernel code programs them. U has no MMIO, and APM is locked before any U code (#622). A block is freed only after its engine is quiesced (§8). |

**Decision:** apps never touch a framebuffer or a DMA engine. #622 rule 2 (DMA never touches memory a process can be granted) stays as it is.

The later GUI design may want the display service to compose app surfaces with 2D-DMA/PPA. That reverses rule 2 for pinned app blocks, and it is deferred to that design. The pin mechanism in §8 is what it would use, so the change stays small.

## 3. Allocation

### 3.1 One pool, kind per block (replaces EXEC_ARENA / DATA_ARENA)

palloc keeps its algorithm:
- 4 KB pages;
- power-of-two blocks aligned to their size, each one NAPOT PMP entry;
- first fit;
- quotas;
- the reap fence;
- lazy zeroing.

It changes in three ways:
- **One arena:** the chip minus the hole. `Kind` stays on each block and decides the U permission (R+X or R+W, `u_region`).
- **Kernel blocks are page runs:** a `KERNEL` block is any whole number of pages, not a power of two, because it never becomes a PMP entry. It is placed first fit from the bottom, like app blocks. The display service allocates its framebuffers at boot, before any app, so they land at 0x201000 and up: the band between EXEC_LINK and the hole that large app blocks cannot use anyway. Placing them top-down instead would break the only 16 MB slot (§3.3).
- **Link windows stay `alloc_at`-only** (today's rule): first fit never places a block in or next to one.

**Why the fixed X/W boundary can go.** Its rule is "a page never changes arena, so a page an app could once write is never granted executable". That guards against an old writable mapping and a new executable one existing at the same time, and against stale contents running as code. The rest of the design already covers both:

1. **No live alias.** A block is freed only when the reap fence (#664) has proven that no view on either hart can reach it.
2. **No old contents.** Every freed page is zeroed through the cached alias and written back to the chip (`CachedZero`). A page that may not have been zeroed is never granted (the `clean` bit, failing closed).
3. **No stale instructions.** Exec contents are written only by the kernel's `load_image`, from a validated image. **New rule:** `take` drops a block from both cores' ICaches **whenever it is granted as Exec**, over the whole block (`sync_icache`), not only the copied code range. A page's previous kind then never matters.
4. **No W+X at once.** `u_region` gives exec blocks R+X and data blocks R+W. `u_region_ok` and `pmp::plan` reject W+X.

Tests that replace the arena tests (host proptests in `palloc/tests.rs`):
- (a) A page granted Exec saw `Scrub` or an ICache drop after its last Data life.
- (b) No live block of one kind overlaps a page that is still reachable from an earlier view of the other kind (the fence proptest, extended to kind changes).
- (c) The existing W^X and alias proptests.

On the badge: a check row frees a data block that an app wrote, allocates the same pages as Exec for another owner, and runs code there. The old data must not be readable, and the code must run.

### 3.2 Guards only between one U owner's own blocks

Today `Arena::room` refuses any live page within `GUARD` of a new block, whoever owns it.

A guard is a U mechanism only:
- M ignores PMP, because no entry is locked (`kcore/src/pmp.rs:3-5`).
- A U access past the end of its block faults in the PMP unless the next block is in the **same** view.
- Only blocks of the same owner share a view.

So for apps the guard is needed only between two blocks of one U owner, for example a stack overflowing into that app's heap.

**Kernel blocks keep a guard page on both sides, against any neighbour.** It does not trap M. It is a sacrificial page, as `palloc.rs:58-62` already intends for the framebuffer: a kernel pixel loop that runs off a buffer lands in a page no one owns, never in an app block or the other framebuffer.

### 3.3 Capacity (A)

Below: the most blocks of one size that first fit can place, with the hole and both link windows reserved. Computed by a first-fit simulation of palloc's `find` and `room` rules: size-aligned candidates, every live block within the guard refused, reserved ranges kept clear by `GUARD`.

| Layout | 1 MB | 2 MB | 4 MB | 8 MB | 16 MB |
|---|---|---|---|---|---|
| Today, DATA_ARENA, global guard | 12 | 6 | 3 | 2 | 1 |
| One pool, global guard | 13 | 6 | 3 | 2 | 1 |
| One pool, per-owner guard, no framebuffer | 26 | 12 | 6 | 3 | 1 |
| **Proposed: per-owner guard, 2 FB page runs at 0x201000 and up** | **25** | **12** | **6** | **3** | **1** |
| Rejected: 2 FB as 1 MB blocks placed top-down (31-32, 29-30 MB) | 22 | 10 | 5 | 2 | 0 |
| Proposed, without the hole | 26 | 12 | 6 | 3 | 1 |

- The global guard halves capacity, because two same-size neighbours are always within 4 KB of each other. The per-owner rule removes that loss **between different owners**. The figures assume every block has a different owner. Two blocks of one owner still keep a guard between them, and there are only 16 app owners, so one app with many same-size blocks sees today's halving.
- The hole costs only its own 512 KB. It sits between EXEC_LINK's 4 MB slot and DATA_LINK, both of which are reserved anyway.
- Power-of-two rounding wastes up to half a block: a 3 MB heap takes 4 MB. This is accepted, because one NAPOT entry per block is what keeps a view within 8 entries.

### 3.4 Quotas and limits

- Owners: 16 app ids plus `KERNEL`. `KERNEL` gets its own quota, 4 MB at first: 2 framebuffers plus 2 MB of service buffers.
- `OWNER_BLOCKS`: 4 per app (§5). `KERNEL` gets 8, because it uses no PMP entries.
- Two framebuffers as page runs: 2 × 254 pages (1 040 384 B each) plus 3 guard pages, 0x201000-0x3FF000.
- The block table becomes `16 x 4 + 8 = 72` slots. It stays within the handle's 8-bit index.

## 4. Alignment

| Unit | Value | Source | Who needs it |
|---|---|---|---|
| Cache line (unit of coherency) | L1D 64 B; L2 64 or **128 B** (128 B is forced at 512 KB) | `esp_rom/esp32p4/include/esp32p4/rom/cache.h:24-60` (V); live register `map::line_bytes_from_reg` | Every DMA buffer: base and length in whole **128 B** units, whatever the current mode, so the switch to 128 B lines (#689 item 3) changes nothing |
| DMA burst | ≤ 128 B into PSRAM | `esp_hal_dma/esp32p4/include/hal/gdma_ll.h:61` "PSRAM controller doesn't support burst access with size > 128 bytes" (V) | AXI-GDMA burst code 4 at most; DW-GDMA 16 × 64-bit beats (as #684 uses) |
| AXI 4 KB boundary | No burst may cross 4 KB (AMBA AXI rule; 2D-DMA has `page_bound_en`, `dma2d_ll.h:290`) | V (spec) | Met automatically: 128 B-aligned bases and bursts of 128 B or less never cross 4 KB |
| MSPI alignment for 2D-DMA | 1 B unless flash encryption or PSRAM ECC is on (`esp_hw_support/mspi/esp_mspi_align/esp_mspi_align.c:21-50`, `esp_driver_dma/src/dma2d.c:993-1015`) | V | Neither is on (eFuses untouched; ECC breaks on v1.0, #648 Phase 0). If either were ever enabled, 2D-DMA would also need line pitch and window offsets aligned. |
| PMP granularity | 128 B | `kcore/src/pmp.rs` `GRAN_P4`, #612 bench (V) | Met by 4 KB pages |
| Allocation page | 4 KB | palloc | NAPOT ≥ 4 KB, one guard page |
| MMU page | 64 KB | `psram/map.rs` `PAGE_BYTES` (V) | Only the identity map at boot. No allocation decision depends on it, because the map never changes at runtime. |
| Framebuffer | A 254-page run (1 040 384 B), 4 KB-aligned, so also 128 B- and burst-aligned | A | 720 × 720 × 2 = 1 036 800 B. 3584 B of slack holds the marker. The DW-GDMA scan-out needs only 128 B alignment (`dma.rs` `FB_ALIGN`). |

Rule: **a PSRAM DMA buffer is a whole palloc block, or a 128 B-aligned slice of one whose length is a multiple of 128 B.** No other object may share a cache line with it.

## 5. PMP and PMA isolation

PMA is unchanged:
- **Entry 2:** PSRAM cached, RWX for M.
- **Entry 6:** the uncached alias, R-only and non-cacheable for M, so a stray uncached store traps. Row `map.nc-store` is a PASS (#662 2026-11-28).
- **Core 1** programs the same table itself (`pma::core1_entries`).

PMP per app view (`kcore/src/pmp.rs`):
- **Entries 0-7:** the dynamic window. Blocks are one NAPOT entry each, lowest index wins.
- **Entry 14:** the fixed R-only CPU-subsystem window (#646).
- **Entry 15:** the fixed deny-all.

Entry budget for one app:

| Entries | Use |
|---|---|
| 0 | text (exec block, R+X) |
| 1 | data (R+W); in prod today this block also holds the stack and heap |
| 2-3 | reserved for a separate stack and heap block (`OWNER_BLOCKS` = 4) |
| 4-7 | free: shared-memory windows and grants later (#662 scope) |

Verified: a prod view carries exactly two regions today, text and data (`kernel/src/reaper.rs:78`). The U stub page (`procs.rs:175`) is in the check-only spinner stage. `OWNER_BLOCKS` = 4 fits entries 0-3. A larger limit needs a decision on shared-memory windows first.

- **Exec vs data:** the PMP permission follows `Block::kind` (`u_region`). W^X is rejected in three places: `u_region_ok`, `pmp::plan` and the views (#664).
- **Uncached aliases:** no U view covers 0x8800_0000 and above. `u_region_ok` refuses them. They are reads for M only.

Static checks become ownership checks. They replace the fixed-span checks chosen on 2026-11-28 for reviewability:

| Today (static) | Proposed (by ownership) | Test |
|---|---|---|
| `u_region_ok` refuses `KERNEL_PSRAM` by range | `grant` refuses owner `KERNEL`. `u_region_ok` keeps the alias, hole and W^X checks. | Host proptest: no `grant` or `view` ever covers a `KERNEL` block, in any operation sequence. |
| `configure` refuses arenas over `KERNEL_PSRAM`; const asserts place `DISPLAY_FB` | Gone. Kernel blocks are ordinary blocks with an owner no view can carry. | The above, plus the existing fence proptests |
| `DmaMap` checks the PSRAM fixed span (`fb`, `grantable`) | `DmaMap::psram_buf(handle)` takes a live, **pinned** `KERNEL` block. L2MEM keeps its span checks. | Host: `psram_buf` refuses an app block, a stale handle and an unpinned block. Check rows `u.deny.fb-*` move to the runtime FB address. |
| Check rows prove U cannot read the FB at a fixed address | The same rows, at the address the display service reports | Check image (#689 N2 stays as it is) |

What is lost: a reader can no longer see "the FB is never U-reachable" from a const assert. That property now rests on the grant check and the proptests. This is owner decision **D2**.

## 6. DMA suitability and coherency

**Which PSRAM paths are safe for writes** (V, #620 workaround and #648):
- Cached CPU writes (64 B line write-back bursts): 0 bad words over the whole chip, hole included.
- DMA writes (AXI-GDMA M2M): the same, 0 bad words.
- Uncached single-word stores: they flip bit 8 at 0x400 mod 0x800. They are impossible in v3, because PMA 6 makes the alias read-only.
- SDMMC DMA directly into PSRAM: flipped bits on v2 (#94, #121). It enters through the CPU's aggregate AXI port, `hal/esp32p4/include/hal/axi_icm_ll.h:20`. **Rule:** SD transfers bounce through an internal-RAM DMA buffer and never target PSRAM directly. The bounce cured it on v2 (wave bench 2026-11-25).

**Which engines may touch PSRAM:**
- DW-GDMA (scan-out, read).
- AXI-GDMA (`GDMA_LL_AXI_PSRAM_CAPABLE`, `gdma_ll.h:55-56`).
- 2D-DMA/PPA (`SOC_DMA2D_SUPPORTED`, `SOC_PPA_SUPPORTED`, `soc_caps.h:35,116`).

Each one goes through a pinned kernel block. Bursts are at most 128 B.

**Cache topology** (source read, physical layout **M-7**):
- The ROM cache map has a bit per core for the ICache (`CACHE_MAP_L1_ICACHE_0/1`), but **one** for the L1 DCache (`CACHE_MAP_L1_DCACHE`), plus L2 (`rom/cache.h:228-231`). That points to one L1 DCache shared by both cores. #648's result fits this: core 0's internal-RAM read fell from 634 to 106 MB/s while core 1 streamed.
- Consequence, if M-7 confirms it: a write-back issued by core 0 (L1D | L2) covers lines dirtied by core 1. Core-0-only cache maintenance (the reaper's zeroing, any DMA of a buffer core 1 wrote) depends on this.
- ICaches are per core, so code changes drop both (`sync_icache`).

**Ownership rule for a DMA buffer.** At any moment a buffer belongs either to the CPU or to the device:
1. **CPU → device**, before a DMA read: a fence, then a write-back of the range (L1D | L2, IDF's double sync, `map::cache_writeback`). Nothing in the range may stay dirty during the transfer.
2. **Before a DMA write:** write back and invalidate the range, so no dirty line can be evicted over the DMA's data later. During the transfer the CPU does not touch the range.
3. **Device → CPU**, after a DMA write: invalidate the range before the CPU reads.
4. **Ranges are whole 128 B lines (§4),** so these operations never touch a neighbour's line.

The framebuffer path already does rule 1, as `fb_writeback` (#689 audit). The open item there is L3, the guard that writes back exactly the rows a draw dirtied. Rules 2 and 3 apply to the first engine that writes PSRAM (2D-DMA/PPA).

**Invariant kept:** the L2 mode switch (128 B lines) runs **before** `psram::up`. Its invalidate-all would discard a painted framebuffer (#689 audit).

## 7. The #620 hole

**What it prevents beyond PMA entry 6:**
- The defect's known trigger, uncached single-word stores, is already impossible (PMA 6, row `map.nc-store`).
- Cached and DMA writes inside the hole were clean in #620 (b) and (c) and in #648 C1/C4, but each run lasted only seconds.

**Why keep it anyway:**
- The band 0x54-0x64 is where the die is marginal. At PSRAM 200 MHz, 16 of the 17 **cached** flips landed there, with the same fingerprint (#648 C3). On v2, the cached flips at 200 MHz sat at 0x55_8C01 (#86).
- The margin at 120 MHz is unmeasured.
- Keeping it costs 512 KB, 1.6 % of the chip, and no large-block capacity (§3.3).
- Giving it back would need a soak, M-6.

**Recommendation:** keep it (D3). It is the one fixed carve justified by hardware.

## 8. Reclamation

The flow is unchanged and works:
1. `end_proc` runs in a trap on core 1.
2. The core-0 reaper drains the ended owners.
3. `release_owner` revokes their blocks.
4. Blocks are freed only after every hart has acknowledged a verified PMP reload (#664).
5. They are zeroed through the cached alias and written back. Exec blocks also get the ICache drop on both cores.
6. A failed zeroing keeps the pages dirty, and they are zeroed again before any grant.

Additions:
- **DMA pin:** `Palloc::pin(handle)` and `unpin(handle)`, a count per block. `free` and `release_owner` treat a pinned block like a block still in a view: they return `InView` and keep it revoked. Only core-0 driver code pins.
  - The scan-out stays pinned for as long as the channel runs. RELOAD mode never stops by itself (#689 L1), so `video::stop` unpins only after it has confirmed the channel cleared.
  - Host proptest: a pinned block is never zeroed or reallocated.
- **Chunked zeroing:** the reaper zeroes in 64 KB steps and lets the rest of core 0's work run between steps.
  - Estimate (A, write rate 76 MB/s at 64 B lines, 107 at 128 B): 1 MB takes 9.8-13.8 ms, and 16 MB takes 157-221 ms. That is too long to hold core 0 in one go.
  - M-3 measures it under scan-out, and also an AXI-GDMA fill from a zeroed internal buffer as the alternative.
- **Fragmentation:**
  - The block count is bounded: 72 slots, at most 4 per app.
  - Kernel page runs are taken first fit from the bottom at boot, before any app (§3.1, §3.3); apps fill above them.
  - Link places are fixed, so restarting an app never moves its images.
  - Per-owner guards remove the halving (§3.3).
  - Today's counters are enough to watch it: `mem.psram_used`, plus a new `mem.psram_largest_free` (the largest free NAPOT block), reported in prod.
- **Zero at boot:** none (lazy). load-ram leaves old contents, and the `clean` bit covers that.

## 9. Framebuffer

Facts (V unless marked):
- 720 × 720 RGB565 = 1 036 800 B.
- Panel 62.45 Hz (`dsi/video.rs:33`), so scan-out reads **64.7 MB/s** from PSRAM continuously (#689 audit). DW-GDMA ch0 runs RELOAD mode with 128 B bursts and never writes memory.

PSRAM rates at 360/120 (#648 C1 and C4, **never measured under scan-out**):

| | 64 B L2 line | 128 B L2 line |
|---|---|---|
| Sequential read | 111 MB/s | 181 MB/s |
| Write | 76 MB/s | 107 MB/s |
| Copy | 47 MB/s | 70 MB/s |
| PSRAM → PSRAM DMA (32 B bursts) | 78 MB/s | 78 MB/s |

**What fits** (A, unloaded numbers, so these are estimates):
- One full-frame CPU fill is 1 036 800 B. At 107 MB/s that is 9.7 ms, against a 16.7 ms frame at 60 FPS, and before scan-out takes its share.
- A full redraw that also *reads* sources (a copy at 70 MB/s) takes about 15 ms per frame. That leaves no margin at 60 FPS, and is about half the budget at 30 FPS.
- Expectations, to be measured, not targets:
  - **30 FPS** with full redraws is plausible.
  - **60 FPS** needs partial rendering (dirty rectangles), PPA/2D-DMA fills and blits, or both.
- M-2 and M-5 record the real numbers under scan-out.

**Requirements:**
1. Framebuffers are **kernel page runs of 254 pages**, allocated by the display service at its start, before any app, so first fit puts them at 0x201000 and up (§3.1, §3.3). The count N is the display service's parameter, not a map constant:
   - **N = 1** for First Light and stage 6.
   - **N = 2** (2 MB) when the first renderer lands. Double buffering gives tear-free flips without racing the beam.
   - With the fixed carve gone, the room is there (§3.3; this closes #689 N1).
2. **The memory design does not depend on how a flip is made.** Two mechanisms are possible:
   - (a) rewrite the source address (SAR) while RELOAD mode runs: **ruled out** by M-4 (#632, bench 2026-12-07). The write is refused while the channel is enabled (`slvif_wronchen_err`) and comes back to core 0 as a store access fault;
   - (b) list mode with a per-frame ISR re-arm. IDF does this: `esp_lcd/dsi/esp_lcd_panel_dpi.c:83-99` re-arms the link list in `mipi_dsi_dma_trans_done_cb`. #628 is the fallback.
   - Either way the buffers are the same N pinned blocks.
3. Only the display service writes a framebuffer, through the cached alias, with a row-exact write-back before the frame is shown (#689 L3).
4. **Single buffer (N = 1):** a draw goes to rows the beam has already passed, or tearing is accepted. The channel's `cmpltd_blk_tfr_size` gives the beam position (`dsi/video.rs:7-8`).
5. **Double buffer (N = 2):** the renderer draws into the back buffer. The dirty rectangles of the previous frame are copied front → back with 2D-DMA, or redrawn. The copy cost is M-5.
6. **Scan-out has priority over everything else:** **0 underruns** under any load (#689 First Light target). M-2 checks it against the worst-case mix.

**Metrics** (existing grammar, `v3/perf/targets.toml`):
- `gfx.fps`, with 30 interim and 60 target.
- `gfx.video_fps`.
- From #689 item 4: underruns and PSRAM bandwidth under load.
- New, from this doc: `mem.psram_largest_free`, and `psram.zero_mb_s` (M-3).
- perf-689 owns the gfx metrics. This doc cites them and does not define them.

## 10. Owner decisions (fundamental trade-offs)

| # | Decision | Recommendation | Trade-off |
|---|---|---|---|
| **D1** | Change two #621 allocator rules: **one pool with a kind per block** instead of fixed EXEC/DATA arenas, and **app guards only between one U owner's blocks** (kernel blocks keep theirs) | **Yes.** With two framebuffers placed, capacity across different owners goes from 12 to 25 × 1 MB and from 6 to 12 × 2 MB, and the 2 MB unused exec tail returns. One owner's own blocks keep today's guard. | "A page never changes kind" is no longer true by layout. It holds through the fence, zeroing and an ICache drop on every exec grant, tested by proptests and a check row (§3.1). |
| **D2** | **Kernel PSRAM becomes dynamic:** `KERNEL_PSRAM` and `DISPLAY_FB` disappear. Kernel blocks are page runs from the same pool, guarded, and never grantable. `u_region_ok` and `DmaMap` check ownership instead of fixed spans. | **Yes.** It removes the last software carve, and gives the framebuffer count room to grow. | Reviewability: "the FB is never U-reachable" moves from a const assert to a grant check and proptests (§5). |
| **D3** | **Keep the #620 hole** excluded | **Keep.** 512 KB, no large-block capacity lost, and the chip's known marginal band. | Releasing it would need M-6, a soak, for a 1.6 % gain. |

Not an owner decision now: DMA from app memory (#622 rule 2) stays forbidden until the GUI design asks for it (§2).

## 11. Measurements needed

All are RAM-only `load-ram`, at 360/120, run by main after the #616 bench work.

| # | What | Exactly | Records | Decides |
|---|---|---|---|---|
| **M-1** | L2 128 B lines under load | #689 item 3, as specified there: scan-out + app load + the #648 integrity suite + a full-frame CRC | integrity (0 bad), MB/s at 64 B vs 128 B | Whether the 128 B numbers in §9 hold. Alignment needs no change either way (§4). |
| **M-2** | Scan-out headroom | 60 s each with scan-out running: (a) core 1 streaming cached PSRAM writes, (b) core 0 zeroing 16 MB in 64 KB chunks, (c) AXI-GDMA PSRAM→PSRAM at burst 128 B, (d) a+b+c together. Read the bridge underrun latch and the frame counter. | `gfx.underruns` (target 0), the frame rate, each agent's MB/s | Whether scan-out needs QoS or a throttle on other PSRAM masters. A baseline is recorded. |
| **M-3** | Zeroing cost | Zero 1 MB and 16 MB: (a) CPU cached at 64 and 128 B lines, idle and under scan-out; (b) AXI-GDMA fill from a 4 KB zeroed internal buffer, burst 128. Also the longest gap in core 0's service loop during (a). | `psram.zero_mb_s`, ms per MB, core-0 gap in µs | The reaper's chunk size, and CPU vs DMA zeroing |
| **M-4** | Flip in RELOAD mode | Two kernel FBs filled with different solid colours. At a frame boundary (`cmpltd_blk_tfr_size` wraps), write CH0_SAR to FB1 while the channel runs; flip 600 times. | SAR read-back after the wrap, bridge underruns, the frame count staying at 62.45 Hz, plus a visual check by main (the panel colour changes) | Mechanism (a) vs list mode (b, #628) |
| **M-5** | Copy and compose rates | 1 MB PSRAM→PSRAM by 2D-DMA, by AXI-GDMA (burst 128) and by CPU memcpy, idle and under scan-out. A 2D-DMA fill of 1 MB. | MB/s, CPU-free fraction, underruns | The double-buffer sync cost and the 60 FPS strategy. Coordinate with perf-689 (#689 item 4); run it once, under their metric names. |
| **M-7** | Shared L1 DCache | Core 1 writes a pattern to a 4 KB cached PSRAM buffer and leaves it dirty, with no sync. Core 0 then writes back the range (L1D, L2), and reads it through the uncached alias. Control: the same with core 0 doing nothing, where the uncached read must still show the old data. | Words that match after core 0's write-back | Whether core-0-only maintenance is sound (§6). If not, core 1 writes back its own dirty lines before it reports an end or a DMA submit. |
| **M-6** (only if the owner wants the hole back) | Hole soak | 1 h, at 128 B lines with scan-out running: cached and DMA writes over 0x500000-0x700000, address-in-address and random, plus an uncached read-back verify. Count flips in the 0x400 mod 0x800 class. | Bad words (0 required), temperature | D3 |

The density check at boot is still open from #662 2026-11-28: MR2 vs `PSRAM_BYTES` must agree before the pool is configured. It is implementation work, not a measurement.

## 12. Baselines

Today's values, to ratchet against. Use the `v3/perf` names where one exists.

| Metric | Current value | Source | Pending |
|---|---|---|---|
| PSRAM seq read / write / copy (CPU, 64 B line) | 111 / 76 / 47 MB/s | #648 C1 | M-1 (under load) |
| The same at 128 B line | 181 / 107 / 70 MB/s | #648 C4 | M-1 |
| PSRAM → PSRAM DMA (burst 32 B) | 78 MB/s | #648 C1 | M-5 (burst 128, 2D-DMA) |
| PSRAM dependent-load latency | 517 ns (64 B line), 561 ns (128 B) | #648 C1, C4 | none |
| Scan-out read load | 64.7 MB/s at 62.45 Hz | #689 audit | M-2 |
| Scan-out underruns | 0 (First Light) | #689 target, #684 | M-2 under load |
| Large-block capacity (`mem.psram_largest_free`, new) | 12 × 1 MB (today's rules) | §3.3 (A) | after D1: 25 × 1 MB |
| Zeroing rate (`psram.zero_mb_s`, new) | not measured; estimate 76-107 MB/s | §8 (A) | M-3 |
| Flip latency | not measured | none | M-4 |
| PSRAM in use / clock | `mem.psram_used`, `mem.psram_clock` (120 MHz) | `v3/perf/targets.toml` | none |

## 13. What changes (implementation lanes, after review)

1. **palloc:**
   - one arena;
   - per-owner guard for apps, an all-round guard for `KERNEL` blocks;
   - page-run (non-NAPOT) blocks for `KERNEL`;
   - an ICache drop on Exec grants;
   - `pin` and `unpin`;
   - 72 slots;
   - proptests per §3.1, §5 and §8.
2. **Kernel `psram.rs` and `dma.rs`:** `KERNEL` grants refused; `DmaMap::psram_buf(handle)`; the display service allocates its FB through palloc. `ScanoutBuf` is built from the pinned block. `DisplayFb` stays as the once-per-boot claim.
3. **Platform `mem.rs`:** `PSRAM_DISPLAY_FB` and `DISPLAY_FB_CACHED` go. The FB address becomes runtime state. The `bringup_map.rs` asserts for it are dropped.
4. **`docs/v3-memory-map.md`:** the PSRAM rows 56-62 (kernel PSRAM, guard page, framebuffer, free kernel PSRAM, data arena) become one pool row, the link-window rows and the hole row. The DMA paragraph (line 36) points at §6. That edit lands with the code, not with this proposal.
5. **Reaper:** chunked zeroing, with its chunk size taken from M-3.
