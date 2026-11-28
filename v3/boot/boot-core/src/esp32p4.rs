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

#[cfg(test)]
mod tests {
    use super::*;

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
