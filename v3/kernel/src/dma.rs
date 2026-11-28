//! The kernel's one DMA map (#622, review-622 A4): every DMA buffer the kernel hands an engine comes from
//! `map().buf(..)`, checked against the kernel image and NOLOAD memory minus the U stub page, and against every range
//! a process can be granted (the U stub page, both app slots, the PSRAM arena). No kernel driver uses DMA yet; the
//! first one goes through here.
use crate::platform::hw;
use hw::dma::{DmaMap, Span};
use lichen_kcore::slots;

extern "C" {
    static _load_start: u8;
    static _noload_end: u8;
    static _utext: u8;
    static _eutext: u8;
}

/// The kernel's image through its NOLOAD end.
pub fn image() -> (usize, usize) {
    // SAFETY: linker symbols; only their addresses are used.
    unsafe { (&_load_start as *const u8 as usize, &_noload_end as *const u8 as usize) }
}
/// The U stub page (inside the image).
pub fn utext() -> usize {
    // SAFETY: a linker symbol; only its address is used.
    unsafe { &_utext as *const u8 as usize }
}

pub fn map() -> DmaMap {
    let (lo, hi) = image();
    // SAFETY: a linker symbol; only its address is used.
    let eutext = unsafe { &_eutext as *const u8 as usize };
    let slots_end = slots::SLOT_DATA + slots::SLOTS * slots::SLOT_LEN;
    let arena = hw::psram::map::CACHED_BASE;
    DmaMap::new(
        Span::new(lo as u32, hi as u32),
        Span::new(utext() as u32, eutext as u32),
        Span::new(slots::SLOT_TEXT as u32, slots_end as u32),
        Span::new(arena as u32, (arena + hw::psram::map::MAPPED_BYTES) as u32),
    )
}
