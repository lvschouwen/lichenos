//! The interrupt matrix (#628): one map register per peripheral source and core, holding the CLIC id the source
//! drives (hw_ver1 interrupt_core0_reg.h: source n at base + 4 * n, 0x000..0x1FC; core 1's matrix is core 0's +
//! 0x800). The map field (bits 5:0) is the CLIC id itself, the external line + 16, as IDF `intr_matrix_route` writes
//! it; 0 (ETS_INVALID_INUM on the P4) is "not routed": CLIC id 0 is an internal line the kernel never enables.
//!
//! Routing is core 0's only: `route` and `unroute` write core 0's matrix, so core 1 (U-mode apps) can never be handed
//! a peripheral line. Core 1's matrix is only swept (`sweep`) and read, from core 0; its doorbell stays (core1.rs).
use crate::mmio::{read32, write32};

const CORE0: usize = 0x500D_6000; // DR_REG_INTERRUPT_CORE0_BASE
const CORE1: usize = 0x500D_6800; // DR_REG_INTERRUPT_CORE1_BASE
/// INTERRUPT_CORE0_INTR_STATUS_REG_0..3: the raw level of every source, 32 per word.
const STATUS: usize = 0x200;
pub const MAP_MASK: u32 = 0x3F;
pub const UNROUTED: u32 = 0;
/// Sources with a map register on revision 1.x (the kernel's `lichen_kcore::irq::SOURCES`).
pub const SOURCES: usize = 128;
/// CLIC ids the matrix may drive: the 32 external lines (`clic::EXT_BASE` ..).
const EXT_IDS: core::ops::Range<usize> = crate::clic::EXT_BASE..crate::clic::LINES;

/// Source numbers (IDF 6.1 soc/esp32p4/include/soc/interrupts.h, `ETS_*_INTR_SOURCE`).
pub mod src {
    /// ETS_I2C0_INTR_SOURCE (the enum counts 44 once the TSENS alias line is not counted).
    pub const I2C0: u8 = 44;
    pub const SYSTIMER_TARGET2: u8 = 55;
    pub const GPIO_INTR0: u8 = 74;
    /// FROM_CPU_INTR0..3: the crosscore doorbells (hart n rings source 79 + n, core1.rs).
    pub const FROM_CPU0: u8 = 79;
    pub const FROM_CPU1: u8 = 80;
    pub const FROM_CPU2: u8 = 81;
    pub const FROM_CPU3: u8 = 82;
}

