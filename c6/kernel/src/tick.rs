//! The scheduler tick and MWDT0 (#735). SYSTIMER alarm 0 (unit 0, period mode, 16000 ticks = 1 ms) is routed through
//! the interrupt matrix to CPU interrupt `LINE` on the C6's PLIC (level, priority 2 over threshold 1, as IDF's
//! esprv_int_set_threshold(1) leaves it); MWDT0 (TIMG0) resets the system when the idle thread starves.
//! Registers: IDF v6.1 soc/esp32c6/register/soc/{systimer,interrupt_matrix,plic,timer_group,pcr}_reg.h; sequences
//! from esp_hal_systimer/esp32c6 systimer_ll.h + systimer_hal.c and esp_hal_wdt/esp32c6 mwdt_ll.h.
//! On the C6's PLIC a CPU line reaches the core only when both the PLIC enable and its `mie` bit are set (esp-hal 1.2.3
//! `_setup_interrupts` writes `mie = !0` on PLIC chips; bench 2026-12-07: with `mie` 0 the line went pending, the tick
//! never trapped and the threads never ran).
use lichen_c6_sched::wdt::{MWDT0_PRESCALER, MWDT0_TIMEOUT_MS, mwdt0_hold};

#[inline(always)]
unsafe fn rd(addr: usize) -> u32 {
    // SAFETY: caller passes a 4-byte aligned M-mode readable register.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}
#[inline(always)]
unsafe fn wr(addr: usize, v: u32) {
    // SAFETY: caller passes a 4-byte aligned M-mode writable register.
    unsafe { core::ptr::write_volatile(addr as *mut u32, v) }
}

/// CPU interrupt line of the tick. IDF esp32c6 esp_cpu_intr.c reserves 1 (Wi-Fi), 3, 4, 7 (CLINT) and 6; 9 is free.
pub const LINE: u32 = 9;
pub const HZ: u32 = 1000;

const SYSTIMER: usize = 0x6000_A000;
const ST_CONF: usize = SYSTIMER;
const ST_TARGET0_CONF: usize = SYSTIMER + 0x34;
const ST_COMP0_LOAD: usize = SYSTIMER + 0x50;
const ST_INT_ENA: usize = SYSTIMER + 0x64;
const ST_INT_RAW: usize = SYSTIMER + 0x68;
const ST_INT_CLR: usize = SYSTIMER + 0x6C;
const TARGET0_WORK_EN: u32 = 1 << 24;
const TARGET0_PERIOD_MODE: u32 = 1 << 30; // TARGET0_TIMER_UNIT_SEL (bit 31) 0: unit 0
const PERIOD: u32 = 16_000_000 / HZ;
const _: () = assert!(PERIOD < 1 << 26);

/// INTMTX_CORE0_SYSTIMER_TARGET0_INTR_MAP_REG: the source's route to a CPU line (source 57).
const MAP_SYSTIMER_TARGET0: usize = 0x6001_0000 + 0xE4;
const PLIC_MX: usize = 0x2000_1000;
const PLIC_ENABLE: usize = PLIC_MX;
const PLIC_TYPE: usize = PLIC_MX + 0x4;
const PLIC_EMIP_STATUS: usize = PLIC_MX + 0xC;
const PLIC_PRI0: usize = PLIC_MX + 0x10;
const PLIC_THRESH: usize = PLIC_MX + 0x90;

/// What the tick setup found, for the kernel's line (and a bench with no tick to look at).
pub struct TickReport {
    pub mie: u32,
    /// `mie` after the line's bit was set: the bit must read back, or the core never takes the tick.
    pub mie_after: u32,
    pub plic_enable: u32,
    pub plic_thresh: u32,
    /// The line went pending within 5 ms with interrupts still off: the route works.
    pub pending_seen: bool,
    pub raw_seen: bool,
}

/// Arm the 1 kHz alarm and route it to `LINE`; check the route by polling the pending bit with MIE still off.
pub fn init() -> TickReport {
    let mie: u32;
    // SAFETY: reads the mie CSR (reported only).
    unsafe { core::arch::asm!("csrr {0}, mie", out(reg) mie, options(nomem, nostack)) };
    // SAFETY: SYSTIMER alarm 0, its matrix route and the PLIC line, none of them used by anything else yet.
    unsafe {
        let found = (rd(PLIC_ENABLE), rd(PLIC_THRESH));
        wr(ST_CONF, rd(ST_CONF) & !TARGET0_WORK_EN);
        wr(ST_TARGET0_CONF, TARGET0_PERIOD_MODE | PERIOD);
        wr(ST_COMP0_LOAD, 1);
        wr(ST_CONF, rd(ST_CONF) | TARGET0_WORK_EN);
        wr(ST_INT_CLR, 1);
        wr(ST_INT_ENA, rd(ST_INT_ENA) | 1);
        wr(MAP_SYSTIMER_TARGET0, LINE);
        wr(PLIC_TYPE, rd(PLIC_TYPE) & !(1 << LINE)); // level: held until INT_CLR
        wr(PLIC_PRI0 + 4 * LINE as usize, 2);
        wr(PLIC_THRESH, 1);
        wr(PLIC_ENABLE, rd(PLIC_ENABLE) | 1 << LINE);
        // the core's own enable for the line; mstatus.MIE stays off until the first thread's mret
        core::arch::asm!("csrs mie, {0}", in(reg) 1u32 << LINE, options(nomem, nostack));
        let mie_after: u32;
        core::arch::asm!("csrr {0}, mie", out(reg) mie_after, options(nomem, nostack));
        let t0 = crate::hw::systimer();
        let (mut pending, mut raw) = (false, false);
        let mut spins = 0u32;
        while !pending && crate::hw::systimer().wrapping_sub(t0) < 80_000 && spins < 2_000_000 {
            raw |= rd(ST_INT_RAW) & 1 != 0;
            pending = rd(PLIC_EMIP_STATUS) & (1 << LINE) != 0;
            spins += 1;
        }
        TickReport { mie, mie_after, plic_enable: found.0, plic_thresh: found.1, pending_seen: pending, raw_seen: raw }
    }
}

/// Take the tick away again (the fallback when it never went pending).
pub fn stop() {
    // SAFETY: the registers `init` set.
    unsafe {
        wr(PLIC_ENABLE, rd(PLIC_ENABLE) & !(1 << LINE));
        core::arch::asm!("csrc mie, {0}", in(reg) 1u32 << LINE, options(nomem, nostack));
        wr(ST_INT_ENA, rd(ST_INT_ENA) & !1);
        wr(ST_CONF, rd(ST_CONF) & !TARGET0_WORK_EN);
    }
}

/// Mask a CPU line at the PLIC (a stray interrupt nobody handles).
pub fn mask(line: u32) {
    // SAFETY: the PLIC enable register and the mie CSR, one bit cleared in each.
    unsafe {
        wr(PLIC_ENABLE, rd(PLIC_ENABLE) & !(1 << (line & 31)));
        core::arch::asm!("csrc mie, {0}", in(reg) 1u32 << (line & 31), options(nomem, nostack));
    }
}

/// Route interrupt source `map_reg` (an INTMTX_CORE0_*_INTR_MAP_REG address) to CPU `line`, level-triggered at
/// priority 2 (above the threshold 1 `init` set), and enable it in the PLIC and in `mie`. The device's own interrupt
/// enable stays the caller's.
pub fn route(map_reg: usize, line: u32) {
    // SAFETY: the matrix map register of one source (the caller passes a line nothing else uses).
    unsafe { wr(map_reg, line) };
    line_on(line);
}

/// Make CPU `line` deliverable: level-triggered at priority 2 (above the threshold 1 `init` set), enabled in the PLIC
/// and in `mie`. The sources mapped to it are someone else's (esp-radio maps the Wi-Fi MAC and PWR interrupts to
/// esp-hal's Priority1 line itself, #735).
pub fn line_on(line: u32) {
    // SAFETY: the PLIC/mie bits of one CPU line the caller owns.
    unsafe {
        wr(PLIC_TYPE, rd(PLIC_TYPE) & !(1 << line));
        wr(PLIC_PRI0 + 4 * line as usize, 2);
        wr(PLIC_ENABLE, rd(PLIC_ENABLE) | 1 << line);
        core::arch::asm!("csrs mie, {0}", in(reg) 1u32 << line, options(nomem, nostack));
    }
}

/// What `init` sets, and one above every line's priority as esp-hal's trap entry leaves it for its handlers (#873).
#[cfg(feature = "ble")]
pub const THRESHOLD: u32 = 1;
#[cfg(feature = "ble")]
pub const THRESHOLD_IN_ISR: u32 = 2;

/// Set the PLIC threshold. Trap context only.
#[cfg(feature = "ble")]
#[inline(always)]
pub fn threshold(level: u32) {
    // SAFETY: the PLIC's threshold register, which only the kernel writes.
    unsafe { wr(PLIC_THRESH, level) }
}

/// The CPU line of the deferred-switch software interrupt (INTPRI FROM_CPU_INTR0, interrupt source 22): a thread with
/// interrupts off raises it instead of switching at once; it fires when the thread turns them on again (#735). IDF
/// reserves 1, 3, 4, 6 and 7; the tick has 9, the SDIO slave 10, the Wi-Fi interrupt 16.
pub const SWI_LINE: u32 = 11;
const SWI_SOURCE: usize = 22;
const INTPRI_FROM_CPU_0: usize = 0x600C_5000 + 0x90;
const INTMTX_MAP: usize = 0x6001_0000;

/// Route the software interrupt to `SWI_LINE`, cleared.
pub fn swi_init() {
    swi_clear();
    route(INTMTX_MAP + 4 * SWI_SOURCE, SWI_LINE);
}

/// The CPU line that interrupt source `source` is mapped to now.
#[cfg(feature = "ble")]
#[inline(always)]
pub fn line_of(source: u8) -> u32 {
    // SAFETY: the map register of one source of the interrupt matrix, which has one for each number of esp-hal's `Interrupt`.
    unsafe { rd(INTMTX_MAP + 4 * source as usize) }
}

pub fn swi_raise() {
    // SAFETY: INTPRI's CPU_INTR_FROM_CPU_0, the software interrupt only this kernel raises.
    unsafe { wr(INTPRI_FROM_CPU_0, 1) }
}

pub fn swi_clear() {
    // SAFETY: as swi_raise.
    unsafe { wr(INTPRI_FROM_CPU_0, 0) }
}

/// Clear the level interrupt (it re-fires otherwise).
pub fn ack() {
    // SAFETY: SYSTIMER INT_CLR bit 0, alarm 0's own.
    unsafe { wr(ST_INT_CLR, 1) }
}

// ---- MWDT0 (TIMG0) ----
const TIMG0: usize = 0x6000_8000;
const WDTCONFIG0: usize = TIMG0 + 0x48;
const WDTCONFIG1: usize = TIMG0 + 0x4C;
const WDTCONFIG2: usize = TIMG0 + 0x50;
const WDTFEED: usize = TIMG0 + 0x60;
const WDTWPROTECT: usize = TIMG0 + 0x64;
const WDT_KEY: u32 = 0x50D8_3AA1;
const WDT_EN: u32 = 1 << 31;
/// Stage 0 RESET_SYSTEM (TIMG_WDT_STG0 [30:29] = 3).
const STG0_RESET_SYSTEM: u32 = 3 << 29;
/// CPU and system reset pulse lengths 7 (TIMG_WDT_CPU_RESET_LENGTH [20:18], SYS_RESET_LENGTH [17:15]).
const RESET_LENGTHS: u32 = (7 << 18) | (7 << 15);
const CONF_UPDATE: u32 = 1 << 22;

/// MWDT0 on: stage 0 resets the system after MWDT0_TIMEOUT_MS unfed (mwdt_ll order: disable, prescaler, stage,
/// enable, update, feed). The clock is PCR's default for it, XTAL (PCR_TG0_WDT_CLK_SEL 0), never changed here.
pub fn mwdt0_on() {
    // SAFETY: TIMG0's watchdog behind its write protection; the stage left it off and nothing else uses it.
    unsafe {
        wr(WDTWPROTECT, WDT_KEY);
        wr(WDTCONFIG0, RESET_LENGTHS);
        wr(WDTCONFIG0, RESET_LENGTHS | CONF_UPDATE);
        wr(WDTCONFIG1, (MWDT0_PRESCALER << 16) | 1); // prescaler, and reset its divider counter
        wr(WDTCONFIG2, mwdt0_hold(MWDT0_TIMEOUT_MS));
        wr(WDTCONFIG0, WDT_EN | STG0_RESET_SYSTEM | RESET_LENGTHS);
        wr(WDTCONFIG0, WDT_EN | STG0_RESET_SYSTEM | RESET_LENGTHS | CONF_UPDATE);
        wr(WDTFEED, 1);
        wr(WDTWPROTECT, 0);
    }
}

pub fn mwdt0_feed() {
    // SAFETY: TIMG0 WDTFEED behind its write protection.
    unsafe {
        wr(WDTWPROTECT, WDT_KEY);
        wr(WDTFEED, 1);
        wr(WDTWPROTECT, 0);
    }
}
