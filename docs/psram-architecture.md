# v3 PSRAM memory architecture (#741, adopted in #744)

Status: **adopted.** This is the design from the #741 plan. The owner decided O1 to O5 on 2026-12-07 (§9). The layout is in the tree since #748 (`33858bdc`). The constants are in `v3/kcore/src/palloc.rs`.

It replaces the 2026-12-05 proposal. The proposal's 4 MB `KERNEL` quota is dropped: there are no static budgets. Its one-pool layout is deferred (§8).

`docs/v3-memory-map.md` follows this design. It waits for #740.

Chip: ESP32-P4 rev v1.0, CPU 360 MHz, 32 MB in-package PSRAM (x16, 120 MHz DDR), L2 cache 256 KB (#741 plan; #648 for the clock).

Evidence tags:
- **(#n)** a badge result or a decision in that issue.
- **row-name** a badge check row (for example `map.nc-store`).
- **(unverified)** no citation found yet. Do not rely on it.
- **(A)** arithmetic on cited numbers.

## 1. Physical map

Offsets are PSRAM offsets. The cached alias is `0x4800_0000 + offset`. The uncached alias is `0x8800_0000 + offset`.

| Offset | Use | Constant |
|---|---|---|
| 0x000000-0x010000 | K0 guard page. GAP1 already faults below it. | `KERNEL_PSRAM` |
| 0x010000-0x110000 | FB0, 1 MiB. The 720 x 720 RGB565 frame is 1,036,800 B (A). | `DISPLAY_FB` |
| 0x110000-0x120000 | guard | |
| 0x120000-0x220000 | FB1, the compositor's second buffer (#632) | `DISPLAY_FB1` |
| 0x220000-0x240000 | kernel spare: the hostile kpsram target at 0x220000, bring-up scratch at 0x230000 | `KERNEL_SPARE` |
| 0x240000-0x280000 | KCOLD, 256 KiB, one NAPOT region. Prepared, nothing moved (#743). | `KCOLD` |
| 0x280000-0x540000 | EXEC_ARENA, 2.75 MiB | `EXEC_ARENA` |
| 0x300000-0x500000 | EXEC_LINK, 16 places of 64 KiB, stride 128 KiB | `EXEC_LINK` |
| 0x540000-0x5C0000 | the #620 hole, unmapped and refused | `HOLE_START`, `HOLE_END` |
| 0x5C0000-0x1C00000 | DATA_ARENA (28 MB addressed since the ECC of #917, see `v3-memory-map.md`). It holds DATA_LINK at 0x600000-0x7F0000 (16 places). | `DATA_ARENA`, `DATA_LINK` |

Rules for the map:
- `KERNEL_PSRAM` = (0, 0x280000). It is 2.25 MiB of static kernel region plus KCOLD.
- The link windows start on 1 MiB boundaries (O2). They are the image ABI. Apps link to them, so they do not move without a relink of every app.
- The static region is kernel-owned and never reachable from U. The kernel checks this with `u_region_ok` and a PMP deny-all (§3).

## 2. Ownership domains

The allocator splits usable PSRAM into eight domains. `stats()` reports them (`v3/kcore/src/palloc/stats.rs`). They always add up: `kernel + apps + shm + hw + free + guard == usable`.

| Domain | Stats field | Holds | Who can reach it |
|---|---|---|---|
| Hole | `hole` | 0x540000-0x5C0000 | Nobody. MMU unmapped (row `map.nc-store` and the #620 hole), `u_region_ok` refuses it. |
| Reserved | `reserved` | `KERNEL_PSRAM`: K0 guard, FB0, FB1, spare, KCOLD | M only. U gets a PMP deny-all for these bytes (`u.deny.fb-*`, `hostile.alias.kpsram-*`). |
| Kernel | `kernel` | Kernel blocks in the arenas: `alloc_kernel`, `reserve`. Owner `KERNEL`. | M only. `grant` and `view` refuse any page of them. |
| Apps | `apps` | Per process: text, data, stack, heap | The owning process's U view only. |
| SHM | `shm` | Shared windows (#626) | Each viewer's view, once granted. Planned, see §7. |
| Hardware | `hw` | DMA buffers in the arenas | M and the engine that the kernel programs. U never. |
| Free | `free` | Unused pages | Nobody |
| Guard | `guard_bytes` | Unused pages next to a used one | Nobody |

Each app owns at most `OWNER_BLOCKS` = 4 blocks. Those are text, data, stack and heap. Apps never own kernel or hardware blocks.

## 3. Protection: hardware versus software

**Facts:**
- An MMU entry has no permission bits. It protects only by leaving a page unmapped (unverified; the identity map is built once at boot, `psram/map.rs`).
- No PMP entry is locked, so the PMP binds U only. M ignores PMP (unverified; `kcore/src/pmp.rs:3-5` says so, no badge row yet).
- APM UM bits cover CPU access to peripherals only. U can't program DMA, because it has no MMIO in its view. APM is locked before any U code (#622).
- DMA is not isolated by hardware on rev v1.0. The DMA_PMS block is not a fence (APM-560 and APM-885, cited in #741). A misprogrammed engine can reach any PSRAM or L2MEM. Span checks for DMA are software.
- PMP granularity is 128 B (#612). Blocks are 4 KB pages, so the granularity is met.
- PMA 6 makes the uncached alias read-only and non-cacheable for M. A stray uncached store traps (row `map.nc-store`, PASS).

**Protection matrix (#741 §2):**

| Domain | Hardware enforcement | Software policy | Badge rows |
|---|---|---|---|
| Kernel text | PMP: no U fetch | M writes are not blocked. M-mode W^X is software until a PMA R+X entry is proven (W2-c). | `kcold.mexec`, `kcold.mwx` (check-a, both harts) |
| Kernel data | PMP deny-all for U | Range, owner and kernel-bitmap checks | `u.deny.fb-*`, `hostile.alias.kpsram-*` |
| App text and data | PMP NAPOT R+X or R+W per hart view. Unowned guard pages fault. | Stack and heap split (`STACK_RESERVE`) | `psram.deny.other-*`, `psram.deny.exec-data` |
| Framebuffer | PMP: U has no entry | Display service only | `u.deny.fb-*`, `dma.policy` |
| DMA buffers | U cannot program DMA | Span checks, pinned blocks (§6) | `dma.policy` |
| SHM | One PMP entry per window | Revocation fence protocol (planned, #626) | revoke row (#626) |
| Hole | MMU unmapped, PMP deny-all | `u_region_ok` refuses it | #620 (0 bad words outside the hole) |
| Uncached alias | PMA 6, read-only for M | `u_region_ok` refuses it for U | `map.nc-store` |

**DMA limit (rev v1.0):** DMA is not a hardware boundary. The docs say so. Span checks (§6) are the only protection against a bad engine programming. This is a known gap, not a decision (no owner decision on DMA).

## 4. Allocator API (palloc, W1-a, in tree)

Constants (`palloc.rs`):
- `OWNERS` = 16 app owners.
- `KERNEL` = 16, the kernel's owner id. It is never a process.
- `KERNEL_BLOCKS` = 16, the kernel's own block slots. Apps cannot use them.
- `OWNER_BLOCKS` = 4 per app. `APP_BLOCKS` = 64. `BLOCKS` = 80, which fits the 8-bit handle.
- `PAGE` = 4 KB. `GUARD` = one page.

Block types:
- `Kind`: `Exec` (U gets R+X) or `Data` (U gets R+W). Never both.
- `Purpose`: `AppText`, `AppData`, `AppStack`, `AppHeap`, `Shm`, `Framebuffer`, `DmaBuf`, `KernelData`, `KernelText`, `Bench`. A purpose must fit its kind (`Purpose::fits`).
- `Life`: `Process`, `Service`, `Boot`.
- `Block`: `off`, `len`, `kind`, `owner`, `req`, `purpose`, `life`. `len - req` is alignment waste.

Calls:
- `configure(exec, data)`: refuses arenas that overlap `KERNEL_PSRAM`, the hole, or each other.
- `set_quota(owner, bytes)`: apps only. `KERNEL` has no quota.
- `alloc(owner, kind, len, scrub)` and `alloc_with`: first fit, size-aligned, guarded.
- `alloc_kernel(...)`: owner `KERNEL`, no quota, its own slots.
- `reserve(kind, off, req, purpose, life, scrub)`: a fixed place. Used for the static region and bring-up.
- `free_kernel(h, scrub)` and `kernel_block(h)`. Kernel blocks are never in a PMP view, so they free without the fence.
- `alloc_at(...)`: a link place. It refuses a place that is held or within `GUARD` of a live block.
- `grant`, `free`, `revoke`, `release_owner`, `blocks`: as before. `grant` and `view` refuse any kernel page (the kernel bitmap).
- `stats()`: returns `Stats` with the eight domains, `largest_free`, `align_waste`, `guard_bytes`, and the peaks `peak_total`, `peak_kernel` and `peak_owner[]`.

Planned diagnostics (W1-d, not yet done):
- The console `mem` reply gets one psram line: detected, usable, reserved, kernel, apps, shm, hw, free, largest, align_waste, guard, peak.
- `memproc` gets `peak=`.
- Perf names `mem.psram_largest_free` and `mem.psram_align_waste` in `v3/perf/targets.toml`. No budget gates (§9).
- MEMINFO `psram_free` is filled in (W3-a). No ABI change.

## 5. Allocation rules

- **Zeroing.** A block is zeroed when it is freed. A page is never granted dirty. Zeroing is lazy, through `CachedZero`. It writes back, invalidates both ICaches and fails closed (#621 193 PASS, #664 209 PASS).
- **Reap fence.** A block is freed only after every hart that held it acknowledges dropping the view and reloading its PMP (#664). A grant that was never acknowledged keeps the block.
- **Kernel blocks** use the kernel bitmap. `grant` and `view` refuse them, so no U view can carry a kernel page, even if a bug reaches `alloc`.
- **Guards.** Live blocks are at least `GUARD` apart, whoever owns them. Per-owner guards are part of D1 (§8), not adopted.
- **Link places.** Only `alloc_at` places a block there. First fit never does, and never puts a block within `GUARD` of a window.
- **Aliases.** The only U address of a block is its cached alias (`u_region`). The uncached alias is never in a U region.

## 6. DMA rules for PSRAM buffers

- A PSRAM DMA buffer is a whole palloc block, or a 128 B-aligned slice whose length is a multiple of 128 B. Source: `gdma_ll.h:61` says PSRAM bursts are at most 128 B (IDF 6.1; no badge row yet). The FB uses `FB_ALIGN` = 128 B (`dma.rs`).
- A block must not be freed while an engine still reads or writes it. No pin mechanism is adopted yet. The scan-out and the 2D-DMA work (#689, #632) decide it. Open.
- SD transfers bounce through an internal-RAM DMA buffer and never write PSRAM directly. SDMMC direct-to-PSRAM flipped bits on v2 (#94, #121).
- The framebuffer path writes back before scan-out (`fb_writeback`, #689 audit). The row-exact write-back is open (#689 L3).
- The L2 mode switch to 128 B lines runs before `psram::up`. Its invalidate-all would discard a painted framebuffer (#689).

## 7. Large apps (planned, not in tree)

O2 and O3 set the design. Nothing here is built yet. The order is in §10.

**Groups.** A group is 2^k consecutive places. Its first index is divisible by 2^k. The block is 2^k x 64 KiB. Text and data share the index and the length. The other places of the group are held, so `alloc_at` refuses them. Needs a header word and an ABI bump (a later issue).

**Places.** Places 0-7 hold core and small apps. Places 8-15 hold groups: one group of 8, or two groups of 4 (O4).

**Ceiling.** 512 KiB per code block and per data block (O3). Revisit only with a measured need.

**Heaps.** Heap blocks come from first-fit data slots (0x800000 upward, 8 MiB NAPOT slots). A manifest grant asks for a bigger heap. The SD default is 1 MiB. A manifest can ask for more, up to a kernel cap, which the user sees at install (O5). #750: the cap is `manifest::HEAP_GRANT_MAX` (8 MiB since #755); a grant above the 1 MiB default gets a heap block (the grant rounded up to a power of two, at least 1 MiB, `OWNER_BLOCKS` slot 3, one PMP entry ordered by address in the view); without one the heap stays in the data place. #755 splits the band by origin, and #917 (ECC leaves 28 MiB) re-cut it: SD heap blocks only in 0x100_0000..0x1C0_0000 (one 8 MiB block, `SD_HEAP_MAX`, or a 4 MiB block and smaller ones), system heap blocks only in 0x80_0000 up to a guard below it (one 4 MiB block, `SYS_HEAP_MAX`, and smaller ones), so SD apps never take system heap room; an SD start that does not fit its half is refused (`HeapBudget`). **System services (#770):** a service whose scalable memory does not fit its fixed data place (net: socket buffers, frame rings) asks for a grant of 64 KiB or more (`manifest::SVC_HEAP_BLOCK_MIN`) and gets a block of its own, the grant rounded up to a power of two (`manifest::service_heap_block`, `heap::block_len_for(heap_max, svc)`), one NAPOT entry, first-fit in the system half; text, data and heap are three PMP entries, leaving room for four shared-memory windows. Core apps keep their in-place heap up to 1 MiB (`home-app` asks 256 KiB), and below 64 KiB a service heap stays in place.

**DOOM** is the first large app (#741 plan, from the v2 ELF): exec image 293,862 B, data 305,400 B, heap about 6.8 MB. It needs a 512 KiB text block, a 512 KiB data block and an 8 MiB heap block.

**SHM (#626, W2-a).** The allocator gets a multi-viewer primitive: exposure per (slot, viewer, hart), and `unreachable()` requires every viewer's acknowledgement. #626 owns the SHM object, handles, syscalls and revoke, and uses PMP entries 4-7. Today `unreachable()` checks only the block owner (`palloc.rs:490`, #741 plan), so a second viewer would sit outside the fence.

**Cold kernel code (#793, W2-c).** `.kcold.entry` and `.kcold.text` input sections (output `.text.kcold`) are linked at KCOLD (0x240000..0x280000, cached alias 0x48240000, one 256 KiB NAPOT region; `kernel/link-esp32p4.ld` places it, empty today, so every image is byte-identical to before). Decided 2026-12-09 (main, #793):
- **One byte source: the booted slot's flash.** build.sh dumps `.text.kcold` into a blob (`tools/kcold_pack.py`, format `kcore::kcold`: a 256-byte header with the entry table and a SHA-256 over header and body, then the body) and puts it at slot offset `kcold::SLOT_OFFSET` (0x4_0000, right after the kernel's ESP image and below the bundle at `sysimg::BUNDLE_OFFSET` 0x9_0000, so the blob has 320 KiB of slot room; the 6 MiB slot since #734). The kernel image carries a 48-byte descriptor (section `.lichen.kcold`: magic, blob length, SHA-256 of the blob), patched in after the link because the hash is of code linked against that image; all zero means no cold code. At boot the kernel reads the blob, checks it against the descriptor and `kcold::parse`, copies the body into KCOLD while the region is still writable (the PSRAM entry is RWX), verifies the copy, writes back the cache, `fence.i`, and only then programs the R+X entry on both harts (`pma::kcold_entry`). After that an M-mode store into KCOLD faults.
- **No console upload of M-executable code, no second path.** A load-ram image has no slot: its cold code stays resident, KCOLD is "not installed" (boot line says so), and every trampoline call returns ENOTREADY (`kcold::Table::addr` is None). `tools/check_image.py` refuses a non-empty `.text.kcold` in an image that cannot boot from a slot blob. c6-dev becomes a slot-boot profile, flashed to kernel_a, with the prod window (0x4FF3ABD0) as its limit instead of the load-ram limit.
- **Calls go through one table.** Resident code reaches KCOLD only through `Table::addr(id)` (ids = `__kcold_entry_<n>` symbols, numbered without gaps); cold code may call resident code directly. A call before install, or after `fail_closed`, fails safely.
- **PMA ordering (decided, main 12-09).** The lowest matching entry wins, so the R+X entry needs a lower index than the RWX PSRAM entry it carves out of. The broad PSRAM entry now sits at index 7 and index 2 (`pma::KCOLD_INDEX`) is reserved and must be free before the kernel programs (`programmable`); the lock is one CSR write per hart (`pma::kcold_lock`), and every other entry keeps its index. A host test pins the layout. Each hart writes its own entry and runs its own `fence.i` (the L1 ICache is per core).
- **First tenants** (cold paths only): c6mgr's writer path and the ROM-loader framing (c6-dev, about 30 KB), the bundle verify and load path (prod). The blob is verified with the resident SHA-256, so the hash code itself cannot move.
- **Order of work (main 12-09):** (1) the probe, in check-b: stub copy, cache write-back, both L1 ICaches dropped, PMA lock, call through the table, on both harts (`kcold.copy`, `kcold.mexec`, `kcold.mwx`, `kcold.unlock`; `u.deny.kcold-*`, `u.deny.jump-kcold` on both cores' U views); proved on the badge before anything else moves. (2) The boot install from the slot blob. (3) Tenants as per-function `#[link_section = ".text.kcold"]` + `#[inline(never)]` behind one macro (not a cold crate: release builds use fat LTO, so a crate's objects merge into one); resident code reaches a cold function only through the table, which `check_image` enforces on the instructions.
- **Status (12-09):** done and proved on the badge: the probe (both harts, `kcold.mexec`/`kcold.mwx`), the boot install (`kernel/src/kcold.rs`: descriptor, header plan, body read straight into the writable region, write-back, both hashes over the uncached alias, lock on core 0 then core 1 by `OP_KLOCK`, table), `kcold_fn!` (per-function `.kcold.entry` and a resident trampoline that returns `NotReady` before the install), the `check_image` call scan (`tools/kcold_scan.py`, jal/c.jal/c.j and lui/auipc+jalr into KCOLD from outside `.text.kcold`; failing fixtures in `tools/test_kcold_scan.py`), and `build.sh` (blob, descriptor patch, the ELF stripped of `.text.kcold` for the image, `kernel-<profile>.slot.bin`). The slot-boot profile today is `kcold-bench` (prod plus the install and one entry, `ping`): F1 on the badge printed `kcold: installed, 12 bytes, 1 entries, locked R+X on both cores, call ok`, and a one-bit-flipped blob printed `kcold: refused (SHA-256 of the placed code differs), cold calls answer ENOTREADY` and the kernel still booted. The install costs about 3.2 KiB of resident LOAD (prod 0x4ff38cb0 -> kcold-bench 0x4ff39900), which is why it is not in prod or c6-dev until their first tenants move out. The bundle's room now ends at the blob (`sysbundle.BUNDLE_END_MAX`, `svc` room).

- **The tier rule (#852, 12-11).** LOAD holds the resident core: what must run before the install or with it refused (traps, scheduler, IPC, PMP, the mailbox, the console and diag, health and bootstate, clock, PSRAM and cache, the install itself, per-pass input routing). Everything else in a slot-booted image is cold. Every flash-only image is a kcold profile (`check_image` fails one past the RAM-download bound without it); the load-ram images (check halves, probe, health-bench, compositor-bench) have no slot and keep their code resident. Boot order: core 1 up, the install, then the display bring-up (cold), so a refused install leaves the console and no display. New non-hot kernel code goes in a module named `cold` (any depth), reached from its file's `kcold_fn!` entry; `kernel/build.rs` `cold_globs` places such modules and the crates they draw with, one group per tenant. `tools/stack_depth.py` charges an entry on the paths that call its trampoline (`__kcold_tramp_<n>`), globally when the trampoline is missing or its address is taken. `tools/check_image.py` also refuses resident code that builds a cold function's address (a `core::fmt` formatter pulled cold by a crate-name glob would be called before the install), and prints each image's LOAD headroom, warning under 16 KiB (flash-only) or 4 KiB (load-ram).

## 8. Deferred, with reasons

| Item | Why deferred |
|---|---|
| **D1. One pool, kind per block** (with per-owner guards) | It gives up "a page never changes kind" by layout. The fence, zeroing and tests would have to carry that rule. Capacity gain (about 12 to 25 x 1 MB) has no measured need yet. |
| **D2. Framebuffers in the pool** | It moves `u.deny.fb-*` and the display path. Wait for double buffering and the GUI (#632). |
| Chunked zeroing in the reaper | It needs measurement M-3: zeroing 1 MB and 16 MB under scan-out. |
| A separate stack block | The software bound `STACK_RESERVE` is enough for now. |
| Migrating cold code into KCOLD | The slot blob and its installer (#793 W2-c). |
| Giving back the hole | It needs soak M-6. The hole is the chip's marginal band (§10 D3). |
| DMA from app memory | #622 rule 2 forbids it until the GUI design asks for it. |

## 9. Decisions

Owner decisions (latest wins; they supersede the builder's calls the issue body listed for O2 and O3):

- **O1 (2026-12-07): hybrid map.** The design does not replace the fixed map. It keeps a deterministic, auditable physical map. Allocation is dynamic inside each region. Permanent kernel memory and hardware buffers sit at the start of PSRAM. Apps, IPC, filesystem caches and driver buffers are dynamic.
- **O2 (2026-12-07): large apps use aligned multi-place groups** (§7). Both link windows start on 1 MiB boundaries. KCOLD is 256 KiB at 0x240000. KERNEL_PSRAM = (0, 0x280000).
- **O3 (2026-12-07): ceiling 512 KiB per code and data block.** No TOR blocks, no per-owner guards. Revisit only with a measured need.
- **O4 (2026-12-07): places 0-7 hold core and small apps; places 8-15 hold groups.**
- **O5 (2026-12-07): heaps come through a manifest grant.** The SD default is 1 MiB. A manifest may ask for more, up to a kernel cap shown at install. **Open:** cap value.
- **DMA: no decision.** The chip cannot isolate DMA masters (§3). The docs say so.
- **The 4 MB KERNEL quota is dropped.** No budgets. The kernel uses no quota. Reporting uses `stats()`, not a limit.

Decisions still open for the owner:
- Cap value for O5 heap grants.
- Whether an exec class above 64 KiB is planned (groups answer it, O2).

## 10. Order and waves

Status at `33858bdc`:
- Done in tree: the static-first map and link places (#748, including the KCOLD constant); the palloc kernel owner, purpose, life, `req`, kernel bitmap, `reserve` and `stats()` (W1-a, #742).
- Open: W1-b `kcold_entry` planner; W1-d console psram line and `memproc peak=`; W2-a SHM fence (Opus); W2-b `.text.kcold` assert and call scan (after #740); W2-c `kcold.mexec` and `kcold.mwx` rows (after #628); W3-a MEMINFO `psram_free` (after #625); W3-b hostile rows for kernel blocks and SHM alias bypass (after #626).
- Relocation: done in #748. The map is the one relink.

Next steps after this doc:
1. Groups (ABI bump, `link_slot(i, k)`, Book, build.sh `papp name place [k]`).
2. Heap block and manifest grant (Pcb heap region, `sbrk`, `OWNER_BLOCKS` slot 3, manifest `heap_max`).
3. DOOM port on top of 1 and 2.

`docs/v3-memory-map.md` is updated after #740 lands.

## 11. Measurements still needed

These gate the deferred items. Each runs as a RAM-only `load-ram` at 360/120 MHz.

| # | What | Gates |
|---|---|---|
| M-3 | Zero 1 MB and 16 MB: CPU cached (64 and 128 B lines) and AXI-GDMA fill, idle and under scan-out. Record the longest core-0 gap. | Chunk size for zeroing |
| M-6 | Hole soak, 1 h, cached and DMA writes over 0x500000-0x700000 with scan-out on. 0 bad words required. | Giving the hole back (D3) |
| M-7 | Shared L1 DCache. Core 1 leaves a dirty 4 KB cached buffer. Core 0 writes back and reads through the uncached alias. | Core-0-only cache maintenance (the reaper). **Open:** the reap fence and `mailbox.coherence` are cited as met, but M-7 is not yet recorded. |

Display measurements (scan-out headroom, flip mode, copy rates) belong to #689 and #632. They are not repeated here.

The flip mode is settled (#632). M-4 ruled out rewriting SAR while RELOAD mode runs: the DW-GDMA refuses a channel-register write while the channel is enabled (`slvif_wronchen_err`), and it comes back to core 0 as a store access fault. The shipped mechanism is list mode over a ring of items in FB0's slack. The engine fetches each item from memory at a frame's end and leaves it valid (bench ac783b6a), so a flip rewrites the items' source in memory and lands when the live SAR is in the new buffer. No channel-register write and no per-frame interrupt are needed.

## 12. Baselines

| Metric | Value | Source |
|---|---|---|
| PSRAM seq read / write / copy at 64 B line | 111 / 76 / 47 MB/s | #648 C1 |
| The same at 128 B line | 181 / 107 / 70 MB/s | #648 C4 |
| Scan-out read load | 64.7 MB/s at 62.45 Hz | #689 audit |
| Scan-out underruns | 0 | #689 target |
| Hole bad words outside the hole | 0 of 8,257,536 | #620 |
| Cached flips at 200 MHz inside the hole | 16 of 17 | #648 C3 |
| `mem.psram_largest_free`, `mem.psram_align_waste` | new, not yet reported | W1-d |

## 13. Why the hole stays

The band 0x54-0x64 is where the die is marginal. At 200 MHz, 16 of 17 cached flips fell there (#648 C3). The margin at 120 MHz is not measured. Keeping the hole costs 512 KB, 1.6 % of the chip, and no link-window capacity (the link windows sit outside it). Giving it back needs M-6. The owner has not asked for it.
