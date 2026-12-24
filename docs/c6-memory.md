# ESP32-C6 memory map and power notes (#735)

The C6 kernel's memory as built today, what each later part will need, and where its budget comes from. Directive
§4 (2026-12-07): no invented budgets; every size here is measured (the release build of `v3/c6`, `llvm-size` and
`llvm-nm -S`) or marked "to measure". The badge's C6 reports silicon revision v0.2. Facts are from the ESP32-C6
Technical Reference Manual (chapters "System and Memory", "Reset and Clock", "Low-Power Management") and IDF v6.1
`soc/esp32c6` headers.

## Regions

| region | address | size | use today |
|---|---|---|---|
| HP SRAM | 0x4080_0000..0x4088_0000 | 512 KB | everything that runs: one address for code and data |
| kernel window | 0x4080_0000..0x4086_E610 | 441,872 B | the kernel image, bss, stacks; the stage loads it here |
| stage | 0x4086_E610..0x4087_C610 | 57,344 B | the C6 stage while it runs, then the BootInfo (48 B) |
| ROM data | 0x4087_C610..0x4088_0000 | 14,832 B | the ROM's data and stack; its flash routines use it |
| LP SRAM | 0x5000_0000..0x5000_4000 | 16 KB | top 16 B: the crash-loop record (`boot_core::c6::BOOT_RECORD_AT`) |
| flash cache window | 0x4200_0000..0x4300_0000 | 16 MB | the kernel's code (IROM, lower 8 MB) and rodata (DROM, upper 8 MB), XIP |

There is no IRAM/DRAM split on the C6: HP SRAM is one address space for instructions and data, single-cycle for
both. "IRAM" below means "kept in SRAM when the rest moves to flash (XIP)".

## The kernel today (release build of the commit that adds this file)

| part | bytes |
|---|---|
| .text | 11,076 |
| .rodata | 904 |
| .data | 496 |
| .bss | 7,216 (thread stacks 7,168 + counters) |
| kernel / trap stack | 16,384 |
| static total (`sram_static`, printed at boot and in the diag line) | 36,080 |

Thread stacks (bss): idle 1 KB, ping 1 KB, pong 1 KB, heartbeat 3 KB. Their real use is the diag line's
`stack_free` (fill-pattern high-water marks); the bench reading sets the sizes, not this table. Guards (#754): each
thread stack and the kernel stack carries a 256 B PMP guard at its low end (a locked NAPOT entry with no access,
`lichen_c6_sched::guard`), on top of the sizes above: 256 B of SRAM and one of the 16 PMP entries per stack. An
overflow faults at its first store into the guard and prints `c6 FAULT stack overflow thread=<name>`; a frame larger
than 256 B could step over it, so esp-radio's threads get their guard size from their measured frames.

## XIP: what runs from flash and what stays in SRAM (owner decision 2A, 2026-12-08)

Since the XIP increment the kernel's `.text` and `.rodata` run from the flash cache window (`v3/docs/c6-boot.md`,
"XIP"). Release build of that branch: `.flash.text` 12,372 B and `.flash.rodata` 1,528 B in flash (two 64 KB pages),
SRAM `.text` 2,786 B.

**The invariant:** all of this is correct only because the C6 never turns its cache off at runtime. It never writes
its own flash (the P4 installs it through the ROM loader with the C6 in download mode), so nothing suspends the cache
from the stage's mapping to the next reset. The kernel enforces it (rev-735x M1): a locked no-access PMP entry over
the SPI1 register block (`lichen_c6_sched::guard::SPI1`, 0x6000_3000, 4 KB), the flash's command port, so any
program, erase or status write faults (`c6 FAULT spi1 access ...`; bench build `--features spi1`). Whatever later
needs a runtime flash write or cache suspend on the C6 must remove that lock on purpose and first move every path
that can run meanwhile (interrupts included) into SRAM.

What stays in SRAM is therefore a latency choice, not a correctness one:

