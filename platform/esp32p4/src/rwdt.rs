//! The LP RTC watchdog (RWDT) after the boot stage hands it over (#615 boot contract). A stage-booted kernel may find
//! it armed (stage 0 = RESET_SYSTEM) and owns it from then on; the kernel's feed policy (both cores' heartbeats) is
//! #659's (kernel health.rs), which also keeps its crash record here and resets the chip. Registers from the v1.0 headers (lp_wdt_reg.h, hw_ver1), the same ones the stage drives
//! (v3/boot/boot-esp32p4 hw.rs). Under load-ram the ROM leaves it disabled; `feed` on a disabled RWDT is harmless.
//! The register values are pure functions (host-tested); the MMIO wrappers only write them.
use crate::mmio::{read32, write32};

const LP_WDT: usize = 0x5011_6000;
const CONFIG0: usize = LP_WDT;
const CONFIG1: usize = LP_WDT + 0x4;
const CONFIG2: usize = LP_WDT + 0x8;
const FEED: usize = LP_WDT + 0x14;
const WPROTECT: usize = LP_WDT + 0x18;
const WKEY: u32 = 0x50D8_3AA1;
pub const EN: u32 = 1 << 31;
const FEED_BIT: u32 = 1 << 31;
const FLASHBOOT: u32 = 1 << 12;
/// Stage 0 action RESET_SYSTEM (lpwdt_ll.h LP_WDT_STG_SEL_RESET_SYSTEM): HP reset, the LP domain (LP_STORE) survives.
const STG0_RESET_SYSTEM: u32 = 3 << 28;
/// CPU and system reset pulse 3.2 us, as IDF's wdt_hal_init.
const RESET_LENGTHS: u32 = (7 << 16) | (7 << 13);
/// RC_SLOW, the reset-default LP slow clock (about 136 kHz); the stage assumes the same.
pub const SLOW_HZ: u64 = 136_000;

/// The stage 0 hold value for `ms`: slow-clock ticks >> 1 (the hardware shifts by 1 + EFUSE_WDT_DELAY_SEL; 0 is
/// assumed and the eFuse is not read, a nonzero value only lengthens the timeout). Saturates at u32::MAX.
pub fn hold_for_ms(ms: u32) -> u32 {
    let ticks = ms as u64 * SLOW_HZ / 1000;
    (ticks >> 1).min(u32::MAX as u64) as u32
}

/// The timeout a hold value means, in ms (inverse of `hold_for_ms`, rounded down).
pub fn ms_for_hold(hold: u32) -> u64 {
    hold as u64 * 2 * 1000 / SLOW_HZ
}

/// config0 for an armed RWDT: enabled, stage 0 RESET_SYSTEM, stages 1-3 off, flash-boot mode off.
pub const fn config0_armed() -> u32 {
    EN | STG0_RESET_SYSTEM | RESET_LENGTHS
}

/// Stage 1 action RESET_RTC (LP_WDT_WDT_STG1, [27:25]): the whole chip, the LP domain with it.
const STG1_RESET_RTC: u32 = 4 << 25;

/// config0 for a backstop through deep sleep: `config0_armed` (PAUSE_IN_SLP, bit 9, clear) with a second stage that
/// resets the LP domain too, in case a system reset does not bring a sleeping chip back.
pub const fn config0_sleep_backstop() -> u32 {
    config0_armed() | STG1_RESET_RTC
}

/// config0 with the watchdog and its flash-boot mode off, other fields kept.
pub const fn config0_off(c: u32) -> u32 {
    c & !(EN | FLASHBOOT)
}

/// Raw config0 and the stage 0 hold, for a CHECK row.
pub fn state() -> (u32, u32) {
    // SAFETY: two LP_WDT configuration registers, reads.
    unsafe { (read32(CONFIG0), read32(CONFIG1)) }
}

pub fn enabled() -> bool {
    state().0 & EN != 0
}

/// The armed timeout in ms.
pub fn timeout_ms() -> u64 {
    ms_for_hold(state().1)
}

/// Restart the count.
pub fn feed() {
    // SAFETY: the feed register behind the RWDT's write protection; the caller is the only writer.
    unsafe {
        write32(WPROTECT, WKEY);
        write32(FEED, FEED_BIT);
        write32(WPROTECT, 0);
    }
}

/// Re-arm for `ms` from now (the stage's sequence: configure while disabled, enable, feed, lock).
pub fn set_timeout(ms: u32) {
    // SAFETY: the RWDT's unlock/configure/lock sequence; nothing else drives it once the kernel runs.
    unsafe {
        write32(WPROTECT, WKEY);
        write32(CONFIG0, RESET_LENGTHS);
        write32(CONFIG1, hold_for_ms(ms));
        write32(CONFIG0, config0_armed());
        write32(FEED, FEED_BIT);
        write32(WPROTECT, 0);
    }
}

