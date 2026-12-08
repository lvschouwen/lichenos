<!-- SPDX-License-Identifier: Apache-2.0 -->
# Log records and their timestamps (#779)

Every human-readable log record of the native firmware opens with a printk-style monotonic uptime and the processor
that wrote it, taken when the record starts (not when the UART drains):

```text
[     0.004512] p4.0 stage: ...
[    12.345678] p4.1 sched: ...
[     3.210004] c6   link: up
```

- `[<s>.<us>]`: microseconds since that processor's own chip reset, seconds right-aligned to 6 columns (the field
  grows, it never truncates), six fraction digits.
- `p4.0` / `p4.1`: the P4 and its hart. `c6`: the C6 (one hart, its own clock domain).
- One formatter, `boot_core::logstamp` (no `core::fmt`, no heap, no lock). It hands the prefix to the console byte by
  byte, so a record costs a few words of stack. `logstamp::strip` is its inverse, strict: anchored at the line start
  and applied once.

The prefix is 21 bytes, so it adds about 1.8 ms to a line at 115200 baud.

## Which lines get a prefix

- **Log records** (`kprintln!`, `kcheck!`, `CHECK`, `BEGIN`, `PERF`, `END`, app lines through the system service,
  fault and panic reports): stamped, at the first byte of the line. A blank line stays blank.
- **Replies** (`tag key=value`, `ok`, `err reason=...`: the diagnostic console, `c6 ...`, `setting ...`) are parsed
  as they are and stay byte-identical. The kernel writes them with `kreply!`/`kreplyln!` (`console::Raw`).
- **C6 ID line and flash diag line** (`lichen-c6 ...`): the P4 matches them by their first word; no prefix.

Every parser (`lichen-bench`'s `logparse` and `perf`, `tools/v3_bench_report.py`, `tools/perf_report.py`,
`bench/remote/capture.py`, `tools/load_ram_run.py`, the QEMU harness in `check.sh`) accepts the optional prefix.
`tools/fixtures/*-stamped.log` are the prefixed twins of the plain fixtures; their parse results are equal.

## The clock

- Before `timebase::boot()` the P4 reads SYSTIMER (a fixed 16 MHz, counting from the chip reset). It never divides by
  the unmeasured mtime rate. After `boot()` the stamp is the SYSTIMER microseconds read next to the first epoch's mtime
  plus `now_us()`, so the two sources meet without a step, and `Epoch::next` keeps it continuous across a clock switch
  (#655). `now_us()` itself still means time since `boot()`.
- Both harts read one mtime and one epoch. Within a hart the stamps are monotonic. Across harts the order holds to
  the clock skew, which the `log.stamp` hardware row bounds.
- A stuck SYSTIMER stamps 0 and never goes backwards; hart 1 stamps 0 until the boot measurement exists.
- Which reset kinds clear SYSTIMER (power-on, software, RWDT, panic) is measured, not assumed: the `log.stamp` row
  prints `pre_boot_us` next to the reset reason of `boot.info`.

## P4 <-> C6

The C6 stamps its own lines with its own uptime; the P4's `c6 log` relay prints them as they are. A C6 line is in the
C6's time domain until a link session has synchronised the clocks: the link's `TIME_REQ`/`TIME` pair (minor 2,
`link/src/timesync.rs`) gives the offset and its uncertainty. No P4 <-> C6 link session runs on the hardware yet, so no
relayed line is mapped to P4 time today.
