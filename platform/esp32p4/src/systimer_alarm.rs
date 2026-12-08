//! SYSTIMER comparator 2 as a one-shot alarm on unit 0 (#628): the timer peripheral whose interrupt (source
//! SYSTIMER_TARGET2) the kernel routes through the matrix. Unit 0 is the 16 MHz counter `psram::systimer` reads;
//! comparators 0 and 1 stay unused (IDF's esp_timer owns comparator 0 there, the kernel has no use for it).
//! Registers (systimer_reg.h hw_ver1) and the arm order (systimer_ll.h, IDF `systimer_hal_set_alarm_target`): work
//! enable off, target, COMP2_LOAD strobe, work enable on.
use crate::mmio::{modify32, read32, write32};
use crate::psram::systimer;

const BASE: usize = 0x500E_2000;
const CONF: usize = BASE; // TARGET2_WORK_EN bit 22 (24 - 2)
const TARGET2_HI: usize = BASE + 0x2C; // [19:0]
const TARGET2_LO: usize = BASE + 0x30;
const TARGET2_CONF: usize = BASE + 0x3C; // PERIOD [25:0], PERIOD_MODE bit 30, TIMER_UNIT_SEL bit 31 (0 = unit 0)
const COMP2_LOAD: usize = BASE + 0x58;
const INT_ENA: usize = BASE + 0x64;
const INT_CLR: usize = BASE + 0x6C;
const INT_ST: usize = BASE + 0x70;
const WORK_EN: u32 = 1 << 22;
const INT2: u32 = 1 << 2;

/// TARGET2_HI / TARGET2_LO for an alarm at `at` ticks (the counter is 52 bits).
pub const fn target_words(at: u64) -> (u32, u32) {
    (((at >> 32) as u32) & 0xF_FFFF, at as u32)
}

/// Fire once when unit 0 reaches `at` (ticks of `psram::systimer::now_ticks`), with its interrupt enabled and any
/// earlier one cleared. A target already passed fires at once on the P4 (systimer_ll.h
/// `SYSTIMER_LL_ALARM_MISS_COMPENSATE`); callers still arm ahead of now, as IDF does.
pub fn arm(at: u64) {
    let (hi, lo) = target_words(at);
    // SAFETY: SYSTIMER comparator 2 and its interrupt bits; nothing else in the kernel uses comparator 2.
    unsafe {
        modify32(CONF, WORK_EN, 0);
        write32(TARGET2_CONF, 0); // unit 0, one-shot
        write32(TARGET2_HI, hi);
        write32(TARGET2_LO, lo);
        write32(COMP2_LOAD, 1);
        write32(INT_CLR, INT2);
        modify32(INT_ENA, 0, INT2);
        modify32(CONF, 0, WORK_EN);
    }
}

/// The alarm's interrupt is up (INT_ST: raw and enabled).
pub fn fired() -> bool {
    // SAFETY: SYSTIMER INT_ST, a read without side effects.
    unsafe { read32(INT_ST) & INT2 != 0 }
}

/// Acknowledge the alarm at the peripheral: its source level drops.
pub fn clear() {
    // SAFETY: SYSTIMER INT_CLR, write-1-to-clear of comparator 2's bit.
    unsafe { write32(INT_CLR, INT2) };
}

/// Comparator 2 off, its interrupt disabled and cleared.
pub fn disarm() {
    // SAFETY: as `arm`.
    unsafe {
        modify32(INT_ENA, INT2, 0);
        modify32(CONF, WORK_EN, 0);
        write32(INT_CLR, INT2);
    }
}

/// Unit 0 now, as `arm` takes it.
pub fn now() -> Option<u64> {
    systimer::now_ticks()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_are_the_idf_ones() {
        // systimer_reg.h hw_ver1: TARGET2_HI 0x2c, TARGET2_LO 0x30, TARGET2_CONF 0x3c, COMP2_LOAD 0x58, INT_ENA 0x64,
        // INT_CLR 0x6c, INT_ST 0x70; TARGET2_WORK_EN bit 22, TARGET2_INT_* bit 2.
        assert_eq!(
            [TARGET2_HI, TARGET2_LO, TARGET2_CONF, COMP2_LOAD, INT_ENA, INT_CLR, INT_ST].map(|a| a - BASE),
            [0x2C, 0x30, 0x3C, 0x58, 0x64, 0x6C, 0x70]
        );
        assert_eq!((WORK_EN, INT2), (1 << 22, 1 << 2));
        assert_eq!(CONF, systimer::CONF);
    }

    #[test]
    fn the_target_splits_into_20_and_32_bits() {
        assert_eq!(target_words(0x1_2345_6789), (0x1, 0x2345_6789));
        assert_eq!(target_words(u64::MAX), (0xF_FFFF, 0xFFFF_FFFF), "the counter has 52 bits");
    }
}