| path | symbols | bytes (XIP build) | where |
|---|---|---|---|
| entry, vectors, trap entry and restore | `_start`, `trap_vectors`, `trap_common`, `k_resume` (start.S) | 614 (`_start` up to `k_access_fault`) | SRAM |
| trap handler (tick, ecall, scheduler inlined) | `k_trap` (`.rwtext`) | 1,440 | SRAM |
| access-fault report | `k_access_fault` (`.rwtext`) | 732 | SRAM |
| scheduler, out of line | `Sched::schedule`, `seq_bump_current` | 300 | flash |
| UART output, `memcpy` and the other callees | | | flash |
| SDIO slave ISR (#736) | `sdio::isr`, inlined into `k_trap` (read status, clear it, latch, notify) | `k_trap` 1,214 B with it (HEAD of #736) | SRAM |
| radio ISR (`WIFI_MAC`, esp-radio `#[ram]`) and the blob handlers it runs (`.iram1`, `.wifi*iram`) | | in the SRAM code total above | SRAM |

So the trap path itself is not flash-free: its non-inlined callees miss into flash on a cold cache. The esp-radio
increment measures the tick and radio interrupt latency with the blobs' code in the window and moves what it must
(`#[link_section = ".rwtext..."]`), checking the callees, not only the entry symbol. No float anywhere in these paths
(review item, directive §4).

## The radio (esp-radio, #735)

esp-radio 1.0.0-beta.1 with esp-hal 1.2.3, esp-radio-rtos-driver 0.4.2 and esp-alloc 0.11.0, on our own trap entry
and scheduler (owner decision 1A, 2026-12-08). Release build at the commit that brought it in (a48f2bac):

| part | bytes | where |
|---|---|---|
| flash text (kernel + esp-radio + the blobs) | 390,502 | flash, XIP |
| flash rodata | 82,989 | flash, XIP |
| SRAM code: the trap path plus the blobs' and esp-hal's IRAM sections (`.iram1`, `.wifi*iram`, `.phyiram`, `#[ram]`) | 59,936 | SRAM |
| .data (blob `.dram1` included) | 6,944 | SRAM |
| .bss: radio heap 73,728, radio stack pool 25,344 (3 x (8,192 + 256 guard)), radio thread stack 8,448, blob and driver state | 166,416 | SRAM |
| kernel / trap stack | 16,384 | SRAM |
| `sram_static` | 250,112 of 452,112 | |
| kernel image | 540,576 of the 2,031,616 B slot | flash |

- **Measured on the badge (bench 2026-12-11, 9279c5e8, a scan every 30 s):** Wi-Fi up in 63 ms; a passive scan of
  13 channels 1,583 ms; heap low-water 37,460 B free of 73,728 (36 KB used at peak); esp-radio asked two threads,
  `wifi` (6,656 B, prio 13) and `timer` (8,192 B, prio 5), pool peak 2 of 3; stack free at s=50: radio thread 6,656 of
  8,192, wifi 6,736, timer 7,792; 9 wait queues; `deferred` 715 calls by s=35; load 30 % (the load thread's own
  duty), wdt_miss 0. A Wi-Fi join (WPA2) will need more heap and stack: resize from its run, not from these.
- **How it runs.** `esp_hal::init` (esp-hal `rt`, for the clock tree esp-radio reads; 160 MHz explicitly, its
  default is 80) runs first in `kmain`; esp-riscv-rt's entry and trap sections are discarded in `link.ld`, and
  esp-hal's PMP, stack-guard and stack-range features are off (`c6/.cargo/config.toml`): they would lock PMP entries
  over the kernel's. The kernel entry is `lichen_start`. The Wi-Fi MAC and PWR interrupts land on CPU line 16 (esp-hal
  maps them there; the kernel sets type, priority and enable) and `k_trap` calls esp-radio's `WIFI_MAC` with no
  reference to the kernel state live; adapter calls from inside it act on the scheduler directly (`threads::IN_ISR`),
  a blocking call there panics.
- **Threads.** esp-radio's `task_create` draws from a stack pool of `RADIO_SLOTS` (3) slots of 8 KB usable each, all
  PMP-guarded at boot (a guard is locked until reset); a larger request or a full pool panics with the request.
  Priorities clamp to 1..15; the Compat timer task runs at 5. The boot report prints each task's request; the radio
  status line prints the pool's peak and largest request, which size the slots down.
- **Wait queues.** One per esp-radio semaphore, ids 8..127 from `lichen_c6_sched::pool::Ids`; running out panics. The
  status line prints the peak.
- **Heap.** 72 KB (the dry run's figure); `heap_free` and `heap_min` in the diag line (esp-alloc's peak use; it does
  not report its largest free block, so `heap_big` is left out).