/// The sources the kernel keeps for itself, as the kernel's `lichen_kcore::irq::Table::new` takes them: the four FROM_CPU
/// sources (two doorbells today, two spare that only the kernel may raise).
pub const KERNEL_SOURCES: [u32; SOURCES / 32] = {
    let mut m = [0u32; SOURCES / 32];
    let mut s = src::FROM_CPU0 as usize;
    while s <= src::FROM_CPU3 as usize {
        m[s / 32] |= 1 << (s % 32);
        s += 1;
    }
    m
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Core {
    C0,
    C1,
}

/// The map register of `source` in `core`'s matrix.
pub const fn map_addr(core: Core, source: usize) -> Option<usize> {
    if source >= SOURCES {
        return None;
    }
    let base = match core {
        Core::C0 => CORE0,
        Core::C1 => CORE1,
    };
    Some(base + 4 * source)
}

/// The CLIC id `source` drives on `core` (0: not routed).
pub fn map(core: Core, source: usize) -> u32 {
    match map_addr(core, source) {
        // SAFETY: a map register of this chip's interrupt matrix, a read without side effects.
        Some(a) => unsafe { read32(a) & MAP_MASK },
        None => UNROUTED,
    }
}

fn set(core: Core, source: usize, id: u32) -> bool {
    let Some(a) = map_addr(core, source) else { return false };
    // SAFETY: a map register of this chip's matrix; the caller owns the source (the kcore table, or the sweep at init
    // before anything is routed).
    unsafe {
        write32(a, id & MAP_MASK);
        read32(a) & MAP_MASK == id & MAP_MASK
    }
}

/// Route `source` to CLIC id `id` on core 0 (an external line, 16..47). Returns whether the map read back. The line
/// must be masked in the CLIC first.
pub fn route(source: usize, id: usize) -> bool {
    if !EXT_IDS.contains(&id) {
        return false;
    }
    set(Core::C0, source, id as u32)
}

/// Unroute `source` on core 0. Returns whether the map read back as unrouted.
pub fn unroute(source: usize) -> bool {
    set(Core::C0, source, UNROUTED)
}

/// Unroute every source of `core`'s matrix but `keep` (its doorbell). Returns how many were routed before, so a
/// boot that inherited routes (the ROM, a stage, an earlier kernel before a software reset) is visible in the log.
pub fn sweep(core: Core, keep: usize) -> u32 {
    let mut stale = 0;
    for s in (0..SOURCES).filter(|&s| s != keep) {
        if map(core, s) != UNROUTED {
            stale += 1;
            set(core, s, UNROUTED);
        }
    }
    stale
}

/// Sources of `core`'s matrix routed anywhere, as a bitmap (bit n of word n / 32).
pub fn routed(core: Core) -> [u32; SOURCES / 32] {
    let mut m = [0u32; SOURCES / 32];
    for s in (0..SOURCES).filter(|&s| map(core, s) != UNROUTED) {
        m[s / 32] |= 1 << (s % 32);
    }
    m
}

/// The raw level of `source` (core 0's status words; the level is the same for both cores).
pub fn level(source: usize) -> bool {
    if source >= SOURCES {
        return false;
    }
    // SAFETY: INTR_STATUS_REG_n of core 0's matrix, a read without side effects.
    let w = unsafe { read32(CORE0 + STATUS + 4 * (source / 32)) };
    w & (1 << (source % 32)) != 0
}

/// HP_SYSTEM_CPU_INT_FROM_CPU_0..3_REG (hp_system_reg.h hw_ver1, + 0x10 .. + 0x1C): source FROM_CPU_INTRn is up
/// while its register holds 1. 0 and 1 are the doorbells (core1.rs); the kernel raises 2 only in a bench row, as a
/// source it controls without any device.
const FROM_CPU_REG: [usize; 4] = [0x500E_5010, 0x500E_5014, 0x500E_5018, 0x500E_501C];

/// Drive FROM_CPU_INTR2 (`src::FROM_CPU2`), a software-raised source, and read it back.
pub fn soft_source(up: bool) -> bool {
    // SAFETY: HP_SYSTEM's FROM_CPU_2 register, which nothing else in the kernel uses; a store only drives the source.
    unsafe {
        write32(FROM_CPU_REG[2], up as u32);
        read32(FROM_CPU_REG[2]) & 1 == up as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_registers_are_the_idf_ones() {
        // interrupt_core0_reg.h (hw_ver1): SYSTIMER_TARGET2 0xdc, GPIO_INT0 0x128, CPU_INT_FROM_CPU_0 0x13c; the last
        // revision-1 map register is ASSIST_DEBUG at 0x1fc. Core 1's matrix is at + 0x800.
        assert_eq!(map_addr(Core::C0, src::SYSTIMER_TARGET2 as usize), Some(CORE0 + 0xDC));
        assert_eq!(map_addr(Core::C0, src::GPIO_INTR0 as usize), Some(CORE0 + 0x128));
        assert_eq!(map_addr(Core::C0, src::FROM_CPU0 as usize), Some(CORE0 + 0x13C));
        assert_eq!(map_addr(Core::C1, src::FROM_CPU1 as usize), Some(CORE1 + 0x140));
        assert_eq!(map_addr(Core::C0, 127), Some(CORE0 + 0x1FC));
        assert_eq!(map_addr(Core::C0, 128), None, "status registers start at 0x200");
        assert_eq!(CORE0 + STATUS, 0x500D_6200);
    }

    #[test]
    fn the_soft_sources_are_hp_system_from_cpu() {
        assert_eq!(FROM_CPU_REG[..2], [0x500E_5010, 0x500E_5014], "core1.rs's doorbell registers");
        assert_eq!(FROM_CPU_REG[2], 0x500E_5018);
    }

    #[test]
    fn the_doorbell_maps_agree_with_core1_rs() {
        assert_eq!(map_addr(Core::C0, src::FROM_CPU0 as usize), Some(crate::core1::doorbell_map(0).unwrap()));
        assert_eq!(map_addr(Core::C1, src::FROM_CPU1 as usize), Some(crate::core1::doorbell_map(1).unwrap()));
    }

    #[test]
    fn only_external_lines_are_routable() {
        assert_eq!(EXT_IDS, 16..48);
    }

    #[test]
    fn the_kernel_keeps_the_four_from_cpu_sources() {
        extern crate std;
        let k: std::vec::Vec<usize> = (0..SOURCES).filter(|s| KERNEL_SOURCES[s / 32] & (1 << (s % 32)) != 0).collect();
        assert_eq!(k, [79, 80, 81, 82]);
    }
}
