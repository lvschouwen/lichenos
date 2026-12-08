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
| flash cache window | 0x4200_0000.. | up to 16 MB | not used yet (XIP) |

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

Thread stacks (bss): idle 1 KB, load 1 KB, ping 1 KB, pong 1 KB, heartbeat 3 KB. Their real use is the diag line's
`stack_free` (fill-pattern high-water marks); the bench reading sets the sizes, not this table. Guards (#754): each
thread stack and the kernel stack carries a 256 B PMP guard at its low end (a locked NAPOT entry with no access,
`lichen_c6_sched::guard`), on top of the sizes above: 256 B of SRAM and one of the 16 PMP entries per stack. An
overflow faults at its first store into the guard and prints `c6 FAULT stack overflow thread=<name>`; a frame larger
than 256 B could step over it, so esp-radio's threads get their guard size from their measured frames.

## Hot paths and their SRAM cost when XIP comes

Once esp-radio's blobs make the kernel too big for SRAM, code moves to the flash cache window, except what must not
wait for a cache miss or run while the cache is off (flash writes, the ROM's install path):

| path | symbols | bytes today |
|---|---|---|
| trap entry, vectors, restore | `trap_vectors`, `trap_common`, `k_resume` | 352 |
| trap handler (tick, ecall, scheduler inlined) | `k_trap` | 1,344 |
| scheduler, out of line | `Sched::schedule`, `seq_bump_current` | 302 |
| SDIO slave ISR (N3) | | to measure |
| radio ISRs the blobs install | | to measure |

About 2 KB of SRAM for the kernel's part today. No float anywhere in these paths (review item, directive §4).

## What later parts need (to measure, not budgets)

- **Radio blob heap:** esp-radio needs a global allocator (its Compat semaphores, queues and timers box their
  state, and the blobs allocate). Size it from the low-water mark of a Wi-Fi + BLE run; the diag line's `heap_free`,
  `heap_min` and `heap_big` appear as soon as the heap exists.
- **Runtime thread stacks:** esp-radio's `task_create` asks for its stack sizes (the Wi-Fi task among them); they
  come from a stack pool whose size follows the measured requests, each stack PMP-guarded (#754).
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
- Choices to make when XIP lands, each measured: page size (64 KB keeps the MMU table small; the kernel slot is 64 KB
  aligned already), and which paths stay in SRAM (the table above).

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
