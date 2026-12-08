//! ESP32-P4 facts the stage needs that are not part of the chip-independent boot path (review-615b L2). Here rather
//! than in boot-esp32p4 so the maths keeps its host test (the chip crate builds for the target only).

/// L2MEM ends here (ESP32-P4 rev < 3); the L2 cache carve takes the top of it.
pub const L2MEM_END: u32 = 0x4FFC_0000;

/// First byte of the L2 cache carve from CACHE_L2_CACHE_CACHESIZE_CONF_REG (one-hot, bit n = 256 << n bytes; kernel
/// kcore l2.rs). `None` unless exactly one bit of 0..=12 is set: the stage then does not know where the cache sits
/// and must not stage.
pub fn l2_carve_start(reg: u32) -> Option<u32> {
    if reg & !0x1FFF != 0 || reg.count_ones() != 1 {
        return None;
    }
    L2MEM_END.checked_sub(256u32 << reg.trailing_zeros())
}

/// HP_SYS_CLKRST_HP_RST_EN0_REG bit 8, HP_SYS_CLKRST_REG_RST_EN_CORE1_GLOBAL (hp_sys_clkrst_reg.h hw_ver1): set holds
/// HP core 1 in reset, the power-on state.
pub const RST_EN_CORE1: u32 = 1 << 8;

/// What the stage does to HP core 1 at entry (#695), from RST_EN0 as found: the kernel's `core1::reclaim` (#692)
/// decision. `None`: core 1 is held in reset already (power-on), only the boot word is cleared. `Some(v)`: core 1 is
/// out of reset (left so by a software or RWDT system reset) and may run the previous kernel's `_start1` over the RAM
/// the stage is about to reload; pulse its LP_CLKRST reset, then write `v` (RST_EN0 with bit 8 set, the rest kept).
/// Same decision as the kernel's `platform/esp32p4/src/core1.rs` `must_reclaim`/`rst_en0_held`; that crate's host test
/// compiles this file in and holds the two equal (review-695 L1). Keep this file free of crate dependencies for it.
pub const fn core1_hold(rst_en0: u32) -> Option<u32> {
    if rst_en0 & RST_EN_CORE1 != 0 {
        None
    } else {
        Some(rst_en0 | RST_EN_CORE1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_1_out_of_reset_is_held_and_held_is_left_alone() {
        assert_eq!(core1_hold(RST_EN_CORE1), None); // power-on: already held
        assert_eq!(core1_hold(0xFFFF_FFFF), None);
        assert_eq!(core1_hold(0), Some(RST_EN_CORE1)); // after SW_SYS_RESET (#681 bench: RST_EN0 = 0)
        assert_eq!(core1_hold(0x0000_0A01), Some(0x0000_0B01), "other reset bits kept");
        for v in [0, 0x1234_5678 & !RST_EN_CORE1, !RST_EN_CORE1] {
            let held = core1_hold(v).unwrap();
            assert_eq!(core1_hold(held), None, "idempotent: {v:#x}");
            assert_eq!(held & !RST_EN_CORE1, v & !RST_EN_CORE1);
        }
    }

    #[test]
    fn the_l2_carve_follows_the_size_register() {
        assert_eq!(l2_carve_start(1 << 10), Some(0x4FF8_0000)); // 256 KB, the reset value
        assert_eq!(l2_carve_start(1 << 11), Some(0x4FF4_0000)); // 512 KB: staging would be cache
        assert_eq!(l2_carve_start(1 << 9), Some(0x4FFA_0000));
        for bad in [0, 0b11, 1 << 13, 1 << 31, (1 << 10) | 1] {
            assert_eq!(l2_carve_start(bad), None, "{bad:#x}");
        }
    }
}
