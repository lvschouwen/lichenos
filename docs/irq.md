# Peripheral interrupts (#628)

How a peripheral interrupt reaches a service on core 0, and what latency a service can count on. Code:
`kcore/src/irq.rs` (table, ownership, storm windows), `platform/esp32p4/src/intmtx.rs` (the interrupt matrix),
`kernel/src/irq.rs` (glue), `kernel/src/bringup_irq.rs` (the check-a rows that measure it).

## Path

1. A peripheral raises its source (for example SYSTIMER_TARGET2 = 55, GPIO_INTR0 = 74).
2. Core 0's interrupt matrix maps the source to one of the 32 external CLIC lines of core 0 (ids 16..47; 40 is the
   doorbell). Only core 0's matrix is ever written. At boot `irq::init` unroutes every source in both matrices except
   the two doorbells, so core 1 (U-mode apps) has no peripheral line.
3. The line is level-triggered, priority 1..7, mode M. Core 0 never sets MIE outside a process trap, so no trap is
   taken: the pending, enabled line ends the serve loop's `wfi`, like the tick and the doorbell do.
4. `irq::poll` (after every wake) reads the external lines. A pending, enabled line is masked at once and its bit set
   for its owner. A line nobody owns is masked and counted as spurious.
5. On its next poll the owning service takes its bits (`irq::take`), clears the cause at its peripheral, then calls
   `irq::ack`. Only the owner can ack, mask or release its line.

When #625's notification objects land, the owner's bits become a notification signal instead of a polled word.

## Owners and sources in use

- `BENCH` (owner 0): check-a's `irq.*` rows (SYSTIMER target 2, GPIO_INTR0).
- `INPUT` (owner 1, #629): the keyboard service, `kernel/src/input.rs`. It claims the I2C0 source (44, end of transfer; the
  `kbd.probe` row counts its deliveries) and, only when a board wires the chip's ~INT to a pad, GPIO_INTR0. A stock badge has
  no such wire (net ~INT_KEYBOARD reaches header J7 pin 9 only), so the service polls the chip every 10 ms instead.

## Rules for a driver service

- Claim the source with `irq::claim(source, owner, Trigger::Level, prio)`. The line starts masked; ack it once the
  peripheral is set up.
- Clear the cause at the peripheral before the ack. An ack with the cause still up delivers the line again on the
  next wake. More than 16 deliveries in one 1 ms window hold the line masked until the next window, so a stuck
  source costs its own device, never core 0. The held line comes back at the first wake after the window ends (at
  most one 1 ms tick later): a source that legitimately fires faster than 16 per ms sees up to ~1 ms gaps (the
  first check-a bench, d152e397, showed exactly that, ~984 us, with 60 pad flips per ms).
- A GPIO interrupt is one source for every pin (GPIO_INTR0). One service owns it and demultiplexes the pins.
- Display-path work keeps a timeout of its own (v2 #475): a DMA engine's error must never read as "done".

## Latency

Raise-to-poll is the time from the source going up to the `poll` that hands its bit to the owner. check-a's
`irq.timer` and `irq.gpio` rows measure it on the bench: p50, p99 and max over 128 events, plus the worst wake pass
(wfi return, poll, take, rearm) in cycles. Read the numbers from the latest check-a log; they cover the mechanism
alone: a core 0 that is idle in `wfi` when the source rises.

In prod the bound is the mechanism plus the serve pass that was running when the source rose. The serve loop is
cooperative: a source that rises while a service is busy (a display flush, a C6 job, the console pump) waits for the
rest of that pass before the next `wfi` returns at once and `poll` runs. **The latency is therefore not bounded by the
IRQ path but by the longest serve pass.** A service with a deadline (display #632, touch #633) sizes it on the longest
serve pass plus the measured mechanism latency, and a service whose pass can be long must split its work across passes.
