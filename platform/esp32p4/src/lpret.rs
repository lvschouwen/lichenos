//! Evidence for a clock that survives a reset (#764 spike, a dev word only): four words at the top of the LP SRAM and the
//! LP timer's 48-bit counter. The LP domain is not reset by an HP reset, so the words and the counter may carry across a
//! warm reset or a watchdog reset; the `lpret` console word reports whether they did. Nothing here is read by the clock yet.
use crate::mmio::{read32, write32};

const LP_TIMER: usize = 0x5011_2000;
/// The last 16 bytes of the 32 KiB LP SRAM (nothing else in this kernel uses it).
const STORE: usize = 0x5010_8000 + 32 * 1024 - 16;
const MAGIC: u32 = 0x4C50_5254;

/// What the store held, and the counter now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    /// The magic survived: the LP SRAM kept the words across the reset.
    pub kept: bool,
    /// The counter when `arm` ran, and how often it ran since the store was last clear (0 when not `kept`).
    pub armed_ticks: u64,
    pub arms: u32,
    pub now_ticks: u64,
}

/// The LP timer's counter, 48 bits at the slow RC (nominally 136 kHz).
pub fn ticks() -> u64 {
    // SAFETY: LP timer registers of this chip: the snapshot request, then its two result words (as `sleep::arm_timer`).
    unsafe {
        write32(LP_TIMER + 0x10, 1 << 28);
        u64::from(read32(LP_TIMER + 0x14)) | u64::from(read32(LP_TIMER + 0x18) & 0xFFFF) << 32
    }
}

/// The store and the counter now.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn read() -> Reading {
    // SAFETY: four aligned words inside the LP SRAM, readable in M-mode.
    let (m, lo, hi, n) = unsafe { (read32(STORE), read32(STORE + 4), read32(STORE + 8), read32(STORE + 12)) };
    let kept = m == MAGIC;
    let (armed_ticks, arms) = if kept { (u64::from(lo) | u64::from(hi) << 32, n) } else { (0, 0) };
    Reading { kept, armed_ticks, arms, now_ticks: ticks() }
}

/// Writes the magic and the counter now (the arm count goes up by one when the magic was already there).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn arm() -> Reading {
    let before = read();
    let t = before.now_ticks;
    // SAFETY: as `read`; the words are written only by this function.
    unsafe {
        write32(STORE + 4, t as u32);
        write32(STORE + 8, (t >> 32) as u32);
        write32(STORE + 12, if before.kept { before.arms.wrapping_add(1) } else { 1 });
        write32(STORE, MAGIC);
    }
    before
}
