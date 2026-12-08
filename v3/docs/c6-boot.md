# ESP32-C6 boot (#735)

C2 of the 2026-12-07 C6 directive (#642): our own Rust stage and kernel on the C6, a single firmware slot. The P4 owns
installing and recovering the C6 through the C6 ROM loader (#720, N1); nothing on the C6 writes its own flash except the
stage's one quad-enable status write.

## Flash (single slot)

| offset | size | content | source |
|---|---|---|---|
| 0x0 | 32 KB | the stage, an ESP image the ROM loads | `v3/boot/boot-esp32c6`, `boot/target/c6stage/stage-c6.bin` |
| 0x10000 | 1984 KB max | the kernel, an ESP image (chip 13, SHA-256 appended) | `v3/c6/kernel`, `c6/target/kernel-c6.bin` |

No partition table, no otadata, no A/B. The constants live in `boot_core::c6` (the stage, the kernel and the bench
packer share them). Bundle: `lichen-bench c6img pack-lichen <stage> <kernel> -o <file> --label <fw_id>`; it refuses
images without a SHA-256, a swapped pair and a kernel the stage would not load. Discovery stage (no status write,
always DIO): `boot/target/c6stage/stage-c6-dio.bin`.

## RAM (HP SRAM 0x40800000..0x40880000)

| range | use |
|---|---|
| 0x40800000..0x4086E610 | kernel window: the stage copies verified segments straight in (no staging) |
| 0x4086E610..0x4087C610 | the stage (IDF's bootloader loader + data range): image, bss, 8 KB stack, the BootInfo |
| 0x4087C610..0x40880000 | the ROM's data and stack; never loaded over (the stage calls ROM flash routines) |

Flash-mapped (XIP) kernel segments are refused for now; esp-radio's blobs will need the MMU and cache set up.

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
6. The kernel is verified (SHA-256 required) while it is copied. Any failure over QIO is retried over DIO and
   reported as `qio-verify-failed`.
7. RWDT 10 s, jump: a0 = `ENTRY_MAGIC`, a1 = the BootInfo (48 B, CRC-32).
8. Kernel: measures the CPU clock (cycle counter against SYSTIMER) and prints the ID line with interrupts off, then
   starts the threads (below). Without a working tick it says `c6 sched: FAIL` and stays single-threaded.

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
  locked no-access PMP entry (`c6 guards: ... N stacks guarded from pmp entry E`). Entries the ROM left active or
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
- Threads today: idle (0), load (1, 30 ms busy / 70 ms asleep), ping and pong (2, a wait-queue round trip every
  100 ms), heartbeat (3): every 10 s the diag line and `c6 ipc done=.. sent=.. miss=..` (pass: done = sent, miss = 0).

## Diag line (directive §7, `v3/c6/diag`)

```
c6 up s=<uptime> fw=<8 hex> rst=<n> cpu=<MHz measured> load=<%> flash=<qio|dio><MHz> sram_static=<B> sw=<n> pre=<n>
  wdt_miss=<n> wd_resets=<n> stray=<n> [heap_free=<B> heap_min=<B> heap_big=<B>] stack_free=<B>,<B>,...
  guards=<n|fail-layout|fail-overlap|fail-entries|fail-shadowed>
```

One line, fixed key order, fields only appended; a value the C6 cannot measure yet is left out (the heap fields
appear with the heap). `guards` is how many stacks the PMP guards (6 today), or why the plan was refused, in which
case no stack is guarded. `stack_free` is per thread slot (idle, load, hb, ping, pong today). The UART carries it now; with
the SDIO slave (N3) the same line is the payload of lichen-link's Diag channel (1), for the P4's line-based diag
console: a proposal for the P4 side (#636 / N1).
- At start the heartbeat sleeps 5 ms and prints `c6 sched: running, first wake at tick N`: the vector, the first
  switch, a sleep and its wake work.
- Bench build `--features starve` (`target/kernel-c6-starve.bin`): load never sleeps, idle never runs after start;
  expect an MWDT0 reset about 7 s after start, `rst=7` in the next ID line, twice more, and then the stage's
  `boot record: watchdog resets in a row 3` and `END c6 stage: crash loop` (parked, no ID line, no `c6 up` ever).

A stage that cannot boot prints `END c6 stage: no kernel: <why>`, switches the RWDT off and parks with the backlight on.

## UART lines (C6 UART0, 115200)

```
lichen-c6 fw=<8 hex> link=<maj>.<min> rst=<n> flash=<qio|dio><MHz from the registers> cpu=<MHz measured> jedec=<6 hex> boot_ms=<n>
diag flash_mode=dio reason=<id-unstable|unknown-part|qe-write-failed|qio-mode-failed|qio-verify-failed|forced|clock-failed|qe-not-cold-boot|qe-clear-read-only> jedec=.. sr=..
```

The diag line appears only on DIO. `boot_ms` is the time from chip reset to the jump (SYSTIMER).

## Still to come under #735

esp-radio's `SchedulerImplementation` on top of the threads (runtime task creation with stacks from a pool, the heap,
the wait-queue implementation; blocked on the licence decision: esp-sync pulls `riscv` 0.15 and `riscv-pac`, ISC),
the diag line on the link (N3), XIP for the radio blobs, and the esp-radio passive scan spike. The memory map and the
§4 power note: `v3/docs/c6-memory.md`.
