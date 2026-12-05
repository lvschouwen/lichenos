//! ESP32-P4 L2 cache size. L2MEM (768 KB) ends at `L2MEM_END`; the cache carve takes the top of it, so the kernel's
//! NOLOAD memory must end below `L2MEM_END - cache size`. CACHE_L2_CACHE_CACHESIZE_CONF_REG is one-hot: bit n set
//! means 256 << n bytes (bit 0 = 256 B ... bit 10 = 256 KB, the documented reset value, bit 12 = 1 MB).
pub const L2MEM_END: usize = 0x4FFC_0000;

/// Decode the one-hot size register; None when it is not exactly one known bit.
pub fn cache_size_bytes(reg: u32) -> Option<usize> {
    let bits = reg & 0x1FFF;
    if reg != bits || bits.count_ones() != 1 {
        return None;
    }
    Some(256usize << bits.trailing_zeros())
}

/// First address of the cache carve for a given cache size.
pub const fn carve_start(size: usize) -> usize {
    L2MEM_END - size
}

/// Decode CACHE_L2_CACHE_BLOCKSIZE_CONF_REG, also one-hot: bit n set means 8 << n bytes (0x08 = 64 B, the ROM's;
/// 0x10 = 128 B). None when it is not exactly one bit: 0 is a failed read-back here, never a 64 B line (the cache
/// sync path's `line_bytes_from_reg` takes 0 as 64 B, its safe fallback; review-689 L3).
pub fn line_bytes(reg: u32) -> Option<usize> {
    (reg.count_ones() == 1 && reg.trailing_zeros() <= 7).then(|| 8usize << reg.trailing_zeros())
}

/// Prod's L2 (#701, owner decision on #689): 256 KB, 8 ways, 128 B lines, as v2 and #648 C4.
pub const SIZE: usize = 256 << 10;
pub const LINE: usize = 128;
/// `Cache_Set_L2_Cache_Mode` codes for it (IDF: CACHE_SIZE_256K = 10, 8 ways, CACHE_LINE_SIZE_128B = 4).
pub const MODE: (u32, u32, u32) = (10, 8, 4);

/// What to do at boot, before PSRAM is mapped, from the registers as the ROM left them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Plan {
    /// Set `MODE`, then invalidate all.
    Switch,
    /// The line is already the one wanted: nothing to set.
    Keep,
    /// The cache is not 256 KB: setting `MODE` would move the L2MEM carve (`carve_start`) into memory the kernel
    /// image uses. Or the line wanted is not one this code sets. Change nothing; the read-back then fails.
    Refuse,
}

/// The boot plan for an L2 with `want` byte lines (128, or 64 in the gfx-bench comparison image).
pub fn plan(size_reg: u32, block_reg: u32, want: usize) -> Plan {
    if cache_size_bytes(size_reg) != Some(SIZE) {
        Plan::Refuse
    } else if line_bytes(block_reg) == Some(want) {
        Plan::Keep
    } else if want == LINE {
        Plan::Switch
    } else {
        Plan::Refuse
    }
}

/// The read-back after the plan: 256 KB with `want` byte lines, and a block register that is one known bit.
pub fn readback_ok(size_reg: u32, block_reg: u32, want: usize) -> bool {
    cache_size_bytes(size_reg) == Some(SIZE) && line_bytes(block_reg) == Some(want)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn decodes_the_reset_value_and_edges() {
        assert_eq!(cache_size_bytes(1 << 10), Some(256 * 1024));
        assert_eq!(cache_size_bytes(1 << 9), Some(128 * 1024));
        assert_eq!(cache_size_bytes(1), Some(256));
        assert_eq!(cache_size_bytes(1 << 12), Some(1024 * 1024));
    }
    #[test]
    fn rejects_anything_not_one_known_bit() {
        for v in [0, 0b11, 1 << 13, 1 << 31, (1 << 10) | (1 << 31)] {
            assert_eq!(cache_size_bytes(v), None, "{v:#x}");
        }
    }
    #[test]
    fn carve_for_the_default_256k_cache() {
        assert_eq!(carve_start(256 * 1024), 0x4FF8_0000);
    }
    proptest! {
        #[test]
        fn any_single_low_bit_round_trips(n in 0u32..13) {
            prop_assert_eq!(cache_size_bytes(1 << n), Some(256usize << n));
        }
    }

    #[test]
    fn line_bytes_decodes_one_bit_and_refuses_the_rest() {
        assert_eq!(line_bytes(0x08), Some(64));
        assert_eq!(line_bytes(0x10), Some(128));
        assert_eq!(line_bytes(0x20), Some(256));
        for v in [0, 0x18, 0x100, 1 << 31] {
            assert_eq!(line_bytes(v), None, "{v:#x}");
        }
    }

    const K256: u32 = 1 << 10;

    #[test]
    fn the_plan_switches_the_roms_64b_line_and_keeps_a_128b_one() {
        assert_eq!(plan(K256, 0x08, LINE), Plan::Switch);
        assert_eq!(plan(K256, 0x10, LINE), Plan::Keep);
        // A block register that reads 0 is not 128 B: switch (and the read-back decides).
        assert_eq!(plan(K256, 0, LINE), Plan::Switch);
        // The gfx-bench 64 B comparison image keeps the ROM's line and never sets one.
        assert_eq!(plan(K256, 0x08, 64), Plan::Keep);
        assert_eq!(plan(K256, 0x10, 64), Plan::Refuse);
    }

    #[test]
    fn the_plan_never_resizes_the_cache() {
        for size in [0, 1 << 9, 1 << 11, 1 << 12, K256 | 1] {
            assert_eq!(plan(size, 0x08, LINE), Plan::Refuse, "{size:#x}");
        }
    }

    #[test]
    fn the_readback_wants_256k_and_the_line_and_never_takes_0_as_64b() {
        assert!(readback_ok(K256, 0x10, 128));
        assert!(readback_ok(K256, 0x08, 64));
        assert!(!readback_ok(K256, 0x08, 128), "the ROM's 64 B line is a failed switch, not a fallback");
        assert!(!readback_ok(K256, 0, 128));
        assert!(!readback_ok(K256, 0, 64), "block register 0 is not a 64 B line");
        assert!(!readback_ok(K256, 0x18, 128));
        assert!(!readback_ok(1 << 9, 0x10, 128));
    }

    #[test]
    fn line_bytes_matches_the_platform_decoder_on_one_bit_values() {
        // platform psram::map::line_bytes_from_reg: 1 << (tz + 3) for a nonzero register.
        for n in 0..8 {
            assert_eq!(line_bytes(1 << n), Some(1usize << (n + 3)));
        }
    }
}
