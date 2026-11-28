# Lichen v3 feasibility PoC (#607, epic #603)

An experiment, not the OS. It answers one question: can native apps run in RISC-V U-mode, behind per-app PMP,
under a small Rust kernel that survives every misbehaving app? It is kept off the v2 firmware build.

- `kcore/`: no_std pure logic (handles, image validation, bench CHECK protocol, log ring, L2 size decode), host-tested with proptest.
- `platform/esp32p4/`: hand-written v1.0 registers (UART0, GPIO, C6 release, cache); empty stubs for #612.
- `abi/`: the app ABI v1, numbers and registers only (callable from C), plus the app runtime (`rt` feature).
- `kernel/`: M-mode kernel: boot, trap entry/exit, round-robin scheduler with CPU budgets, PMP per app
  (text R+X, data R+W, everything else denied), syscalls with range-checked copy-in, generation-checked handles,
  image validation, and the isolation harness (`tests.rs`).
- `apps/heartbeat` (B) and `apps/attacker` (A): compiled independently, each linked for its own slot
  (`apps/app.ld.in`), and embedded as images that the kernel validates before loading.

```
./build.sh qemu-virt run      # needs qemu-system-riscv32 (Ubuntu: qemu-system-riscv)
```

## Status
| Where | Result | What it proves |
|---|---|---|
| QEMU virt (rv32, 16 PMP, G=4 B) | 21/21 pass, B alive after every case | the kernel logic and the PMP model per the RISC-V spec |
| ESP32-P4 rev v1.0 | not run | nothing yet: the silicon question is open (#604) |

Not covered: DMA masters, the second HP core, the LP core, cache/MMU aliases, interrupts other than the timer.
An emulator result is never evidence of hardware isolation.

## ESP32-P4 images: prod and check (#611, #659)
`./build.sh esp32p4 [prod|check]` builds RAM-only images for the ROM download mode (both without an argument); the
kernel never writes flash.
- prod, `target/lichen/esp32p4/kernel.bin`: the persistent kernel. It boots, starts two apps on core 1 (worker, and rogue in PING mode, which exits after 100 WRITEs), serves them
  from core 0 (in `wfi` between requests), prints `kernel ready` and runs for good. No bring-up row is compiled in.
- check, two images (#659 phase 2: every row in one image no longer fits the load window), each a bring-up run:
  banner with the build id, `CHECK` rows, `END`. Both start with the same preamble rows (boot, image layout, C6
  straps, L2, the clock, the APM seal, core 1 up and parked), so `tools/v3_bench_report.py <log>` judges each log on
  its own; the bench runs both.
  - `target/lichen/esp32p4/kernel-check-a.bin` (features `check-a,perf`): the platform rows (flash, timer, traps, U
    and PMP, core 1's rows, PSRAM, APM).
  - `target/lichen/esp32p4/kernel-check-b.bin` (features `check-b,perf`): the process stages on core 1 (#617, #618,
    #619) and the isolation harness.

The whole gate is `./check.sh` (CHECK of the v3 branch); it builds, lints and size-checks both profiles and fails if
the prod image holds check-only code.
