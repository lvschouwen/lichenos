//! LP_STORE13, the boot stage's backstop (#615, review-615b C3): the stage counts its jumps there (survives SW, panic
//! and WDT system resets), the kernel confirms a stable boot by writing `select::BACKSTOP_CONFIRMED`. Register:
//! LP_SYSTEM_REG_LP_STORE13 (lp_system_reg.h hw_ver1: DR_REG_LP_SYS_BASE = DR_REG_LPAON_BASE 0x5011_0000, + 0x60),
//! the stage's own (boot-esp32p4 hw.rs). Nothing else in the kernel uses it.
use crate::mmio::{read32, write32};
use boot_core::select::BACKSTOP_CONFIRMED;

const LP_STORE13: usize = 0x5011_0060;

/// The backstop as the stage left it.
pub fn read() -> u32 {
    // SAFETY: an LP_SYSTEM general-purpose store register, a read without side effects.
    unsafe { read32(LP_STORE13) }
}

/// Confirm the boot: clear the jump counts. True when the value reads back.
pub fn confirm() -> bool {
    // SAFETY: the stage's backstop register; no write protection, nothing else in the kernel uses it.
    unsafe { write32(LP_STORE13, BACKSTOP_CONFIRMED) };
    read() == BACKSTOP_CONFIRMED
}
