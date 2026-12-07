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
packer share them). Bundle: `lichen-bench c6img pack-lichen <stage> <kernel> -o <file> --label <fw_id>`.

## RAM (HP SRAM 0x40800000..0x40880000)

| range | use |
|---|---|
| 0x40800000..0x4086E610 | kernel window: the stage copies verified segments straight in (no staging) |
| 0x4086E610..0x4087C610 | the stage (IDF's bootloader loader + data range): image, bss, 8 KB stack, the BootInfo |
| 0x4087C610..0x40880000 | the ROM's data and stack; never loaded over (the stage calls ROM flash routines) |

Flash-mapped (XIP) kernel segments are refused for now; esp-radio's blobs will need the MMU and cache set up.

## Boot flow

1. ROM loads the stage (header DIO, 8 MB, as the esp_hosted bootloader: bytes 2-3 `02 30`).
2. Stage: MWDT0/1 off, super watchdog auto-feed, RWDT 4 s (fed per flash chunk); backlight GPIO15 high.
3. MSPI_FAST 480/6 = 80 MHz and the ROM's SPI divider 1 (IDF `bootloader_hardware_init`); CPU to the PLL, 160 MHz
   (BBPLL configured and calibrated only if the ROM left the CPU on XTAL).
4. Flash on DIO 80: three agreeing RDIDs and SR1/2/3, printed before any write.
5. A part on `boot_core::c6flash::QE_PARTS` gets QE set (only if clear, every other status bit kept) and the ROM's QIO
   mode. Any other part stays DIO with a reason; there is no default entry.
6. The kernel is verified (SHA-256 required) while it is copied. A hash failure over QIO is retried over DIO and
   reported as `qio-verify-failed`.
7. RWDT 10 s, jump: a0 = `ENTRY_MAGIC`, a1 = the BootInfo (48 B, CRC-32).
8. Kernel: measures the CPU clock (cycle counter against SYSTIMER), prints the ID line, then feeds the RWDT and prints
   `c6 up s=N` every 10 s.

A stage that cannot boot prints `END c6 stage: no kernel: <why>`, switches the RWDT off and parks with the backlight on.

## UART lines (C6 UART0, 115200)

```
lichen-c6 fw=<8 hex> link=<maj>.<min> rst=<n> flash=<qio|dio><MHz from the registers> cpu=<MHz measured> jedec=<6 hex> boot_ms=<n>
diag flash_mode=dio reason=<id-unstable|unknown-part|qe-write-failed|qio-mode-failed|qio-verify-failed|forced> jedec=.. sr=..
```

The diag line appears only on DIO. `boot_ms` is the time from chip reset to the jump (SYSTIMER).

## Still to come under #735

Threads with priorities and timer preemption (esp-radio's `SchedulerImplementation`), MWDT0 under the scheduler, the
crash record in LP SRAM, the diag channel, the memory-map doc (cache options for rev v0.2, IRAM per path), the §4
power note, XIP for the radio blobs, and the esp-radio passive scan spike.
