//! The PSRAM windows the probe's suites use, and the one window the cache autoload sections may cover (#648 P3b). They live here, not
//! in probe-perf, so the host tests check what the image really uses: the autoload section must stay inside memory the probe owns
//! (mapped, outside the #620 hole, clear of the chip end) because a prefetch that strays reads memory nothing asked for.
use lichen_platform_esp32p4::psram::map::{cached_range, overlaps_excluded, MAPPED_BYTES};

pub const CHIP: usize = 32 << 20;
pub const PSRAM_OFFSETS: Offsets = Offsets {
    read: 0x100_0000,
    write: 0x140_0000,
    copy_dst: 0x180_0000,
    perm: 0x1C0_0000,
    chase: 0x80_0000,
    // the DMA benches run after the chase rings and reuse their 8 MB
    dma: 0x80_0000,
    park: 0xC0_0000,
};
// Every window lies inside the 32 MB chip (an offset past it is not memory: #648's first ring test found that out), clear of the
// others it runs beside, and outside the hole 0x54_0000-0x5C_0000, which only the integrity suite writes.
const _: () = {
    let o = &PSRAM_OFFSETS;
    assert!(o.read + (4 << 20) <= o.write && o.write + (4 << 20) <= o.copy_dst && o.copy_dst + (4 << 20) <= o.perm);
    assert!(o.perm + (1 << 20) <= CHIP);
    assert!(o.chase + (8 << 20) <= o.read && o.chase >= 0x5C_0000);
    assert!(o.dma + (8 << 20) <= o.read);
    // the park test runs after the rings and reuses their window: the CPU region at `park` (1 MB, holds 0xC4AB4C, the #569 flip address) and
    // the DMA region 2 MB above it (1 MB)
    assert!(o.park >= o.chase && o.park + (3 << 20) <= o.chase + (8 << 20));
};
/// Where each test uses the chip (all outside the hole 0x54_0000-0x5C_0000, which only the integrity suite writes).
pub struct Offsets {
    pub read: usize,
    pub write: usize,
    pub copy_dst: usize,
    pub perm: usize,
    pub chase: usize,
    pub dma: usize,
    pub park: usize,
}

/// The autoload window: from the chase ring to the end of the permutation scratch, every region the A/B kernels touch (the ring, the
/// three 4 MB streams, the code copy in the scratch). One section covers it; the other three stay off.
pub const AUTOLOAD_START: usize = PSRAM_OFFSETS.chase;
pub const AUTOLOAD_END: usize = PSRAM_OFFSETS.perm + (1 << 20);
/// A prefetch runs at most this far past a section's end or before its start: the window plus this guard must still be owned memory.
pub const AUTOLOAD_GUARD: usize = 64 << 10;
/// The retention probe's section: 64 KB at the start of the park region, small on purpose (it stays armed across a reset).
pub const RETAIN_START: usize = PSRAM_OFFSETS.park;
pub const RETAIN_LEN: usize = 64 << 10;

/// Is `[off, off + len)` mapped, outside the hole, and does it keep `AUTOLOAD_GUARD` clear of both on each side?
pub const fn owned_with_guard(off: usize, len: usize) -> bool {
    let (Some(lo), Some(hi)) = (off.checked_sub(AUTOLOAD_GUARD), off.checked_add(len + AUTOLOAD_GUARD)) else {
        return false;
    };
    hi <= MAPPED_BYTES && !overlaps_excluded(lo, hi - lo)
}

/// The cached-alias virtual range of a window (what the section registers hold), `None` if it is not mapped.
pub const fn virt(off: usize, len: usize) -> Option<(u32, u32)> {
    match cached_range(off, len) {
        Some(a) => Some((a as u32, len as u32)),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lichen_platform_esp32p4::psram::map::CACHED_BASE;

    #[test]
    fn the_autoload_window_is_owned_memory() {
        let len = AUTOLOAD_END - AUTOLOAD_START;
        assert!(owned_with_guard(AUTOLOAD_START, len));
        assert_eq!(virt(AUTOLOAD_START, len), Some(((CACHED_BASE + AUTOLOAD_START) as u32, len as u32)));
        assert!(!overlaps_excluded(AUTOLOAD_START, len));
        const { assert!(AUTOLOAD_END + AUTOLOAD_GUARD <= CHIP) };
    }

    #[test]
    fn every_ab_region_is_inside_the_window() {
        let o = &PSRAM_OFFSETS;
        for (off, len) in
            [(o.chase, 8 << 20), (o.read, 4 << 20), (o.write, 4 << 20), (o.copy_dst, 4 << 20), (o.perm, 1 << 20)]
        {
            assert!(off >= AUTOLOAD_START && off + len <= AUTOLOAD_END, "{off:#x}");
        }
    }

    #[test]
    fn the_guard_catches_the_hole_and_the_chip_end() {
        assert!(
            !owned_with_guard(0x5C_0000, 1 << 20),
            "starts right at the hole's end: a descending prefetch would enter it"
        );
        assert!(owned_with_guard(0x5C_0000 + AUTOLOAD_GUARD, 1 << 20));
        assert!(!owned_with_guard(0x50_0000, 0x20_0000), "overlaps the hole");
        assert!(!owned_with_guard(CHIP - (1 << 20), 1 << 20), "ends at the chip end");
        assert!(!owned_with_guard(0, 1 << 20), "no room before the start");
    }

    #[test]
    fn the_retention_section_is_small_and_owned() {
        const { assert!(RETAIN_LEN <= 64 << 10) };
        assert!(owned_with_guard(RETAIN_START, RETAIN_LEN));
        assert!(virt(RETAIN_START, RETAIN_LEN).is_some());
    }
}
