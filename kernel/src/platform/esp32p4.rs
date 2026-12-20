//! Kernel glue for the ESP32-P4: the console path (a byte ring in front of UART0) and the way a run ends. The
//! hardware itself lives in `lichen-platform-esp32p4`.
use crate::global::Global;
use lichen_kcore::ring::Ring;
use lichen_platform_esp32p4::uart;

pub use lichen_platform_esp32p4 as hw;

pub const NAME: &str = "esp32p4";
const LOG_RING: usize = 4096;
/// The console ring's size, for core 0's forwarded console (#619).
pub const CONSOLE_RING: usize = LOG_RING;

static RING: Global<Ring<LOG_RING>> = Global::new(Ring::new());
/// The history the Logs app reads (#863, `LOG_READ`): the last `HISTORY` bytes core 0 printed, whatever the UART did.
/// 4 KiB of internal RAM, `.bss`. Core 1's raw path is not in it (its few lines go straight to the wire).
#[cfg(not(feature = "check"))]
const HISTORY: usize = 4096;
#[cfg(not(feature = "check"))]
static LOG_HISTORY: Global<lichen_kcore::klog::History<HISTORY>> = Global::new(lichen_kcore::klog::History::new());
/// Set once by a fatal trap path: from then on `putc` writes straight to the UART and never touches RING, which the
/// faulting code may have been in the middle of updating.
static FATAL: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Switch the console to the raw, ring-free path for a fault dump. One way: the run ends after the dump.
pub fn enter_fatal() {
    FATAL.store(true, core::sync::atomic::Ordering::Relaxed);
}

pub fn init() {}

// The isolation harness (#613, tests.rs) runs the same scheduler as qemu-virt. What it needs from the chip follows.

/// The peripheral the MMIO isolation case reads: UART0's status register, the address #612's `u.deny.peri` row
/// proved faults cleanly (code 5) on this chip.
#[cfg(feature = "check")]
pub const MMIO_TARGET: usize = 0x500C_A01C;
/// mtvec mode bits: the P4 hardwires CLIC mode (3).
pub const MTVEC_MODE: usize = 3;
/// The harness tick: 1 ms, as on qemu-virt, so the CPU budget (50 ticks) means the same on both. A function, not a
/// const: the mtime rate is measured at boot (#654, `crate::timebase`).
fn tick() -> u64 {
    crate::timebase::us_to_ticks(1000)
}

/// CLINT compare plus CLIC line 7 (M level, highest priority, threshold 0), as `mtrap::tick_start` arms it.
pub fn timer_init() {
    let line = lichen_kcore::trap::IRQ_MTIMER as usize;
    hw::clint::disarm();
    hw::clic::configure(line, hw::clic::ATTR_M_LEVEL, hw::clic::CTL_MAX);
    hw::clic::set_threshold(0);
    timer_rearm();
    hw::clic::set_enabled(line, true);
}
/// The next deadline, one period from now. `set_cmp` reads back, so the level line has dropped before the mret.
/// In prod each rearm is this hart's heartbeat (`health::beat`): every tick core 1 takes, in a trap or idle, and every
/// pass of core 0's serve loop goes through here. Core 1 rearms only on a pending tick, so its beat stops with its
/// tick. Core 0's serve rearms after every wake, and a doorbell wake (#659 phase 2e) is one: its beat shows that the
/// serve loop runs, not that its tick does (review-659-2e L3; `health::poll` runs in that same loop on mtime).
pub fn timer_rearm() {
    hw::clint::set_cmp(hw::clint::mtime() + tick());
    #[cfg(not(feature = "check"))]
    crate::health::beat();
}
/// This hart's tick off: the CLIC line masked and the compare disarmed. Every park calls it (review-659 H2): with the
/// line enabled and nobody rearming, the level stays pending and `wfi` returns at once, so the hart would spin hot.
/// The doorbell (#659 phase 2e) goes off with it: the other hart may still ring a parked one.
pub fn timer_stop() {
    hw::clic::set_enabled(lichen_kcore::trap::IRQ_MTIMER as usize, false);
    hw::core1::doorbell_enable(false);
    hw::clint::disarm();
}
pub fn is_timer_irq(code: usize) -> bool {
    code == lichen_kcore::trap::IRQ_MTIMER as usize
}
/// A CLIC line taken as a trap in a process is masked, or its level would be taken again on every return; on core 0 a
/// claimed peripheral line is posted to its owner as well (#628, `irq::stray`). The check build's `m_trap` goes
/// through the same `irq::stray`.
pub fn mask_irq(code: usize) {
    if code < hw::clic::LINES {
        crate::irq::stray(code);
    }
}

/// Code the loader just wrote must reach instruction fetch (write-back L1 DCache, per-core ICache): see
/// `hw::cache::sync_icache`. A failed cache operation stops the run; the app must not execute stale bytes.
pub fn sync_icache(addr: usize, len: usize) {
    // SAFETY: the slot is L2MEM that no core executes from while the kernel loads it (core 1 waits in its mailbox
    // loop on kernel text for the #617 process stage, and is parked in wfi there for the harness, #612 core1.park),
    // and only core 0 uses the cache sync registers.
    let rc = unsafe { hw::cache::sync_icache(addr, len) };
    if rc != 0 {
        crate::kprintln!("KERNEL: cache sync of the app text at {addr:#x} failed (rc {rc}): halting");
        exit(4);
    }
}

pub use lichen_kcore::image::Slot;

