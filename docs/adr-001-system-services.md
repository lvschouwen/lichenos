# ADR-001: System services as U-mode processes (option D)

Status: accepted. Direction decided by the owner on 2026-12-08 (#630); the open questions were answered the same day (§9).

## 1. Context

The #740 window is 236,496 B. impl-630k measured the release build with LTO: prod with the SD driver only is 168,480 B, and with the fs service it is 259,456 B. The fs part is about 91 KB (hadris_fat 27, hadris_fat_raw 15, lichen_fs 12, fssvc 6). gfx and net would hit the same wall.

## 2. Decision

- The kernel stays a small microkernel in internal SRAM.
- fs, gfx and net run as protected U-mode **system processes** on core 1, with their memory in PSRAM. They load from trusted system images in flash.
- fs reaches the card only through a narrow kernel block-device interface.
- System origin is not privilege. Every right a system process holds comes from a kernel table, is held explicitly, and is bounded. It never follows from `Origin::System` alone.
- This reuses IPC, handles, shm (#626), the #634 ELF reader and process manager, and palloc.

"Trusted" means integrity-checked against a SHA-256 compiled into the kernel, not authenticated. eFuses and Secure Boot stay out of scope.

## 3. Where system images live

**Decided (Q1): a bundle inside each kernel slot, after the kernel image.**
- `kernel_a` and `kernel_b` are 2 MB each. The kernel is at most 236,496 B. The bundle starts at slot offset 0x40000, which is 64 KiB aligned.
- The bundle holds the fs, gfx and net images and the four core apps (#711). Each is an SDK-style ELF that the #634 reader parses. One change: today the reader accepts SD places only (`elf::sd_place_of`), so it must also accept the system link window (Q2), for table images only.
- The kernel image carries `SYSTEM_IMAGES`, one entry per image: name, offset, length, SHA-256, role (`Service(id)` or `CoreApp`), link place, caps, limits and restart policy.
- An image's `.lichen.manifest` must equal its table entry, or the image is refused. Rights come from the table, never from the manifest.
- The stage's SHA covers only the ESP image, so the kernel verifies each bundle image itself.

**What this means for A/B (#640):**
- The kernel and its services update as one unit, with no version skew. The updater writes both into the inactive slot.
- A bad bundle leaves the services down, so GOOD is never written and the trial rolls back to the other slot and its own bundle.
- GOOD (`bootstate::confirm_good`) requires every `Service` role to be registered and alive for 10 s. An fs process that reports "no card" counts as alive.
- SD apps still update without a kernel change (#640). `LAYOUT_ID` stays 1.

## 4. Boot order

1. The stage verifies the slot's ESP image and hands over BootInfo, which says which slot booted (`bootinfo.slot`).
2. On core 0, as today: PMA, clock, PSRAM, the APM seal, the display scan-out, core 1 up, and the degraded gate (#682). A degraded boot starts nothing that follows.
3. **Services.** For each `Service` entry in table order (gfx, fs, net), the kernel:
   - reads the image from the booted slot over SPI1 (`flash.rs`: at most 20 MHz, 1-1-1, 64 B per transaction);
   - verifies its SHA-256;
   - places, loads and views it through the reaper (`reaper::prepare`);
   - binds the service id to the process (§5.1);
   - starts it on core 1.

   A failed image is logged and skipped. The boot goes on.
4. **Core apps** start the same way.
5. **SD apps** start only through the process manager, after fs answers.

No service waits for fs or the card. gfx needs its framebuffer and shm, net the C6 link and the system service, and fs starts with the card absent (CARD: ENODEV).

Boot-time cost (estimate): 1 to 2 MB/s effective over SPI1, so about 0.1 s for fs and 0.2 to 0.4 s for all images. SHA-256 in software is about 10 ms per 100 KB.

## 5. The kernel's interfaces to system processes

### 5.1 Service binding

Today `SVC_CONNECT(id)` reaches only in-kernel services (`kernel/src/ipc.rs` `Svc`, #757's `Pair`). **Delta:** a router binding `id -> (place, generation)`, set only by the kernel when it starts the role's process. The kernel creates the endpoint and passes its receive handle in the first argument (a0: a handle value carries a generation, so it is not a constant slot). A client's `SVC_CONNECT` becomes a connection to it, with the existing queueing and `PEER_CLOSED` notices. No syscall claims a service id.

**Caller identity:** `IpcDesc` attests `out_pid` and `out_caps`, not origin. **Delta:** a `recv` flag for `Origin::System` from the caller's grant, replacing fs's `origin(pid)` place guess. The per-app scope `/lichen/apps/<id>` is #634 inc2's.

### 5.2 Block device (fs only)

**Decision (owner 2026-12-09, #630): the block device is a kernel IPC service, `svc::id::BLK` = 8 (`abi::svc::blk`, `kcore::blksvc`), not a handle.** It follows the DISPLAY pattern (#790): the router binds the service in the kernel, the id is in no `SD_SERVICES` mask, and the service itself accepts only the process the supervisor runs in role `Service(FS)` (the connection's kernel-attested pid; EPERM for anyone else), whatever a manifest says. It needs no new handle kind, syscall or ABI-table row, and it inherits the router's end-of-process, timeout and EPIPE handling. The first sketch (a `Blk` handle used through `HANDLE_USE`) is dropped.

| Op | Arguments | Result |
|---|---|---|
| INFO | none | state (absent, probing, ready, failed), card generation, sector count, read-only |
| READ | gen, lba (u64), part | one 128-byte part of the sector; part 0 reads the card into the kernel's buffer |
| WRITE | gen, lba, part, 128 bytes | stages a part; the last part writes the sector to the card |
| RUN_READ, RUN_WRITE | gen, lba, count (1 to 32), addr | a run of sectors with one card command, copied by the kernel to or from `addr` in fs's own data memory (#830) |
| FLUSH | gen | ok |
| RESET | gen | the card is probed again from CMD0; accepted only in `Failed`, once per 5 s, 16 times per boot |

A sector crosses in four messages (`MSG_MAX` is 256), in order, through the one 512-byte buffer; a part out of order or for another sector is EINVAL, and a write that is not complete never reaches the card. **Bounds** (checked in `kcore::blksvc`, host-tested): a stale `gen` is ESTALE; `lba >= sector_count` is ERANGE; a write to a read-only card is EROFS; no card is ENODEV, a card coming up EAGAIN; two device faults in a row make the card `Failed` (EIO without touching the hardware) until RESET.

**DMA ownership:**
- SDMMC DMA targets only the kernel's internal-RAM `BOUNCE` (16 KB, one run of 32 sectors, #830) and `TABLE` (64 B), checked by the DMA map, never PSRAM (#121, psram §6). No DMA reads or writes fs's memory (#622 rule 2).
- A run's `addr` (#830) is used within that one call and never kept. It is judged like the sound output's (`kcore::sndout`): on a 64-byte line and wholly inside one data block that the allocator's book gives to the fs process that runs now; EFAULT otherwise. fs's index and pid are forgotten in the step that ends the process, before its memory can be anyone else's.
- Since #830 fs keeps the 24 sectors it read last one by one (`fs::blkclient`), because both file systems read the same few over and over: the list of 64 apps took 1,962 sector reads and takes 12. A copy only answers while the card itself did so in the last second, a write forgets it, and a mount, a check and any failure begin without copies.
- fs sends every transfer as a run through one 16 KB block in its statics (#830). Sectors that are read one after another come together, up to the next multiple of 8, and LittleFS's look at what it just wrote comes with one command; what the block still holds answers by the rule of the copies. A file of 1 MB cost 16,693 messages to write and 8,764 to read on the system volume and takes 583 and 390; on the bulk volume 38,940 and 8,192 became 9,735 and 258. The bulk volume's writes stay small because FAT writes each piece it is given at once, and an app's pieces are 224 bytes.
- **A mount belongs to one card.** Its device names the generation of the card that was up when it was attached, in every request, and is refused for good once another one is there. What such a mount still had to write is lost with its card and never lands on the next one.
- **The card's programming time is not core 0's (#830).** RUN_WRITE is a held call: the data phase runs in it, and the answer comes from the service's poll, which asks the card (CMD13) once per serve pass until it is done, for at most 0.5 s. The C6's slot goes on in between; the card takes no other transfer until then. A caller that times out or ends takes only the answer away, never the look at the card.
- Four round trips per sector were slow (about 0.65 MB/s reading, 0.08 MB/s writing, #830): that is what the runs are for. They need no shm grant, because the block is fs's own.

**Arbitration:** the SDMMC host is claimed once per boot. Slot 1 is the C6 SDIO link (#722). The kernel serializes slot 0 and slot 1 transactions, and fs never sees slot 1.

### 5.3 net and gfx

**net** gets a `Netif` service shaped like BLK (TX, RX, link state, MAC). Frames up to 1514 B ride an shm ring because `MSG_MAX` is 256. The C6 transport stays in the kernel under the same DMA rule.

**gfx:** see Q5.

## 6. System process versus ordinary app

| | System process | Ordinary app (core app or SD app) |
|---|---|---|
| Start | Kernel only, from `SYSTEM_IMAGES`, at boot | Process manager (`proc SPAWN`) |
| Kill | No process may kill it (proc KILL returns EPERM) | Its parent or the process manager |
| Rights | Exactly its table entry. The device services (`BLK`, `Netif`) answer their role's process only. | `effective_caps` and `effective_limits`, cut to `SD_CEILING` for SD |
| Recovery | The kernel re-verifies the image and restarts it with backoff (1, 4, 16 s), at most 3 times, then marks it failed for this boot (clients get EPIPE). Once the boot's GOOD is written, five minutes of running give the 3 restarts back (#965). A new generation invalidates old connections and handles. | Ended and reaped. No restart. |
| Resources | Fixed limits from the table (heap, shm, handles, CPU share). Not charged to any app. | Manifest, cut to its origin's ceiling |
| PMP | The app view (text R+X, data R+W, shm windows 4-7). No MMIO, kernel PSRAM or FB (except Q5). APM stays sealed. | The same |
| Place | Its own link addresses (Q2) | Places 0-2 (core apps), SD places |

## 7. What stays in the kernel

Scheduler, process table, reaper and loader; PMP, PMA, APM and palloc; the IPC router, handles, shm and notifications; irq, timers and the watchdog; every driver that programs a DMA engine (SDMMC, DSI and panel scan-out, PPA and 2D-DMA, the C6 link and `c6mgr`); the SPI1 flash driver and bootstate; input, console and diag; a minimal text screen for a degraded boot or a panic; and, for now, the system service (Q4). fssvc with lichen-fs and hadris, the compositor and the network stack leave.

## 8. Security invariants, each with its test

1. A bundle image whose SHA-256 differs from `SYSTEM_IMAGES` never runs. *Badge row: a flipped byte in the fs image means fs is not started, and gfx and the core apps still start.*
2. Role and rights come only from the kernel table. An SD ELF that copies a service's name or manifest gets `Origin::Sd` and the SD ceiling. *Host test in `grant.rs` and `procman`.*
3. Only the process in role `Service(FS)` may use BLK (EPERM for any other pid, whatever its manifest mask). *Host test `only_the_fs_process_may_use_it`; a hostile badge row is a later increment.*
4. Block bounds: lba or count overflow, an out-of-range lba, count 0 or above `BLK_MAX`, a buffer outside the caller, and a stale generation are each refused, and nothing reaches the card. *proptest or fuzz in `kcore` blksvc.*
5. No DMA descriptor points outside kernel internal-RAM buffers. *`dma.policy` row, extended with SDMMC and Netif cases.*
6. No process can bind a service id. `SVC_CONNECT(FS)` reaches only the kernel-bound endpoint. *Host test in the router: an app endpoint never answers a service connect.*
7. A system process's view has no MMIO, no kernel PSRAM and no FB, except gfx's buffer under Q5. *Existing `u.deny.*` and `psram.deny.*` rows, run with a service as the probing process.*
8. Each service holds exactly its table's caps. fs has no `POWER`, `UPDATE`, `RADIO_TX` or `SETTINGS_READ_SECRET`. *Host test over `SYSTEM_IMAGES`.*
9. The boot needs neither a card nor fs. *Badge row: boot with no card and with a corrupt fs image, then confirm `kernel ready`, gfx up and the core apps up.*
10. A crashing service ends only itself: it restarts at most 3 times, then its clients get EPIPE and the kernel stays up. *Check-b row with a rogue service image.*
11. fs gives whole-card access only to connections attested `Origin::System`. SD connections get nothing until the #634 scope exists. A failure of one handle never tears down the mount. *These are the rev-630 security MEDIUMs, fixed in wip `adfc343b`: carry them over. fssvc host tests.*
12. The kernel never waits on a U service. Every kernel-to-service path is asynchronous or has a timeout. *Code review, plus a check-b row with a hung service.*

## 9. Owner decisions (2026-12-08)

| # | Question | Decision |
|---|---|---|
| Q1 | Where system images live | **A bundle inside each kernel slot** (§3). It updates atomically with the kernel and A/B rolls it back, so a broken fs never strands SD updates (#640). |
| Q2 | Service link addresses | **A system link window** in the arena gaps outside the app link windows: exec 0x280000-0x300000 (512 KiB), data 0x5C0000-0x600000 (256 KiB). Services are built with the kernel, so this is not app ABI, and app places 8-15 stay free for DOOM-class groups. |
| Q3 | Process slots | **Raise `MAX_PROCS` to 16** (= `LINK_PLACES`), after measuring the SRAM per slot (bounce, `Pcb`, handle and IPC tables). |
| Q4 | The system service (#757) | **Stays in the kernel for now.** It owns the sysdata flash writes and power. Measure its SRAM, and move it out when the window needs the room. |
| Q5 | gfx framebuffer access | **One PMP window for the gfx process, onto the back buffer only (#790: a TOR pair, windows 2 and 3 of its view, covering exactly the frame and not the ring slack).** The kernel flips and re-points the window once scan-out has taken the new front. `u.deny.fb-*` stays true for every other process, and app surfaces reach gfx as shm (#626). **No DMA from app memory**: #622 rule 2 stands, and the kernel never points PPA or 2D-DMA at app or service memory. |
| Q6 | Services on a load-ram boot | **None.** A load-ram boot has no slot and starts no system images. Bench images that need a service link it in for the bench build only. |

### Q2 amendment: eight size-class places (#789, owner 2026-12-08)

The uniform four-place layout of #782 held the bench stand-ins but not the planned services (measured on #787: the fs engine alone is about 68 KB of text, smoltcp 58 KB). Q2 is amended:
- **Eight places from a const table** (`palloc::SYS_TABLE`), each a text and a data size class of its own, every region a power of two aligned to its size, at least `GUARD` from every other region and from the app windows (a const-fn assert over all pairs).
- **Text:** seven places in the Q2 window (S0 128 KiB for fs, S1 and S2 64 KiB, S3 32 KiB, S4 to S6 16 KiB) and **one outside it**: S7, 128 KiB for net, at 0x520000-0x540000 in the exec tail. The app windows' last 1 MB group block ends at 0x500000, so S7 cannot start there; 0x520000 is the only 128 KiB-aligned start with a guard clear of it, and it abuts the #620 hole. The rest of the tail stays unassigned. A bigger net place would need a 256 KiB region at 0x500000, which has no guard below it, so net outgrowing 128 KiB would need another map decision.
- **Data:** in 0x5C0000-0x600000, 64 KiB for S0 (#840), 32 KiB for S1 and S2, 8 KiB for S3 to S7 (addresses in `palloc::SYS_TABLE`; S7 and the others moved with #840). `.data` and `.bss` only: a service's heap and stack come from grants, so net's socket buffers must be heap, never statics (#770).
- **Redrawn by #960 (2026-12-23): six places.** fs with its card check is over 128 KiB of text, and a region is a power of two, so S0 has 256 KiB. That took the room of the 64 KiB S2 and one 16 KiB place, which no image used. The places are now S0 fs, S1 gfx (0x2D0000), S2 rng, S3 and S4 for the bench's stand-ins, S5 net; the numbers in the lines around this one are those of #789. Data: S0 has 128 KiB (about 45 KB of statics; the stack under a request is bounded at 24 KB and nothing guards its bottom), which took the free 32 KiB and one 8 KiB region, so gfx is at 0x5E8000, rng at 0x5E2000, S3 and S4 at 0x5F2000 and 0x5F6000, net where it was. **What is left:** the window has no place of 64 KiB or more. The Bluetooth host (#873) will need one of 128 KiB, or 256 KiB with pairing (measured: about 60 KB of code and constants without our own service code, 130 to 140 KB with pairing). App places 4 to 7 (0x380000 to 0x400000) are free today, core apps use 0 to 3 and SD apps 8 to 15, and can be joined for it; nothing is reserved yet.
- **S0 and kcold:** S0 starts at 0x280000, exactly at the top of kernel PSRAM. That is the single const-assert exception to "no link place within `GUARD` of kernel PSRAM", and it is the same abutment first-fit exec blocks already have at the exec arena's base: no U view maps kcold, so a U access that ran below S0's start faults in the PMP. App places stay strict (`image::psram_place`). Moving S0 would cost a size class (no other 128 KiB-aligned start leaves two 64 KiB places their guards).
- **First-fit exec** keeps 120 KiB (0x501000-0x51F000, largest block 32 KiB); no production caller allocates exec by first-fit (every process text is `alloc_at`); the bring-up rows and tests ask for single pages.
- **Reader and loader:** `Slot` carries `len` (text, also the header's place-len word) and `data_len`; the ELF reader, `validate` (heap start at least `STACK_RESERVE` below the data region's top), the reaper (blocks, quota, in-place heap) and the loader (initial sp) use each place's own sizes.

### Consequences of these decisions
- `confirm_good` (§3) is meaningful only for a flash boot, because load-ram has no services to wait for.
- #634 inc2 widens the ELF reader for the system window (Q2), raises `MAX_PROCS` to 16 (Q3), and adds the bundle reader for the booted slot (Q1).
- gfx surface mapping is limited to the shm windows left after the FB window. **Deviation (#790): two at a time, not three.** The framebuffers sit on 64 KB pages, not at multiples of their size, so a NAPOT entry cannot name one; a TOR pair takes two window entries, and with text, data, a stack block and a heap block already using four of the eight, two shm windows remain (`kcore/src/pmp.rs`, `the_gfx_view_budget_closes_with_two_client_windows`). gfx therefore maps the surfaces a compose needs two at a time and paints in passes (`Compositor::compose_pass`). A heapless gfx would free one more entry. #632 inc2 measures how often it has to remap.

## 10. #630: the fs system process (implementation notes, 2026-12-09)

- **The block interface is a router service** (§5.2, decided by the owner 2026-12-09): `svc::id::BLK` = 8, a sector in 4 parts of 128 bytes through the kernel's `BOUNCE`; see `docs/abi.md`. Invariant 3 reads "only the fs process may use BLK" (host test `only_the_fs_process_may_use_it`), invariant 4's bounds are `bounds_never_reach_the_card` and `a_stale_generation_is_refused_before_any_hardware`.
- **The kernel holds the driver as cold code.** The prod window had about 1.1 KB left under the load-ram bound. The SD driver, the host core's transfer path and the service are linked into KCOLD (#793): `kernel/build.rs` adds input-section globs for `sdmmc`, `sdcard`, `blksvc`, `prod::blkdrv` and `svc::blk` to the cold rule, and the resident shims (`prod/blk.rs`, a path no glob matches) reach them through ONE `kcold_fn!` entry, `__kcold_entry_2`, with three asks (call, closed, poll). Cold code is about 12 KB; the resident cost is about 0.5 KB. Before the cold code is installed (a load-ram boot, a refused blob) the service answers ENODEV and the card is never probed: no card is a state. Prod ends at 0x4FF39FE0, 32 B under 0x4FF3A000 and 3,056 B under the #740 window's top 0x4FF3ABD0: `check_image.py --flash-only` (owner decision, #630) holds slot-booted and flashed images to the window, and #777's bound to load-ram images only.
- **Places.** fs-svc is system place S0 (its loaded text and rodata are 80,284 B; the 64 KiB places are too small). Home is a core app in the app window (#814), so S0 was free. S7 stays free for net. The staging block in `prod/svc.rs` grew to hold a 128 KiB image and a 256 KB ELF (the fs-svc ELF is 216 KB with its symbols): 512 KB of kernel PSRAM, rounded up to a power of two (kcore palloc test `the_service_staging_block_fits_the_p4_data_arena_beside_the_surfaces`).
- **GOOD and the card (#783).** `Health` is fed only by the supervisor's Running state, and has no input for the card. fs is alive whenever its process runs, whether it answers with data, ENODEV (no card) or EIO (a bad card): a missing, corrupt or failing card never holds GOOD back (kcore health test `a_card_that_is_absent_or_bad_never_holds_good_back_but_a_dead_fs_does`). A fs process that is out of restarts after 3 crashes is `Failed` and holds GOOD back like any service: a broken image rolls back. fs is not meant to be crashed by card contents (the engine validates what it reads): `fs::server::tests::corrupt_card` overwrites random bytes of a formatted card's boot sector, FATs and root directory, and anywhere on the card, 400 cases each, and puts the boot sector's geometry fields at their extremes, then runs a fixed request mix: every request is answered, none panics (host, debug build with overflow checks; a release panic would abort the process the same way), and the kernel never waits on it (invariant 12): its calls to fs are none, and fs's calls to the kernel end at the host core's deadlines. Open for the owner: a per-service "advisory" flag in the table would let a crash-looping fs not block GOOD at all; it needs the table format (#814's area), so it is not done here.
- **The kernel's serve loop and a bad card.** One transfer is bounded by the host core's deadlines (command 50 ms, data phase at least 250 ms and 500 ms more for a written run, reset 100 ms, busy 500 ms). A written run that breaks off in the middle is the worst: about 1.5 s with the stop after it, and about 2 s when the controller also leaves the clock update standing until the card lets go (#830). A controller that has to be reset once more during the stop ends the stop, about 2.6 s in all. Each transfer is its own request, so the serve loop's heartbeat advances between two of them. The crash policy's hang limit for core 0's heartbeat is `HANG_MS` = 3 s and the RWDT is 5 s (`kcore::crash`), so one broken transfer is inside both, and a second fault makes the card `Failed` (no more hardware access until a reset). The cold SD path adds at most 2.3 KB of stack below the serve loop (`tools/stack_depth.py` with `__kcold_entry_2`, the one entry, as root: 2,224 B; the kmain budget is 16 KB, the existing check's total is 12.1 KB).
- **Bench row: a reboot or power-off while the card programs (#830, sys-dev-prod).** `system::poll` holds every booked op while the card programs, for at most 1 s (`kcore::power::card_holds`, host-tested); that it asks at all is only seen here. Start the SDK's `cardspeed`, and send `power reboot` within its first round, ten times over at different moments. Expected each time: `power ok`, the line `kernel: reboot asked through the system service` 0.3 to 1.3 s later, and after the boot a volume that mounts and `fs check` without a fault. Then `power off` once in the same way: fs says `synced for power-off` first. A power-off without a file service takes the same lines, before the two ops part; no console word ends fs, so that case has no row of its own.
- **Clients never block for ever.** The fs client (`fs::Fs`) bounds every call at 8 s, and every SDK client reconnects after a restart (`docs/sdk.md`; the generic default stays unbounded because a service may hold a call on purpose, proc WAIT); fs-svc's own calls to BLK time out at 2.5 s and a dead BLK connection is dialled again at the next call. A restarted fs starts with no connections and no files: a client's old file ids answer EBADF.
- **fs-svc's stack.** A block of 40 KiB (64 KiB before #830, 48 KiB before #982; `tools/image_stack.py` says how much of it the code can need, and the gate refuses an image that needs more) at the bottom of its data region (128 KiB since #960), below the statics (about 83 KB, the run block's 16 KB and the 8 KB map of free blocks among them): one that runs over leaves the region and faults (#978; until then it lay above the statics with nothing in between). The process paints it at start and logs `stack_spare` / `stack_used` with every card change (bench row 3).

## 11. #840: the hybrid card in fs-svc (2026-12-10)

- **Layout.** The card carries an MBR: a LittleFS partition (type 0xDA, 1 GiB) for system state and a FAT partition for the rest. fs-svc serves both behind one namespace: the first path component `sys`, `apps` or `data` (byte-exact, lower case) is the LittleFS volume, every other path is FAT, so today's `/sd/...` paths and FAT-only cards are unchanged. `/` lists both. A FAT-only card answers `NotFound` for the three system names. A partition that claims its format and fails to mount fails the whole mount (no repair, #836); a mount only reads.
- **Scope.** A capability matches names the way its volume does: byte-exactly on LittleFS, ASCII case-folded on FAT, and a path that lies in the other volume than its grant is refused (`Backend::case_sensitive`).
- **Memory.** The engine state lives in the mount token (a static of the process), not in the backend value: a mount is built in place, so the 46 KB stack frame of the by-value mount is gone. fs-svc's data place is S0, 128 KiB since #960: about 45 KB of statics, the stack bound is in the next line. Text and rodata are about 138 KB of S0's 256 KiB; the ELF with symbols is about 300 KB, so the kernel's staging file part is 384 KiB (the block stays 512 KiB).
- **The card check (#960).** INSPECT needs 1 KiB and one bit per cluster; with less the engine walks the tree once per part. Measured on a sparse 31 GB image with 32 KiB clusters and 2,000 files: 48,055 reads in four walks with 32 KiB, 28,720 in one with 128 KiB. So fs-svc takes a 128 KiB shared memory block for the time of a check and gives it back; its statics do not grow. The check, the jobs and a request each have a stack frame of their own, so no path carries another one's buffers: the bound (`tools/stack_depth.py`, root `app_main`, 1,024 B of allowance in it) is 23,936 B for a request, 23,920 B for the check and 25,120 B for the format job, and 85,424 B are there. The service has one thread: the device under the engine looks at the request queue between two reads.
- **Free room (#981).** The free count of the LittleFS volume reads the directories only, one directory pair per idle step: at most 32 reads a step (tested), 487 for 100 MB in use. Between two counts the answer is the last count less every block handed out since (`fs/src/room.rs`), so it is never too much; what is given back shows at the next count. That one starts after 1 MiB of changes, or a quarter of what is left on a nearly full volume. A change during a count never makes it start over: the engine moves the place of the count along, and what may have been missed is added as used. Nobody is refused on an estimate: under about 9 MiB free (more than an app can hold in memory) STATFS gives a number only when nothing has changed since the count, else `EAGAIN`, and then a count starts at the next idle moment. It also answers `EAGAIN` until the first count after a mount is through.
- **The search for free blocks (#982).** The engine can hand out a block only after a walk over everything in use: one read for every other block of a file, 1,731 reads for 10 MB and 14,848 for 100 MB in use. That walk goes in steps of at most 32 reads (tested), one per idle step, after the free count; between two steps requests are served. Its result, a map of 65,536 blocks (8 KB in fs-svc's memory), stays, so the next walk comes when the blocks of the map are used up, and not at every gap. Until the map is there a request that changes the system volume is not done: it does one step and answers `EINPROGRESS`, and the SDK's client asks again (the shortest time limit of a client is its 10 s for one request, and every part gets that anew). Of all changes that wait only one does steps (`server.rs`, `Turn`), so a read behind them waits for one step. Reads, the bulk volume, `MKDIR` of a folder that exists and `REMOVE` of nothing never wait; a storage job of the kernel that changes the volume is kept, and does a step 20 ms after the last one while clients keep the service busy. A change that cannot wait (the files of a process that ended, a power-off) uses what is left in the map. That is usually at least 32 blocks: requests are let in only while the map has half of what the search found, or 64. On a nearly full volume it can be fewer or none, and one request can take more than what is left; then, and without a map, the search goes in one go. The walk begins again when anything was handed out or any directory changed since it began, so a map never calls a block free that is in use; after a change that ended in an error nothing is searched until the next change has recovered the volume; with fewer than 64 free blocks in a part of the volume it goes on to the next part.
- **Bench image.** `cargo run -p lichen-fs --release --example hybrid_image -- OUT.img [TOTAL_MIB [SYS_MIB]]` writes a hybrid card image (MBR, LittleFS, FAT, two files) for a bench row that must leave the owner's card alone; it never touches a card.
- **Bench row (#840, `./build.sh esp32p4 sd-image`).** `kernel-sd-image` is the prod kernel with the card replaced by a zeroed 4 MiB RAM disk in kernel PSRAM (no card driver runs: nothing is claimed, powered or probed, so the owner's card is not touched), and fs-svc built with `benchfmt` as the only table entry. On a blank card it formats the hybrid layout (1 MiB system partition, FAT after it), then prints `fs-svc: benchfmt read256_us=A format_us=B format=1` (256 sectors in 32 reads through the block service: BLK's per-sector latency is A/256), the mounted card's line (`volume=ok stack_spare=...`), `fs-svc: idle step stack_spare=.. stack_used=..` and `fs-svc: benchfmt scan_us=C stack_spare=D stack_used=E`. Expected before measuring: volume=ok; `stack_spare` after the mount at least 15 KB for the prod fs-svc (this bench build also formats on the stack path: its bound is 31.5 KB, spare 5.5 KB); scan_us for the nearly empty image under 100 ms (a few dozen reads); read256_us between 0.1 s and 0.5 s (0.4-2 ms per sector through four IPC parts). If the scan on the bench image, or the extrapolated cost for the owner's system partition, exceeds about 1 s, open the resumable-scan issue. check.sh keeps the RAM disk and the bench text out of every other image.

## 12. Apps on the card: identity, private storage, install (#634, #836, #838, #640)

**Layout.** `/sys` (OS, updater), `/apps/<id>/app.elf` (code), `/data/<id>/` (private, read-write), all on the LittleFS system partition. The image is one ELF with its manifest; `<id>` is the manifest's name, `[a-z0-9._-]`, at most 32 bytes, never a built-in's.

**Identity.** An installed app's identity is `<id>`, and only the kernel states it. The launch book binds it to the process's place from before the first instruction until its end, after checking that the loaded image's manifest names `<id>`; nothing the app sends is believed. In-kernel services ask the launch book about the caller's kernel-attested pid (`ConnInfo.pid` to `Launcher::identity`); a U-mode service asks the kernel (`blk` WHOIS, fs only today). Core apps are the table's names plus `recv::SYSTEM`. This is what #772 keys secrets on; persisting them additionally needs the install pin (docs/secrets.md). It is not a signature: whoever can install `<id>` inherits its data and secrets, so install stays a local, owner act until packages are signed (#756).

**Capabilities.** The manifest cut to the SD ceiling (`Grant::of`, `Origin::Sd`). In fs a card app holds one capability, on `/data/<id>`, which the app sees as `/sd/data`; it cannot name another app's directory, the code under `/apps` or the rest of the card. Anything wider (shared media, another app's files) waits for an explicit grant (#765 file picker) or a system role.

**Launch.** SPAWN of a name that is not in the table books a card app (two alive at most, never one id twice or overlapping places, #880; one image load at a time). The kernel cannot call a U-mode service, so fs polls it for storage jobs (`blk` JOB) and sends the image back (JOB_WRITE); the kernel checks and flattens it with the table image path and starts it at the SD place it was linked for. Kill, end and reclaim are the launch book's and the reaper's, as for any app; services drop the client's state on PEER_CLOSED.

**Install, update, remove** (source, staging, validation, install; any transport). The staged bytes must match the announced SHA-256 and, for `/apps/<id>/app.elf`, pass the checks a launch makes; then fs writes `app.elf.new` and renames it over the old image (atomic on LittleFS), so a bad or interrupted install leaves the old app. A running instance keeps its loaded image. Remove deletes the code and keeps `/data/<id>`.

**Not built yet.** Per-app storage quotas (an app can fill the system partition); data export and removal at uninstall; groups of places for apps over 64 KiB. The only data source is the `sys-dev` console: a release needs the updater (#640) and its confirm.