- **No transmission in the scan (by configuration, not measured).** A station that never joins scans with
  `ScanTypeConfig::Passive` (120 ms a channel), which by the driver's definition sends no probe requests. That is what
  the source shows; nothing has been verified on air (no capture), and what the blobs' PHY calibration at init emits
  is not verified either. The UART line carries channel and RSSI only, never an SSID, BSSID or MAC.
- **Off in the production image.** Wi-Fi start and the periodic scan run only in the `radio-scan` bench build
  (`c6/kernel` feature, `target/kernel-c6-radio-scan.bin` from `c6/check.sh`); the production image links the radio
  code (so the licence and library checks cover it) but its radio thread only prints `c6 wifi: off` and sleeps, until
  the radio service (#637) brings the radio under policy (main, 2026-12-11).
- **Licences (owner decisions 2026-12-11).** The crates are MIT OR Apache-2.0, `riscv`/`riscv-pac` ISC (#761) and
  `xarxa-driver` (esp-radio's `wifi` feature) 0BSD, now on the general allowed list. Espressif's radio libraries ship
  under a specific exception, recorded binary by binary in `c6/radio-blobs.toml` (crate, version, path, SHA-256,
  licence, upstream) and enforced fail-closed by `tools/check_licences.py --blobs ... --map ...` in `c6/check.sh`:
  any new or changed binary in the dependency graph fails, and the link must take exactly the shipped set (9 today:
  libcore, libespnow, libmesh, libnet80211, libphy, libpp, libprintf, libregulatory, libwpa_supplicant; the archive
  copies the link used are hashed). Their notices are in `THIRD_PARTY_NOTICES.txt` (`tools/gen_notices.py`); one of
  them, libwpa_supplicant, carries hostap's BSD-3-Clause terms besides Apache-2.0. The libraries are trusted but
  unauditable vendor code: they run only on the C6, behind the adapter in `c6/kernel/src/radio.rs`, under our trap
  entry, scheduler and PMP guards, with no ESP-IDF runtime; the C6 reaches the P4 only through lichen-link, never its
  memory or hardware.

## The Bluetooth controller (test build `ble`, #873)

Not in the shipped image. `c6/check.sh` builds `target/kernel-c6-ble.bin` and checks that the production image has neither the
controller nor its interrupt entry. When the controller runs: `docs/c6-boot.md`, "When a radio is on".

| | shipped | `ble` |
|---|---|---|
| packed image | 533,952 B | 796,864 B |
| heap | 114,688 B | 198,656 B |
| stack pool | 3 slots | 4 slots (+8,448 B) |
| static SRAM (`_stack_top` - 0x40800000) | 312,576 B | 434,432 B |
| SRAM left | 139,536 B | 17,680 B |

- **The heap** takes what the SRAM has left but 16 KB (`c6/kernel/ble.ld` stops the build otherwise), so that a run shows what
  Wi-Fi and Bluetooth need together. esp-alloc's hooks count each radio's use and peak (`lichen_c6_diag::users`, 3,104 B of
  marks): `c6 ble mem:` every 10 s while the controller is on, and after each start and stop. The pools the controller surely
  takes are 8,684 B; its library's message buffers come on top, up to 10,752 B (12 of 256 B, 24 of 320 B), one block at a time
  while it runs. The rest of its need only a run shows.
- **A start is refused** ("no memory") below 33,260 B free (the pools and 24 KB for the message buffers, the rest and Wi-Fi; set
  for good when a run with both radios on has shown the peaks), or when its largest pool does not fit in one piece: esp-radio halts the
  chip when the controller finds no memory. That can still happen after the start, when Wi-Fi takes the rest of the heap and the
  controller then has an event to hand over; the final heap has to hold both peaks and a margin.
- **The interrupt.** The controller's two sources (`BT_MAC`, `LP_TIMER`) share CPU line 16 with Wi-Fi. esp-radio asks the PLIC
  threshold whether it runs in an interrupt; the kernel's own trap entry leaves that at 1, which reads as a thread, and the
  controller's glue would then block in the trap. This build raises it to 2 while the handlers run (`lichen_ble_isr`).

## What later parts need (to measure, not budgets)

- **Radio blob heap:** 112 KB since #770 (72 KB held a scan-only image; a WPA2 station adds the supplicant and the dynamic
  RX/TX buffers); size it from the low-water mark of a joined Wi-Fi run, then Wi-Fi + BLE.
- **Received frames that wait** hold 1,850 B of that heap each. With esp-radio's own 32 (`rx_queue_size`, `dynamic_rx_buf_num`):
  59,216 B, measured when the P4 was reset while joined (78,150 B free at rest, 18,952 B at the lowest). The engine therefore
  takes and drops them when no session is up, or when the P4 has read none for `NET_STALL_MS` (500 ms); a P4 that reads keeps
  them waiting. Since #986 at most 24 wait (`RX_QUEUE`), and at most 8 are on their way to the air (`TX_QUEUE`, 1.7 KB each). By
  calculation the worst case is 59,200 B in the 32 receive buffers the driver may hold (`dynamic_rx_buf_num`; those that wait are
  among them) and 13,600 B going out: 72,800 of the 78,150 B, about 5 KB left. Not measured yet.
- **SDIO receive buffers:** 11 since #770 (one for the Wi-Fi channel's credit), +1,536 B of `.bss`.
- **Runtime thread stacks:** the pool above; its slot size follows the measured requests and high-water marks.
- **SDIO slave (#736, measured at its first increment):** static SRAM 60,160 B of the 452,112 B window (`_stack_top` - 0x40800000), about
  31.8 KB more than before: the 16 frame buffers (10 receive, 6 transmit, 1536 B each) 24,576 B, the engine 1,776 B,
  descriptors 132 B, the sdio thread's stack 4,352 B, the heartbeat's stack +1,024 B.
- **DMA:** the C6 has no PSRAM, so every DMA descriptor and buffer is HP SRAM. The SDIO slave's frame pool (N3) and the
  SPI2 pool for the SX1262 (C4) are sized from the link's credits and frame size (lichen-link `MAX_FRAME`, window)
  and LoRa's packet size, not chosen up front.
- **Reserve for simultaneous Wi-Fi, BT, LoRa and SDIO (directive §4):** the sum of the measured peaks above, with the
  measured margin, before any of them is called done.

## Flash cache (rev v0.2)

- One L1 cache shared by instructions and data (IDF `SOC_SHARED_IDCACHE_SUPPORTED`), in front of the SPI flash.
- The MMU maps flash pages into one linear window shared by I and D (`SOC_MMU_DI_VADDR_SHARED`), 256 entries
  (`SOC_MMU_PAGES_PER_REGION`); the page size is configurable (`SOC_MMU_PAGE_SIZE_CONFIGURABLE`, IDF default 64 KB, so
  16 MB of window).
- The kernel prints the ROM's `Cache_Get_ICache_Line_Size` at boot (`c6 mem: ... cache_line N`): 32 bytes on the
  badge (bench 2026-12-07, commit 0c41ceff, where `sram_static` read 36,176). The cache size and
  way count are taken from that bench run and the TRM, not assumed here.
- XIP uses 64 KB pages (IDF's default; the kernel slot starts on one), 2 of the 256 entries today. Which paths stay
  in SRAM is the table above, re-measured with esp-radio.

## Power (§4: a note, nothing implemented)

- **DFS:** 160 MHz is the supported active clock. The CPU divider (`c6clock::cpu_freq_conf`: 160, 120, 80, 40 MHz from
  the PLL, or XTAL) can drop the clock when idle is long, but the MSPI and the radio clocks must stay valid: a change
  goes through the same order as the stage's switch.
- **Clock gating:** IDF's `esp_perip_clk_init` gates every peripheral clock the firmware does not use; the C6 kernel
  enables only what it drives today (SYSTIMER, TIMG0, UART0, GPIO, the analog I2C master).
- **LP core (20 MHz RISC-V) and LP SRAM (16 KB):** free except the crash-loop record; candidates are wake-on-LoRa
  (DIO1) and battery-only housekeeping while the HP core sleeps. Only with a measured gain.
- **Tickless idle:** `Sched::next_wake` already gives the earliest sleeper or waiter; the idle thread could program
  SYSTIMER for that tick instead of the 1 kHz period and sleep with `wfi` in between.
- **Wake-up:** GPIO (LoRa DIO1, the P4's lines), the SDIO host, and the radio's own wake-ups; light sleep keeps HP SRAM,
  deep sleep does not (only LP SRAM, so the crash-loop record survives).
- **Radio low power:** Wi-Fi modem sleep and BLE sleep come with esp-radio; their current draw is measured then.
