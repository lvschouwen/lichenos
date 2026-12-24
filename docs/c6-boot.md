# ESP32-C6 boot (#735)

C2 of the 2026-12-07 C6 directive (#642): our own Rust stage and kernel on the C6, two kernel slots since #734. The P4 owns
installing and recovering the C6 through the C6 ROM loader (#720, N1); nothing on the C6 writes its own flash except the
stage's one quad-enable status write.

## Flash: C6-local A/B (#734, owner decision 2026-12-11)

| offset | size | content | source |
|---|---|---|---|
| 0x000000 | 32 KiB | the stage, an ESP image the ROM loads | `boot/boot-esp32c6`, `boot/target/c6stage/stage-c6.bin` |
| 0x008000 | 2 x 4 KiB | slot selector records 0 and 1 (`boot_core::c6sel`) | written by the P4 only |
| 0x010000 | 4032 KiB | kernel slot A, an ESP image (chip 13, SHA-256 appended) | `c6/kernel`, `c6/target/kernel-c6.bin` |
| 0x400000 | 4032 KiB | kernel slot B, the same image format | |
| 0x7F0000 | 64 KiB | unused | |

One kernel image runs from either slot: its XIP segments are mapped from the slot's start (`c6xip::check_kernel`
takes the slot; `verify c6-kernel` in `c6/check.sh` judges every image from both). The selector: each record names a
slot with a seq; the stage boots the newest valid one, slot A when both sectors hold no record (the single-slot layout
this grows from, a first install), and parks with `END c6 stage: no kernel: selector corrupt` when there is no valid
record but a corrupt one. It never switches slots on its own: a selected slot that fails to verify parks the stage
too, and the P4 decides (P4 slot i pairs with C6 slot i). Each record carries a state, GOOD or TRIAL (final decision
2026-12-11): the P4 selects a new pair's C6 slot as TRIAL and confirms it with a GOOD record only once the C6 shows the
expected firmware identity, protocol compatibility and health, or undoes it with a GOOD record for the old slot; the
stage boots a TRIAL slot like a GOOD one and only reports the state. Contract for every writer of a TRIAL record (the updater, #640): it
also sets `good_pending` in the P4's C6 install record (`lichen_kcore::c6mgr::record`, sysdata `C6_INSTALL`), so the
P4's C6 manager writes the GOOD record after the P4's own GOOD even when the boot gives it no UART ID line to see
`sel=trial` in. Only the P4 writes C6 flash, through the ROM loader, slot
data first and the selector last (the sector not in use, `c6sel::next_write`). The stage prints
`sel <r0> <r1> -> <slot> <good|trial>` (`-` absent, `!` corrupt, `<slot>:<seq>`), the kernel
`slot a|b (record n|no record, good|trial)` on its boot line, the ID line ends in `slot=a|b sel=good|trial`, and
BootInfo version 2 carries the slot, the record and the state (a kernel still reads a version-1 BootInfo, all unknown).

Bundle: `lichen-bench c6img pack-lichen <stage> <kernel> -o <file> --label <fw_id> [--slot a|b]`: the stage, record 0
selecting that slot GOOD (seq 1, record 1 erased) and the kernel at the slot's start, so writing the bundle selects its slot.
It refuses images without a SHA-256, a swapped pair and a kernel the stage would not load from that slot. Discovery
stage (no status write, always DIO): `boot/target/c6stage/stage-c6-dio.bin`. The recovery kernel for `c6rec` is the
radio-less build (`--no-default-features`, `c6/target/kernel-c6-rec.bin`, 70,192 B; screen and link, no radio).

## A recovery image that predates the link contract (#899)

`c6rec` is a 512 KiB data partition of the P4's flash (0xCD0000, `boot-core` `layout::C6REC`, `docs/v3-memory-map.md`), not part
of a P4 kernel slot and not in the C6's flash. The manager copies its stage and kernel into the paired C6 slot when the C6
has to be rescued, and takes the C6 as running when its fw_id equals c6rec's label. Nothing in a P4 update rewrites the
partition: a `c6rec` written at an older link contract stays as it was, and the C6 that runs it stays on it, because its
fw_id still matches. A `c6rec` built before minor 3 refuses the longer minor-3 HELLO in silence (its decoder takes only
the 33-byte form), so a current P4 resynced before every HELLO and heard nothing. The host session now alternates the
HELLO form after two unanswered HELLOs (`COMPAT_AFTER`): the minor-2 form announces only control, diag and backlight
(`lichen_link::link::COMPAT_CAPS`), which is all a radio-less recovery image offers. A new boot generation, or an answer
that proves a minor-3+ device, returns to the full contract. The fallback makes a stale `c6rec` reachable; refreshing it
means writing the `c6rec` partition (pack with `--label`, see Bundle above) so the manager sees the new fw_id.

Policy (#938): `c6rec` is refreshed only when the link contract's major changes (the radio-less image must still speak
to the P4 that installs it); a minor change or a new C6 build leaves it as it is. It is a stepping stone, not a working
image: the manager's repair (below) puts the full pair back from it on its own.

## The P4's C6 manager (#734)

Logic in `lichen_kcore::c6mgr` (host-tested on an A/B model, cuts at every step), glue in `kernel/src/c6/mgr.rs`:
prod only (feature `c6-mgr`, added by `./build.sh esp32p4 prod`), cold code (KCOLD) behind kcold entry 10, its state in
one kernel PSRAM block. Inputs: the 64-byte manifest the P4 slot image carries (`lichen-bench c6img manifest`, built in
through `LICHEN_C6_MANIFEST`; without one the C6 is released unchecked, as before), the booted P4 slot (= the C6 slot),
the P4's trial flag, `c6rec` (a `pack-lichen` bundle of the stage and the radio-less kernel, its kernel placed at the
target slot; `--label` is the recovery kernel's own fw_id, the complement of its build's, which `c6/check.sh` prints:
a rescue that names the target's fw_id is refused) and the install record. Who
the C6 is: the link's HELLO after the C6's last reset, then its UART ID line, which alone names the slot (`slot=`; the
C6 repeats it every second while it runs, and the manager resets the C6 only when none arrives), else the ROM
(selector, stage and slot MD5): no ID line or another slot goes there, and the selector moves to the paired slot. Writes only at boot, only into the paired slot: the selector, or c6rec's parts, each
CRC-checked from the P4's flash right before it is sent and MD5-checked by the ROM after. The selector's GOOD record
follows once the bootstate record says the booted P4 slot is GOOD for this image. Hold keeps the C6 in its ROM loader,
never in reset (EN is the keyboard controller's reset too). Console: `c6mgr: target ...`, `c6mgr: > <action>` per
action, the `c6mgr state=...` diag line at rest, `c6: on c6rec, the recovery image (no radio)`. A build with
`LICHEN_C6_MGR_REPORT=1` runs every check and stops before the first write or hold (`c6mgr: report-only, stop before
...`), releasing the C6. The P4's GOOD gate (decision (A), `lichen_kcore::c6gate`): a trial boot of a slot with a C6
manifest writes GOOD only after the manager, at rest, has seen the paired image prove itself (fw_id and link major by
HELLO or ID line, in the paired slot by the ID line or the ROM check, not from a watchdog reset; not c6rec, not hung);
held, unchecked (a manifest that gives no target too), another image, or no verdict within 90 s gives no GOOD
(`kernel: GOOD withheld: ...`): the boot stays a trial, and the stage rolls the pair back once later boots have used up
its attempts. Non-trial boots and slots without a manifest never wait for the C6. Full images come from the P4 slot
update (#640, into the other C6 slot before the P4 slot is activated) or the sys-dev `c6up` words.

An update goes to the other C6 slot also while the C6 runs `c6rec` (#988, `Manager::install_slot`): the slot is free, and
`c6rec` stays in the working slot as the way back until the new P4 slot has booted. The updater asks the same rule
before it erases its own slot. Only an install without an update repairs the working slot: the manager's own (below) and
`c6up sd|usb`.

The repair (#938, #984, `c6mgr::Manager::auto_repair`, `kernel/src/c6/mgr/cold.rs`): a C6 that comes to rest
on `c6rec` although the booted P4 slot names a full image (a first installation, a P4 slot written without its C6 pair,
or a lost C6 slot) gets it back without a console word. The manager looks for the pair's bundle in three places, in this
order (`c6mgr::RepairSource`), and runs the same repair as `c6up sd` from the first that has it:

1. the tail of the booted P4 slot (`layout::SLOT_C6_OFFSET`, 4 MiB into the slot), where the first installation
   (`tools/release.py`) and every update (below) put it. It needs no card and no fs service;
2. `/sys/c6/<fw_id>.c6img` (the manifest's fw_id, 8 lower-case hex digits; the system tree on the LittleFS partition,
   which the Files role never writes);
3. `/update/c6.bundle` on the FAT partition: the files of the last update are often still there.

A place without the bundle, or with another one, says its reason and costs no try; the next one follows. Before
anything is erased, the bundle header must match the manifest inside the verified P4 slot (length, CRC-32 and MD5 of
stage and kernel), the stage's bytes (in the first window) are checked against them (`stage_body`), and the whole
kernel part is read once from its source and checked against the same CRC-32 and MD5 (`kernel_body`): a body that does
not match its header ends that source's turn with nothing erased. Every repair (this one and `c6up`'s) writes the slot
header last (`c6rom::Streamed::head_last`): the slot's first sector erased, the rest streamed, the first sector last,
each phase's bytes against the CRC the pre-read found, then the ROM's MD5 of the whole part against the manifest. A
write that fails or is cut before the last phase leaves the first sector erased. Inside the last phase it can leave the
sector's first blocks, the image header among them: the install record then sends the next boot to the ROM check before
any release, and the C6's stage checks the image's SHA-256.

Each source once per boot. The console says `c6mgr: repair from slot=<a|b>` or `c6mgr: repair from <path>`, then how it
ended: a missing file (`no_file`), a tail without a bundle (`bundle_header`), a mismatch or a failed write is `c6mgr:
repair err reason=<reason>`. Once a write began its outcome ends the repair for the boot, whatever it was, and nothing
retries before the next boot. A repair that fails past its erase holds the C6 for that boot; the next boot puts c6rec
back and releases it. The install record counts the repair's tries of that fw_id (record version 4, the card marker),
written before the erase: whatever failed (a power cut, a read error, a timeout, an MD5 that does not match after the
pre-read did) is tried again on a later boot, 3 times in all (`SESSIONS_PER_FW`). A repair whose tries are used up
answers `c6mgr: repair err reason=card_failed`, for the slot's tail too, until a verified repair (`c6up sd`), or a
boot's ROM check that finds the pair's kernel in its slot, clears the count; an update still works. The repair and a P4
update exclude each other: the repair waits while an update is under way, and an update is refused (`busy`) while the repair runs. The card
repair and `c6up sd` hold the card from start to end: a job that would change it (an upload, a remove, a format, an app
install) is refused `busy` at once, and the repair starts only once the storage job slot is free and no job has changed
the card for 5 s, so it does not read a file between two pieces of its upload (#951). A repair from the slot's tail holds
and waits in the same way, so no app install can take the job slot for its question while the C6 waits in its ROM loader
(#984); it does not wait for the fs service. `c6up sd` and the updater's C6 step take the hold without that wait; while a
write is open the updater tries again on each pass. The hold is refused too while an app install reads its package or asks about its
publisher (30 s at most): `c6up sd` answers `fs_busy` and the updater waits for the app install. Without the fs service
30 s after boot both files end with `nofs` for the boot. A repair that ends after `GATE_MS` (a stalled card window)
costs a trial its GOOD this boot (`Timeout`, fail closed). While the repair is still to come or runs, a trial's GOOD
gate waits for it (inside `GATE_MS`); a repaired pair proves itself and opens it. Bench deploys that write a P4 slot
directly put the pair's bundle in the slot's tail or at one of those paths.

### An update keeps the bundle in the slot (#989)

`kernel/src/p4up/cold.rs` and its `copy` module, in this order. The running slot, its tail and the C6 slot of the running
pair are not written by any step.

| step | what is written | a cut leaves |
|---|---|---|
| 1 | nothing: the signed manifest and every refusal, another link major than the running pair's too (`link_major`) | the badge as it was |
| 2 | the header sector of the other slot's tail erased, then the kernel: sector 0 erased first, programmed last, then verified | no image there, or a verified one that nothing prefers; no copy |
| 3 | the bundle from the source into the tail, header sector last, after the C6's stage and kernel were read back and hash to what the signed manifest names | a tail without a header: no copy |
| 4 | the C6's other slot, from the tail: the source (card or USB) is not read again | a torn C6 slot that the running pair does not use |
| 5 | TRIAL in the boot record | the old pair starts; the new slot is whole and waits |

The copy is never a condition. When it cannot be made (a flash error, a bundle that is not right, a kernel that reaches
the tail), the console says `p4up nocopy reason=<reason>`, the tail's header is erased, and step 4 reads the source
instead; a wrong bundle then ends the update with the install's own reason. Only a source that stops answering
(`sd_timeout`, `upload_timeout`) ends the update in step 3. An old bundle that stayed because its sector did not erase
names another pair and is passed over (`matches`).

## RAM (HP SRAM 0x40800000..0x40880000)

| range | use |
|---|---|
| 0x40800000..0x4086E610 | kernel window: the stage copies verified RAM segments straight in (no staging) |
| 0x4086E610..0x4087C610 | the stage (IDF's bootloader loader + data range): image, bss, 8 KB stack, the BootInfo |
| 0x4087C610..0x40880000 | the ROM's data and stack; never loaded over (the stage calls ROM flash routines) |

## XIP (owner decision 2A, 2026-12-08)

The kernel's code and read-only data run from flash through the MMU and the L1 cache, so esp-radio's ~470 KB of code
and rodata (#735 dry run) never has to fit the SRAM window. `v3/c6/kernel/link.ld`: `.flash.text` in IROM
(0x42000020.., the window's lower 8 MB), `.flash.rodata` in DROM (0x42800020..). In SRAM stay the entry and the trap
vectors (start.S), and `k_trap` and `k_access_fault` (`.rwtext`, a latency choice: their non-inlined callees are in
flash). The C6 never writes its own flash while it runs (the P4 installs it through the ROM loader), so the cache
stays on from the stage's mapping to the next reset; a path that had to run with the cache off would need SRAM, and
there is none. The kernel enforces this with a locked no-access PMP entry over SPI1 (below, stack guards).

`elf2image` puts each flash segment's data on its address's offset within a 64 KB page, inserting a padding segment
at load address 0 where it must. The plan and the checks are `boot_core::c6xip` (host-tested), shared by the stage,
the gate (`verify c6-kernel` for the normal, starve and overflow kernels, each with at least one IROM and one DROM
segment) and `c6img pack-lichen`: every segment is SRAM-window RAM, flash-window XIP or that padding; an XIP
segment's flash data lies in the kernel slot on its page offset; two segments share a page only at the same flash
page; the entry is in SRAM.

## Boot flow

1. ROM loads the stage (header DIO, 8 MB, as the esp_hosted bootloader: bytes 2-3 `02 30`).
2. Stage: MWDT0/1 off, super watchdog auto-feed, RWDT 4 s (fed per flash chunk); backlight GPIO15 high. The
   crash-loop record (16 B at the top of LP SRAM, 0x50003FF0, magic + CRC): a watchdog reset counts, any other reset
   starts over, and at 3 in a row the stage prints `END c6 stage: crash loop` and parks without starting the kernel,
   so a kernel that dies after its ID line does not look alive to the P4. The kernel clears the count after 10 s up.
3. MSPI_FAST divider 6 (480/6 = 80 MHz once on the PLL); the HP regulator bias as IDF's `rtc_clk_init` (eFuse
   ACTIVE_HP/LP_DBIAS + 2, defaults 25/26; two eFuse read registers, never a write); CPU to the PLL, 160 MHz (BBPLL
   configured and calibrated only if the ROM left the CPU on XTAL, which the badge's ROM does). The order is IDF
   `rtc_clk_init`'s: the analog side first (the I2C master ungated in the PMU's active state, its clock on with the
   160 MHz source, the digital regulator's ENIF_RTC/DIG_DREG set), then the regulator bias, the MSPI divider and the
   CPU. Every regi2c write is read back, and a failure names the block and register (`clock: FAIL ...`; bench
   2026-12-07: the first build skipped the analog steps and the calibration timed out). Only after that works: the
   ROM's SPI divider 1 and the 80 MHz dummy fix. A failed switch leaves the flash path as the ROM set it.
4. Flash: three agreeing RDIDs and SR1/2/3, printed before any write. The flash clock is read back from the registers.
5. QIO only with a working clock switch and the flash at 80 MHz (else `clock-failed`), for a part on
   `boot_core::c6flash::QE_PARTS` (else `unknown-part`; there is no default entry). The status write
   (`c6flash::quad_enable`, host-tested) runs only when QE is clear, three status reads agree with the ID step's, and
   the boot is a cold one (power-on or the P4's EN reset; else `qe-not-cold-boot`, so a crash loop never rewrites
   the status register). Every other status bit is kept; a failed write waits for WIP and sends WRDI. The badge's
   own part (XMC XM25QH64C, JEDEC 20 40 17) is a read-only row: QIO when QE (SR2 bit 1) already reads set, as the
   bench read it, and never a status write (else `qe-clear-read-only`).
6. The kernel is verified (SHA-256 required) while it is copied; XIP segments are not copied, their bytes get a
   CRC-32 as they stream past. Any failure over QIO is retried over DIO and reported as `qio-verify-failed`.
7. XIP (when the kernel has flash segments): SPI0's CS setup and hold as IDF's bootloader sets them, cache off
   (`Cache_Disable_ICache`), 64 KB pages (the page-size field only; MMU_MEM_FORCE_PU stays set), all 256 MMU entries
   written and read back (unused ones invalid), the I and D buses opened, every line invalidated, cache on with the
   autoload state it had. Then every XIP byte is read back through the window and its CRC compared with the verified
   read's: `xip: N segments, P pages of 64 KB mapped, crc ok over qio|dio`. A mismatch over QIO unmaps, switches to
   DIO and maps again (`xip-qio-failed`); a mismatch over DIO, or an MMU entry that reads back wrong, unmaps and parks
   (`xip: FAIL ...`), since nothing could report a fault once the kernel's code is the bad mapping.
8. RWDT 10 s, jump: a0 = `ENTRY_MAGIC`, a1 = the BootInfo (48 B, CRC-32).
9. Kernel: measures the CPU clock (cycle counter against SYSTIMER) and prints the ID line with interrupts off, then
   `c6 xip: text <addr>+<B> rodata <addr>+<B>, this line runs at <addr>` (code and strings read through the cache),
   then starts the threads (below). Without a working tick it says `c6 sched: FAIL` and stays single-threaded.

## Threads and watchdogs (increment 2)

- `v3/c6/sched` (host-tested, no unsafe): a fixed table of 8 threads, priorities 0..15 (0 = idle), the highest ready
  priority runs, least recently run first among equals, a 10 ms slice, sleep by absolute tick, block/wake (a wake that
  outranks the current thread switches at once).
- Tick: SYSTIMER alarm 0, 1 kHz, routed to CPU interrupt 9 on the PLIC (level, priority 2, threshold 1) with the
  line's `mie` bit set (on the C6 both are needed; bench 2026-12-07: with `mie` 0 the tick never trapped). mtvec is
  vectored: 32 four-byte jumps to one trap path that saves a 144-byte frame on the thread's stack, runs the scheduler
  on the kernel stack and resumes whichever frame it picks. Threads call yield, sleep and exit by `ecall`.
- RWDT: re-armed to 1 s at the first tick and fed by every tick (interrupts alive). MWDT0 (TIMG0, 5 s, RESET_SYSTEM,
  XTAL / 20000), armed at the first tick: fed by the tick only while the idle thread ran within the last 2 s, so a
  thread that starves idle resets the chip about 7 s after idle last ran (reason 7). A dead tick resets through the
  RWDT instead. A stray interrupt line is masked and counted (`stray=`).
- Stack guards (#754): before the first thread runs, each thread stack's and the kernel stack's lowest 256 B get a
  locked no-access PMP entry (`c6 guards: ... N stacks guarded from pmp entry E, 256 B each, locked; spi1 locked at
  pmp entry S`). The SPI1 lock is planned first, on the lowest free entry: it locks the SPI1 register block (0x6000_3000, 4 KB) with no access, so the XIP
  kernel can never drive its own flash: an SPI1 access prints `c6 FAULT spi1 access (XIP: the C6 never drives its
  own flash) ...` (rev-735x M1; bench build `--features spi1`). The two plans are independent: too few free
  entries drop the stack guards (`stack guards FAIL, none installed: ...`), never the SPI1 lock. Entries the ROM left active or
  locked are skipped, as is an OFF entry below an active TOR one (its pmpaddr is that range's bottom), and the plan
  is refused (`c6 guards: ... FAIL`, then `guards=fail-<why>` in every diag line) when an active entry at a lower
  index covers a guard, since the lowest matching entry decides an access. Load and store access faults take
  a fast path in the trap entry that never pushes a frame (the faulting `sp` may sit in a guard): `c6 FAULT stack
  overflow thread=<name> addr .. mepc .. sp ..` (read from the kernel state without a reference: the fault may hit
  inside the trap handler), then interrupts stay off and the 1 s RWDT resets the chip (counted in
  the crash-loop record). Bench build `--features overflow` (`target/kernel-c6-overflow.bin`): a `smash` thread
  recurses into its guard 200 ms after start.
- Wait queues (what esp-radio's semaphores, queues and timers sit on): `wait(queue, timeout_ms)` and `notify(queue)`
  by `ecall`; notify wakes the highest-priority waiter (the longest waiting among equals) and preempts if it outranks
  the running thread; deadlines never wake early. A notify with nobody waiting is kept (one bit per queue, 64
  queues) and turns that queue's next wait into a yield, so a notify between a caller's condition check and its wait
  is never lost (a spurious wake at worst; callers re-check). `set_priority` re-evaluates preemption.
- Threads: idle (0), ping and pong (2, a wait-queue round trip every 100 ms), radio (2), lora (3), sdio (4), heartbeat (3):
  every 10 s the diag line and `c6 ipc done=.. sent=.. miss=.. ps=<awake|sleep|refused> ps_changes=<n>` (pass: done = sent,
  miss = 0; `ps` is the Wi-Fi radio's sleep, #991, and `ps_changes` counts its changes since the C6 booted). `load=` in the diag line is
  their work: nothing burns time for show.

## Diag line (directive §7, `v3/c6/diag`)

```
c6 up s=<uptime> fw=<8 hex> rst=<n> cpu=<MHz measured> load=<%> flash=<qio|dio><MHz> sram_static=<B> sw=<n> pre=<n>
  wdt_miss=<n> wd_resets=<n> stray=<n> [heap_free=<B> heap_min=<B> heap_big=<B>] stack_free=<B>,<B>,...
  guards=<n|fail-layout|fail-overlap|fail-entries|fail-shadowed>
```

One line, fixed key order, fields only appended; a value the C6 cannot measure yet is left out (the heap fields
appear with the heap). `guards` is how many stacks the PMP guards (11 today: 7 threads, the radio's 3 pool slots, the
kernel's own; 9 in the recovery build, 12 with `ble`), or why the plan was refused, in which case no stack is guarded.
`stack_free` is per thread slot (idle, hb, ping, pong, sdio, radio, lora today). The UART carries it now; with the SDIO
slave (N3) the same line is the payload of lichen-link's Diag channel (1), for the P4's line-based diag console: a
proposal for the P4 side (#636 / N1).
- At start the heartbeat sleeps 5 ms and prints `c6 sched: running, first wake at tick N`: the vector, the first
  switch, a sleep and its wake work.
- Bench build `--features starve` (`target/kernel-c6-starve.bin`): a thread above idle never sleeps, idle never runs after start;
  expect an MWDT0 reset about 7 s after start, `rst=7` in the next ID line, twice more, and then the stage's
  `boot record: watchdog resets in a row 3` and `END c6 stage: crash loop` (parked, no ID line, no `c6 up` ever).

A stage that cannot boot prints `END c6 stage: no kernel: <why>`, switches the RWDT off and parks with the backlight on.

## UART lines (C6 UART0, 115200)

```
lichen-c6 fw=<8 hex> link=<maj>.<min> rst=<n> flash=<qio|dio><MHz from the registers> cpu=<MHz measured> jedec=<6 hex> boot_ms=<n>
diag flash_mode=dio reason=<id-unstable|unknown-part|qe-write-failed|qio-mode-failed|qio-verify-failed|forced|clock-failed|qe-not-cold-boot|qe-clear-read-only|xip-qio-failed> jedec=.. sr=..
```

The diag line appears only on DIO. `boot_ms` is the time from chip reset to the jump (SYSTIMER).

## Still to come under #735

esp-radio's `SchedulerImplementation` on top of the threads (runtime task creation with stacks from a pool, the heap,
the wait-queue implementation; blocked on the licence decision: esp-sync pulls `riscv` 0.15 and `riscv-pac`, ISC),
the diag line on the link (N3), XIP for the radio blobs, and the esp-radio passive scan spike. The memory map and the
§4 power note: `v3/docs/c6-memory.md`.

## SDIO slave and link device end (#736)

`c6/sdio` (`lichen-c6-sdio`, host-tested) holds everything that needs no register: buffer pools with checked ownership
(free / software / DMA), the receive and transmit queues with the slave's 12-bit token and 20-bit packet-length
counters, and the device end of `lichen-link` (the same `Link` the P4 runs, `Role::Device`). `c6/kernel/src/sdio.rs`
holds the registers, the DMA descriptors and the interrupt (CPU line 10, source SLC0), as a register-level port of IDF
v6.1's `esp_hal_sd` sequences (reference only). The `sdio` thread (priority 4) owns the engine; the ISR only latches and
clears status and notifies it.

- **One descriptor, one frame.** The receive buffer is `FRAME_BUF` = 1536 B (`lichen_link::MAX_FRAME`), the value the
  P4 passes to `essl::Link::new`: a packet costs one token. 16 receive and 6 transmit buffers (33,792 B of
  `.bss`), credits 4 control, 2 diag, 2 backlight, 1 LoRa, 1 Wi-Fi (#770), 4 Ethernet (#870), window 4, heartbeat 1 s, host loss after 5 s.
- **Transmit** is packet mode, one frame on the wire at a time; `PKT_LEN` is raised to include a frame only when its DMA
  starts. The next frame is chosen as late as possible by `lichen_link::Scheduler` (control first).
- **Backpressure.** A received frame is handled only when a transmit buffer is free for its reply; credits are granted
  only after the receive buffer is free again (a diag echo holds its receive buffer, and its credit, until the echo is built).
- **Channel payloads** (the bodies were open in #636; proposals for the P4 side). **Diag bodies start with one kind byte**:
  `1` LINE (device to host: the diag line's text, without its newline, every 10 s, with the SDIO counters appended after
  `guards=`: `sd_link`, `sd_rx`, `sd_tx`, `sd_hwerr`, pool low-water and denied counts, ...; `lichen_c6_diag::Snapshot::tail`),
  `2` ECHO (host to device: any bytes follow), `3` ECHO_REPLY (device to host: the same bytes). Kinds 0 and 4..=255 are
  reserved: a body of any kind the device does not accept (including a LINE or ECHO_REPLY sent to it) is refused, counted
  in `sd_badkind`, its credit returned at once, nothing answered. The device sends only kinds 1 and 3, the host only 2.
  Backlight: request `[1, display %, keyboard %]`
  sets, `[2]` reads; reply `[op | 0x80, status, display %, keyboard %]`, levels clamped to 10..=80, status 0 applied,
  1 this build cannot drive the backlight, 2 bad request (a level above 100). 0 is off; any other level is held to 10..=80 (v2's rule). The
  levels in the reply are read back from the LEDC duty registers after two PWM periods, never echoed from the request.
  Wi-Fi (channel 4, #770; layout in `lichen_link::wifi`): host to device JOIN (SSID and passphrase), LEAVE, STATUS_REQ;
  device to host STATUS (state off/joining/up/retry/fault, last disconnect reason, channel, RSSI, station MAC, joins and
  failures). JOIN is the wanted state, sent at every link-up (LEAVE by every image but `wifi-bench`, `sys-dev-net` and `sys-dev-bt`); a QUIESCE
  reads as LEAVE. The C6 starts Wi-Fi only on a JOIN and drops the controller on LEAVE. A failed join or a lost link is
  retried after 1, 4, 16, then 60 s (`lichen_c6_sdio::station`), and never within 1 s of the end of the last attempt or
  association; a scan starts at the earliest 3 s after the last one, and a request while one
  waits or runs is answered by its result. Country NL (channels 1 to 13, manual
  policy) is set and read back at every start and before every attempt; when it does not hold, the radio does not start and
  the station reports a fault or a failed join. No SSID, passphrase, BSSID or MAC is printed on either side.
  Power save (#991, `lichen_c6_sdio::psave`): NONE at every start and join. Once the station is up, the screen has been off
  and the P4 has sent no frame for 10 s, the radio sleeps between beacons (modem sleep, `WIFI_PS_MIN_MODEM`: awake for every
  DTIM beacon). What arrives does not count. It is awake again at once when the P4 sends a frame (the frame goes out first) or
  the screen goes on. The setting and the TX power limit are read back after each change; a refusal leaves the radio awake
  until the next start, and a driver that does not take "awake" either is told again every second. A lost link ends the
  sleep. The C6 knows the screen from its own backlight PWM, so the link did not change. A build with `ble`
  never sleeps: the driver has its own rules while the two radios share the antenna.

  Bench rows of #991 (screen off: leave the keys alone for more than `display.timeout`, 60 s by default; read the `c6log c6
  ipc` line on the P4's console):

  | Row | Words | Expected |
  |---|---|---|
  | screen on | `key shift`, `run nettool` (case `bulk`); ping the badge from the bench host | `ps=awake`; round trips and rates as before |
  | screen off, idle | wait 75 s | `ps=sleep`, `ps_changes` one higher than before |
  | the badge's first frame | screen off and `ps=sleep`, `run nettool` | `RESULT PASS`, no added delay; `ps_changes` rises |
  | a packet from outside | screen off and `ps=sleep`, one ping from the bench host | answered within about 300 ms; `ps=sleep` again 10 s later |
  | traffic keeps it awake | `run netlink`, wait until the screen is off | `ps=awake` while it echoes, `ps=sleep` about 10 s after it ends |
  | ten minutes asleep | wait with the screen off, `ps=sleep` | `stack_free` and `wdt_miss` as before, the stacks of the wifi and timer threads no deeper, no SDIO errors: the radio now goes off and on around every beacon |
  | an hour, screen off | wait 1 h, then `wifi status` | still up, `joins=` unchanged, `why=` not `unheard`, `tx=` not higher |
  | update, screen off | a network update with the Updater app, `display.timeout` passed | full speed, `ps=awake` while it loads |
  | current | USB meter, screen off, before and after | lower with `ps=sleep`, if a meter is at hand |

- **Backlight hardware** (`c6/kernel/src/backlight.rs`): LEDC low-speed timer 0, 25 kHz, 8 bits, crystal clock; channel 0 on GPIO15 (display),
  channel 1 on GPIO10 (keyboard), active high, boot levels 30 % and 10 %, set first thing in `kmain`; the LEDC gamma (fade) RAM is programmed as a plain duty write first (one range, the rest cleared, IDF's `ledc_duty_config`), so a duty write never starts a fade. Pins, polarity, frequency and levels are from v2's
  `c6/main/backlight.c` (`legacy/v2` tag) and the hardware notes (display GPIO15, keyboard GPIO10 PWM come from the C6).
- **Counter resync** (not in the wire format; the P4 host driver must follow it, and #234/#636 should quote it). Before EVERY
  HELLO (the P4's own restart, a lost peer, a C6 reset) the host:
  1. waits for IO ready (CCCR I/O Ready, register 0x03, bit 1 = function 1; the C6 raises it from its sdio thread) with no CMD53 in flight;
  2. reads shared register 0 (the resync counter) and registers 4..7 (the boot generation, a u32, never 0, the value TIME
     reports as `gen`);
  3. sends slave interrupt 0 (CONF_W7 bit 0, `essl::send_slave_intr`);
  4. waits for register 0 OR the boot generation to change, for a bounded time of at least 20 ms (the C6 services the
     interrupt within its 2 ms thread wake, so 20 ms is ten wakes of margin). Register 0 changed and the boot generation
     unchanged: resynced. The boot generation changed: the C6 rebooted, so start again at step 1 against the new boot;
  5. on timeout, retries from step 1: after a C6 reset the interrupt is lost, because the ROM and the stage are running
     and the slave is not up yet (IO ready is raised only once the kernel's scheduler runs), so the first interrupt never
     reaches the new kernel;
  6. only then zeroes its own TOKEN and PKT_LEN counters and sends HELLO.
  The C6 meanwhile stops both DMA paths, zeroes TOKEN and PKT_LEN, drops every buffer and the session and re-arms. Register
  0 is 0 at boot and +1 per resync. IO ready is raised by the sdio thread once the scheduler runs, so a C6 stuck in its
  single-threaded fallback does not look ready.
- **Receive list**: one descriptor more than buffers; the last chained descriptor stays as the DMA's parking place and a new
  buffer is always chained behind it with a link restart, also after a burst that drained every buffer.
- **Guards**: the SPI1 lock is planned before the stack guards, so too few free PMP entries drops stack guards (reported as
  `stack guards FAIL ...`) and never the flash lock; the boot line and the diag tail (`spi1_lock=`) say which is in.
  `sd_stack=` in the diag tail is the sdio thread's free stack; `sd_drop` counts a diag line replaced before it was sent only
  while the link is up (with no host there is nothing to drop).
- **Interrupt-driven**, plus a 2 ms wake for the link's heartbeat and loss timers.

## When a radio is on (#638)

**A radio is on only while a host that is alive asks for it.** The C6 holds to this itself, whatever the P4 sends.

- **Airplane mode.** The switch is the P4's (`radio.airplane`, `docs/sysdata.md`): the C6 has no input of its own for it, no
  pin and no setting. What makes it hold on the C6 is that both radios are off after every reset, off without a live session,
  and on only when the host asks in that session (JOIN for Wi-Fi, RADIO Rx for LoRa). In airplane mode the P4 asks for
  neither, and a P4 that is off, stuck or restarting asks for nothing.
- **A live session.** The radio channels (LoRa, Wi-Fi, HCI, Ethernet) are granted only to a host that speaks link minor 1 or
  later, which sends heartbeats; an older one gets control, diag and backlight. A host that is silent for 5 s (`LOSS_MS`)
  is lost and both radios stop. A HELLO that was seen before is refused and is no sign of life.
- **How soon the station stops.** A LEAVE also ends a join or a scan that runs: the radio thread looks every 10 ms, gives the
  driver 1 s at most to confirm the disconnect, and stops Wi-Fi either way. Only a start of the driver is not interrupted.
  Without a LEAVE a join is given up after 15 s (then the usual backoff) and a scan after 10 s (answered `Fault`), so an event
  the driver never sends does not keep the radio on. On the bench the slowest of 51 joins took 3.1 s
  (`lichen_c6_sdio::attempt`).
- **How long a scan listens.** 120 ms on every channel (`SCAN_CHANNEL_MS`), the driver's own value, so about 1.6 s for the
  13 channels allowed here. The library's default (10 to 20 ms) missed nearly every network: an access point needs longer to
  answer, and with a minimum set the driver leaves a channel on which nobody has answered by then (#871).
- **The end of a session** (a counter resync, a new HELLO): LoRa stops at once. The station keeps its association for 5 s at
  most (`lichen_c6_sdio::wish`), so a host that comes back and sends its JOIN again keeps the connection; without that JOIN
  the station leaves, also when the new session is alive. A JOIN the radio had not yet taken is void. A scan ends with its
  session: its result is dropped, and when no network was asked for the radio stops at once.
- **QUIESCE** stops both radios. QUIESCE_ACK goes out when the station has left and is in no scan or join, and LoRa has no
  frame on air and is off. A scan that was asked for and had not started is answered `Busy`.
- **Bluetooth** (#873) has a switch on the link (BT_SET and BT_STATE, `link/vectors/README.md`), off at the start of every
  session. The shipped image has no Bluetooth controller: it does not offer the HCI channel and refuses the switch with "not
  in this image". In the `ble` test build (`lichen_c6_sdio::ble`) the controller runs only while a live host wants it on: it
  stops at once with its session, with a lost host and with a QUIESCE (whose ack waits for that), also while Wi-Fi joins or
  scans, and a new session gets a new controller. The C6 passes it one command at a time, and only Reset, the reads of version,
  features, address and buffer sizes, and the two event masks, each with its exact length. Any other command is answered
  "command disallowed" and counted, so nothing is advertised, scanned or connected, whatever the P4 sends. On the P4 only the
  `sys-dev-bt` image asks for it: `bt start` switches it on and reads its version and buffer sizes (`lichen_bt::Session::start`),
  `bt info` prints them with the packets that crossed, `bt stop` switches it off. Any failure, airplane mode included, switches it
  off too (`lichen_kcore::btcmd`).
- **What goes on air** is the C6's decision too: band, bandwidth and power (`RadioParams::check`), the airtime of the hour
  (`lichen_link::airtime`), the Wi-Fi country and transmit power (`txpower`), and the pauses between attempts and scans.

Host tests: `c6/sdio/src/tests/hostile.rs` (a hostile host, and arbitrary frames), `linkhost/src/tests/reconnect.rs` (what a
reconnect costs with the P4's own session code).

## The P4 end in prod (#794, #825)

`kernel/src/c6/prodlink.rs` runs the host session (`linkhost`) on core 0's serve loop in the images with the card driver
(`blk`: prod and sys-dev-prod), as cold code. The bus is `kernel/src/c6/wire.rs`, shared with the `c6-link-bench` image.

- **One SDMMC host, two slots** (`kernel/src/sdhost.rs`): slot 0 is the SD card, slot 1 the C6. Both run only from the
  serve loop, one whole transaction at a time. The C6 slot is held to 40 MHz, from the same PLL as the card's and with the
  same host divider (4, the probing clock too), so a change of slot leaves both clocks alone.
- **The card's data hold is thin on paper** (#830). At host divider 4 the lines change a quarter of the 40 MHz host clock
  after the card's clock edge: 6.25 ns, where the card needs 5 ns, so 1.25 ns is left for the pads and the traces. The
  phase field is shared by both slots, and the next edge would leave the C6 too little setup time. A bad write fails its CRC
  and shows as an error; the bench decides (a long write, read back and compared). If it is too little, the way out is the
  card's high-speed mode (CMD6), which needs 2 ns and also allows 40 MHz.
- **The C6 is spoken to while the card programs a run** (#830). A command that the controller does not take in that time waits
  for the card, at most 0.5 s, before the controller is reset, and the clock update after that reset waits as long again before
  the host is given up for both slots. The dev console's `fs check` counts both since the boot,
  `bus_waits=` and `bus_resets=`; both stay 0 on a bus that works.
- **Nothing waits for the C6.** The card init is stepped (`sdio::Probe`); a C6 that does not answer is probed again after
  0.7 s, doubling to 11 s. Boot and the services do not depend on the link, and it never touches the C6's EN line. GOOD
  waits for the C6 only on a trial boot of a slot with a C6 manifest, for the manager's verdict (see the manager below).
- **Bounds on a C6 that goes bad while up:** one failed command (50 ms) or data phase (250 ms floor) in a pass, then the
  card is enumerated again by steps. A controller whose own reset fails is dead for both slots, as before.
- **Backlight** is the first channel in use: the wanted levels are sent when they change and again after every link
  start, and `kernel: backlight: applied screen=<n> keyboard=<n>` is the C6's PWM read back. A key that wakes a screen the
  C6 reported off is dropped. Radio channels and the C6 manager (#734) take the same session: the Wi-Fi station's
  reports print as `c6 wifi: <state> ch=<n> rssi=<dBm> joins=<n> fails=<n> reason=<code> tx=<0.25 dBm> up=<n> dn=<n> why=<start/join-timeout/link-drop/round/calm/unheard>` (#770, adaptive TX power; the `tx-fixed-20` bench feature holds 20 dBm) and answer SYSTEM's
  NET_STATUS (`has_ip` is reserved and always false: addresses are the net service's, `svc::net` INFO; Status asks it).
