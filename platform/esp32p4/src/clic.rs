//! The CLIC of the running core (clic_reg.h; the other core's window is at +0x10000). Line `id` has four bytes at
//! CTRL + 4 * id: ip, ie, attr, ctl. Rules (#612): the threshold is MMIO here, not a CSR, and a write takes effect only
//! after a read-back (interrupt_clic.h).
use crate::mmio::{read32, read8, write32, write8};

const BASE: usize = 0x2080_0000;
const THRESH: usize = BASE + 0x8;
const CTRL: usize = BASE + 0x1000;
/// attr: mode M (bits 7:6 = 3), level-triggered (2:1 = 0), not vectored (bit 0 = 0, so it lands at the mtvec base).
pub const ATTR_M_LEVEL: u8 = 0xC0;
/// attr: mode M, positive edge (trig bit 1, IDF `interrupt_clic_ll_get_type`), not vectored.
pub const ATTR_M_EDGE: u8 = 0xC2;
/// The highest level.
pub const CTL_MAX: u8 = 0xFF;
/// CLIC id of external line 0 (IDF `RV_EXTERNAL_INT_OFFSET`): ids EXT_BASE..LINES are the lines the matrix feeds.
pub const EXT_BASE: usize = 16;

/// CLIC interrupt ids the P4 has: 16 internal (0..15, the timer is 7) plus 32 external, which sit at id n + 16 (IDF
/// csr_clic.h `RV_EXTERNAL_INT_OFFSET`, interrupt_clic.c), so ids run 0..47 (review M-a: 32 was the external count
/// only). An id past it is ignored: the id can come from an mcause code (up to 0xFFF), and a write 4 * id bytes past
/// the window start would hit unrelated registers.
pub const LINES: usize = 16 + 32;

const fn byte(id: usize, b: usize) -> usize {
    CTRL + 4 * id + b
}

/// Configure a line (masked while it is set up).
pub fn configure(id: usize, attr: u8, ctl: u8) {
    if id >= LINES {
        return;
    }
    // SAFETY: this core's CLIC line bytes; ie goes off first so a half-configured line cannot fire.
    unsafe {
        write8(byte(id, 1), 0);
        write8(byte(id, 2), attr);
        write8(byte(id, 3), ctl);
    }
}

pub fn set_enabled(id: usize, on: bool) {
    if id >= LINES {
        return;
    }
    // SAFETY: this core's CLIC ie byte for the line.
    unsafe { write8(byte(id, 1), on as u8) };
}

/// Clear a line's pending bit (an edge line's; a level line's ip follows its source).
pub fn clear_pending(id: usize) {
    if id >= LINES {
        return;
    }
    // SAFETY: this core's CLIC ip byte for the line.
    unsafe { write8(byte(id, 0), 0) };
}

/// Mask every external line of this core but `keep` (the doorbell, or `LINES` for none). For the parks and the
/// fault path: they rely on the tick and the doorbell being the only lines that can wake the hart (review-659 H2).
pub fn mask_external(keep: usize) {
    for id in (EXT_BASE..LINES).filter(|&id| id != keep) {
        set_enabled(id, false);
    }
}

/// ip, ie, attr, ctl of a line.
pub fn line(id: usize) -> [u8; 4] {
    if id >= LINES {
        return [0; 4];
    }
    // SAFETY: reads of this core's CLIC line bytes.
    core::array::from_fn(|b| unsafe { read8(byte(id, b)) })
}

/// Write the threshold and read it back (the read makes it take effect). Returns the value read.
pub fn set_threshold(v: u32) -> u32 {
    // SAFETY: this core's CLIC threshold register.
    unsafe {
        write32(THRESH, v);
        read32(THRESH)
    }
}
