//! The PSRAM controller's ECC registers at their reset values (#917), which the P4 stage writes before every kernel
//! jump. The kernel turns the MSPI ECC on, and those registers survive a software reset; a kernel from before #917
//! clears only PMS region 0's ECC bit, so after a warm reset (a crash-loop fallback to the other slot) it would run with
//! region 1 still in ECC mode and corrupt the memory there. With this table applied first, every kernel starts from the
//! reset state and its own init sets what it wants. The values are the platform's `psram::regs::ECC_OFF` (a platform
//! host test compares the two): (address, mask of the bits written, their value).
//!
//! Only PSRAM controller registers (SPIMEM2, the cache side), whose module clock is on from reset (HP_SYS_CLKRST
//! `PSRAM_SYS_CLK_EN` default 1). Nothing here touches PSRAM itself, its MMU or the eFuse controller.

/// DR_REG_PSRAM_MSPI0_BASE.
pub const SPIMEM2: u32 = 0x5008_E000;

pub const ECC_OFF: [(u32, u32, u32); 10] = [
    (SPIMEM2 + 0x140, 0x07FF_FFFF, 0),           // PMS region 0 start
    (SPIMEM2 + 0x150, 0x0000_7FFF, 0x1000),      // PMS region 0 size
    (SPIMEM2 + 0x144, 0x07FF_FFFF, 0x00FF_FFFF), // PMS region 1 start
    (SPIMEM2 + 0x154, 0x0000_7FFF, 0x1000),      // PMS region 1 size
    (SPIMEM2 + 0x1A0, 0x0000_7000, 0x0000_3000), // ECC CS hold
    (SPIMEM2 + 0x1A0, 0x0000_8000, 0x0000_8000), // skip the page corner
    (SPIMEM2 + 0x1A0, 0x0001_0000, 0),           // 16-to-18 off
    (SPIMEM2 + 0x174, 0x0012_0000, 0),           // address conversion and error counting off
    (SPIMEM2 + 0x130, 0x7, 0x3),                 // region 0: read, write, no ECC
    (SPIMEM2 + 0x134, 0x7, 0x3),                 // region 1: read, write, no ECC
];

/// `ECC_OFF` applied as read-modify-writes through `rd` and `wr` (the stage's MMIO, a test's fake).
pub fn apply(mut rd: impl FnMut(u32) -> u32, mut wr: impl FnMut(u32, u32)) {
    for &(a, m, v) in &ECC_OFF {
        let w = (rd(a) & !m) | v;
        wr(a, w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_ecc_enable_ends_clear_whatever_the_registers_held() {
        for start in [0u32, u32::MAX, 0x0001_0004] {
            let mut regs = [(0u32, start); 8];
            let mut n = 0;
            let mut find = |a: u32, regs: &mut [(u32, u32); 8]| {
                regs[..n].iter().position(|r| r.0 == a).unwrap_or_else(|| {
                    regs[n] = (a, start);
                    n += 1;
                    n - 1
                })
            };
            for &(a, m, v) in &ECC_OFF {
                let i = find(a, &mut regs);
                regs[i].1 = (regs[i].1 & !m) | v;
            }
            let g = |a: u32| regs.iter().find(|r| r.0 == a).unwrap().1;
            assert_eq!(g(SPIMEM2 + 0x1A0) & (1 << 16), 0, "16-to-18");
            assert_eq!(g(SPIMEM2 + 0x174) & (1 << 20), 0, "address conversion");
            assert_eq!(g(SPIMEM2 + 0x130) & 4, 0, "region 0 ECC");
            assert_eq!(g(SPIMEM2 + 0x134) & 4, 0, "region 1 ECC");
        }
    }

    #[test]
    fn apply_writes_each_register_through_the_closures_and_only_its_bits() {
        let mut writes = std::vec::Vec::new();
        apply(|_| 0xFFFF_FFFF, |a, w| writes.push((a, w)));
        assert_eq!(writes.len(), ECC_OFF.len());
        for ((a, w), &(ea, m, v)) in writes.iter().zip(ECC_OFF.iter()) {
            assert_eq!((*a, *w), (ea, !m | v));
        }
    }
}