/// App slot `i` from the one table in `lichen_kcore::slots` (32 KB NAPOT text and data regions in NOLOAD L2MEM, above
/// the kernel's bss and stacks). An index past the table is a kernel bug and stops the run.
pub fn slot(i: usize) -> Slot {
    lichen_kcore::slots::slot(i).unwrap_or_else(|| exit(2))
}

/// Raw UART output, no ring: after a fatal trap (see FATAL), and always on hart 1. The ring is a single-context
/// `Global` that only core 0 uses, so core 1's prints (its banner before UP, and its failure paths at any time,
/// review M5) can never race core 0's (they may interleave bytes on the wire, nothing worse).
fn raw() -> bool {
    FATAL.load(core::sync::atomic::Ordering::Relaxed) || crate::smp::hartid() != 0
}

/// Queue one byte for UART0 and push out whatever the FIFO has room for. Never blocks: a full ring drops its oldest
/// byte (counted, see `take_dropped`), so a dead UART cannot stall the kernel.
pub fn putc(b: u8) {
    if raw() {
        while !uart::tx_ready() {}
        uart::put_byte(b);
        return;
    }
    // SAFETY: single hart, no interrupts or traps use the console (Global invariant); the &mut ends in this call.
    let r = unsafe { RING.get() };
    r.push(b);
    // the check images have no room below the app slots for it, and no Logs app to read it
    #[cfg(not(feature = "check"))]
    if b != b'\r' {
        // SAFETY: as above: the same single context, a separate Global, its &mut ends here.
        unsafe { LOG_HISTORY.get() }.push(b);
    }
    pump(r);
}

/// The history from byte `from` into `out`: the index of the first byte given, how many, the total since boot. Core 0 only,
/// like `putc` (the system service runs there).
#[cfg(not(feature = "check"))]
pub fn log_history(from: u32, out: &mut [u8]) -> Option<(u32, usize, u32)> {
    // SAFETY: core 0's serve pass, the context `putc` runs in for the non-raw console; the &mut ends here.
    let h = unsafe { LOG_HISTORY.get() };
    let (at, n) = h.read(from, out);
    Some((at, n, h.total()))
}

fn pump(r: &mut Ring<LOG_RING>) {
    while uart::tx_ready() {
        match r.pop() {
            Some(b) => uart::put_byte(b),
            None => break,
        }
    }
}

/// Bytes the console ring can take before it drops (core 0's forwarded console, #619, checks it first).
pub fn console_free() -> usize {
    if raw() {
        return 0;
    }
    // SAFETY: as `putc`.
    LOG_RING - unsafe { RING.get() }.len()
}

/// Move queued bytes into the UART FIFO without waiting (core 0's service loop, while it holds a forwarded WRITE).
pub fn console_pump() {
    if !raw() {
        // SAFETY: as `putc`.
        pump(unsafe { RING.get() });
    }
}

/// Block until every queued byte has left the UART.
pub fn flush() {
    if raw() {
        uart::drain();
        return;
    }
    // SAFETY: as `putc`.
    let r = unsafe { RING.get() };
    while !r.is_empty() {
        pump(r);
    }
    uart::drain();
}

/// Bytes the ring had to drop since the last call.
#[cfg(feature = "check")]
pub fn take_dropped() -> u32 {
    // SAFETY: as `putc`.
    unsafe { RING.get() }.take_dropped()
}

/// Check builds: report the end of the run (`END fatal` for a nonzero code), then park; the host resets the badge
/// after END. prod: log the stop code, record the crash and reset within the budget, else park (`health`).
pub fn exit(code: u32) -> ! {
    if crate::smp::hartid() != 0 {
        // Hart 1 never writes END (review M5): it posts its code and parks; core 0 sees it in its next mailbox wait
        // and ends the run with END fatal, so no row can follow an END. prod: core 1's own crash record first (its
        // CSRs), which core 0's stop then keeps.
        #[cfg(not(feature = "check"))]
        crate::health::record_here(lichen_kcore::crash::Kind::Stop, code);
        crate::kprintln!("core1: exit code {code}; core 0 ends the run");
        crate::smp::post_exit(code);
        timer_stop();
        loop {
            hw::trap::wfi();
        }
    }
    #[cfg(feature = "check")]
    {
        let reason = if code == 0 { "ok" } else { "fatal" };
        let _ = lichen_kcore::check::write_end(&mut crate::console::Console, reason);
    }
    #[cfg(not(feature = "check"))]
    {
        crate::kprintln!("KERNEL STOP code {code}");
        // The crash record (unless core 1's or a panic's came first), then the bounded reset (#659 phase 2); past the
        // budget or on the load-ram path it comes back here and parks. Core 1 hears of the stop only after that: it
        // then stops too, printing raw, which would run into the record line (bench, hang mode).
        crate::health::record_here(lichen_kcore::crash::Kind::Stop, code);
        crate::health::reset_or_halt();
        crate::kprintln!("kernel: core 0 parked");
        flush();
        crate::smp::post_stop();
    }
    park()
}

/// Every wake source of this hart off for good: the tick, the doorbell and every peripheral line (#628) behind the
/// irq table's back, so only for a hart that never runs its services again (`park`, `kernel_fault`).
pub fn stop_wakes() {
    timer_stop();
    hw::clic::mask_external(hw::clic::LINES);
}

pub fn park() -> ! {
    flush();
    // The tick, the doorbell and every peripheral line off: nothing can wake this hart, and `wfi` parks it instead of
    // returning at once on a pending level.
    stop_wakes();
    loop {
        // SAFETY: wait for interrupt; with the tick off nothing enabled is pending, so this parks the hart.
        unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
    }
}