/// Arm the sleep backstop: a system reset after `ms`, then `then_ms` later a reset of everything.
pub fn set_sleep_backstop(ms: u32, then_ms: u32) {
    // SAFETY: as `set_timeout`.
    unsafe {
        write32(WPROTECT, WKEY);
        write32(CONFIG0, RESET_LENGTHS);
        write32(CONFIG1, hold_for_ms(ms));
        // only stage 0's hold is shifted by the hardware: stage 1 counts in ticks
        write32(CONFIG2, (u64::from(then_ms) * SLOW_HZ / 1000) as u32);
        write32(CONFIG0, config0_sleep_backstop());
        write32(FEED, FEED_BIT);
        write32(WPROTECT, 0);
    }
}

/// Switch it off.
pub fn off() {
    // SAFETY: the RWDT's unlock/modify/lock sequence.
    unsafe {
        write32(WPROTECT, WKEY);
        write32(CONFIG0, config0_off(read32(CONFIG0)));
        write32(WPROTECT, 0);
    }
}

// ---- the kernel's crash store and the system reset (#659 phase 2) ----
/// LP_SYSTEM_REG_LP_STORE12 and LP_STORE14 (lp_system_reg.h hw_ver1, DR_REG_LP_SYS_BASE 0x5011_0000 + 0x5C / 0x64):
/// the kernel's crash record (`lichen_kcore::crash`). The ROM and IDF use STORE0..11 and 15, the stage 13 (its
/// backstop, bench-proven to survive the RWDT's RESET_SYSTEM); 12 and 14 sit in the same LP register file. A power-on
/// clears them to 0.
const LP_STORE12: usize = 0x5011_005C;
const LP_STORE14: usize = 0x5011_0064;

/// The two crash-store words, [STORE12, STORE14].
pub fn crash_store_read() -> [u32; 2] {
    // SAFETY: two LP_SYSTEM general-purpose store registers, reads without side effects.
    unsafe { [read32(LP_STORE12), read32(LP_STORE14)] }
}

/// Write the crash store; true when both words read back. STORE14 (the epc word) first, then STORE12 (tag, count,
/// check): a reset between the two leaves the new epc word under the old word 0. Its 4-bit check then almost always
/// fails, read as no record (count 0) by the kernel and the stage; otherwise it reads as the old count. Accepted
/// (review-693 L2): two register writes wide, and the cost is a crash-loop count that restarts or misses one.
pub fn crash_store_write(w: [u32; 2]) -> bool {
    // SAFETY: LP_SYSTEM general-purpose store registers nothing else in the kernel, the stage or the ROM uses.
    unsafe {
        write32(LP_STORE14, w[1]);
        write32(LP_STORE12, w[0]);
    }
    crash_store_read() == w
}

/// ROM `software_reset()` (esp32p4.rom.ld and rom.eco0_4.ld: 0x4fc00094, IDF's esp_rom_software_reset_system), the
/// stage's download-mode reset without the download bit: a system reset; the LP domain (LP_STORE) survives.
const ROM_SOFTWARE_RESET: usize = 0x4FC0_0094;

/// Reset the chip (both cores) into a normal boot. The RWDT is left as it is: should the ROM call not reset, the
/// armed watchdog still does.
pub fn system_reset() -> ! {
    // SAFETY: the reset follows, so stopping the other core costs nothing; IDF does the same first (#692).
    unsafe { crate::core1::prepare_system_reset() };
    // SAFETY: a fixed ROM entry point of this chip that does not return.
    unsafe {
        let f: extern "C" fn() -> ! = core::mem::transmute(ROM_SOFTWARE_RESET);
        f()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sleep_backstop_counts_in_sleep_and_ends_in_an_rtc_reset() {
        let c = config0_sleep_backstop();
        assert_eq!(c & (1 << 9), 0, "PAUSE_IN_SLP");
        assert_eq!(c >> 28 & 7, 3, "stage 0: system reset");
        assert_eq!(c >> 25 & 7, 4, "stage 1: RTC reset");
        assert_ne!(c & EN, 0);
    }

    #[test]
    fn hold_values_match_the_stage() {
        // the stage arms 4 s while it reads and 10 s at the handover (boot-esp32p4 hw.rs)
        assert_eq!(hold_for_ms(4_000), 272_000);
        assert_eq!(hold_for_ms(10_000), 0xA6040);
        assert_eq!(ms_for_hold(hold_for_ms(10_000)), 10_000);
        assert_eq!(hold_for_ms(u32::MAX), u32::MAX, "saturates");
    }

    #[test]
    fn config0_values() {
        // what the stage leaves after the handover (bench: wdt after = 0xb007e000)
        assert_eq!(config0_armed(), 0xB007_E000);
        assert_eq!(config0_off(0xB007_F000), 0x3007_E000);
        assert_eq!(config0_off(0x0001_3214), 0x0001_2214, "the ROM's load-ram value with flash-boot mode cleared");
    }
}
