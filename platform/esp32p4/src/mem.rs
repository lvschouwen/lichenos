//! The memory map of the v3 kernel on the ESP32-P4 (#611, #658, #662), as used by `kernel/link-esp32p4.ld` and checked
//! again on the finished image by `v3/tools/check_image.py` (whose test reads this file). Keep the three in step;
//! `docs/v3-memory-map.md` is the table and names the assert behind each row.
//!
//! L2MEM, low to high: the stage's handoff page, the loaded kernel (`LOAD_BASE..LOAD_LIMIT`), the ROM's data and
//! stack, the kernel's NOLOAD memory (bss, stacks), the fixed L2MEM app slots and the L2 cache carve. Only a check image has
//! app slots; in every other image the kernel's NOLOAD memory runs on through them to the carve (#852). The regions tile L2MEM without a gap or an overlap (asserted below). #740 moved the handoff
//! page to the base of L2MEM and the load window down to just above it (the free 60 KB went to the kernel).

/// Start of L2MEM.
pub const L2MEM_BASE: usize = 0x4FF0_0000;
/// The stage's handoff page (trampoline, its stack, the BootInfo at `boot_core::bootinfo::ADDR_ESP32P4`): the kernel
/// links nothing here, so the BootInfo survives until the kernel copies it. M-mode only like the rest of L2MEM: PMA
/// entry 0 covers it, no U grant reaches it.
pub const HANDOFF_BASE: usize = 0x4FF0_0000;
/// The image loads from here (#740). That load-ram and the ROM leave 0x4FF00000..0x4FF10000 alone is what the #740
/// probe-low image checks on the badge.
pub const LOAD_BASE: usize = 0x4FF0_1000;
/// The loaded image must end below this: IDF's own bound for what the ROM loads (the ROM stack at 0x4FF3AFC0 is above it).
/// Since #658 this covers the window where the ROM puts the v3 boot stage (0x4FF28ED0..0x4FF3ABD0): the stage stages the
/// kernel at `NOLOAD_BASE` and a trampoline in the handoff page copies it here (#615).
pub const LOAD_LIMIT: usize = 0x4FF3_ABD0;
/// NOLOAD memory starts here: nothing the ROM writes while loading reaches it. `LOAD_LIMIT..NOLOAD_BASE` is the ROM's
/// data and stack (rev < 3), never written.
pub const NOLOAD_BASE: usize = 0x4FF4_0000;
/// A check image's kernel NOLOAD memory (bss, both harts' stacks) ends here, where its app slots begin. Every other
/// image may run on to `NOLOAD_LIMIT` (#852), so nothing may be placed at a fixed address above this one there.
pub const KERNEL_NOLOAD_LIMIT: usize = 0x4FF6_0000;
/// The fixed L2MEM app slots (`lichen_kcore::slots`; check images only, #662b): text at 0x4FF60000, data at 0x4FF70000
/// (the U data page). In every other image the kernel's bss and stacks may run into this range (#852).
pub const SLOTS_BASE: usize = KERNEL_NOLOAD_LIMIT;
pub const UDATA: usize = 0x4FF7_0000;
/// NOLOAD memory ends here: the carve of the 256 KB cache that the P4 reset value implies (0x4FFC0000 - 256 KB).
/// The kernel reads the real size at boot and CHECKs it.
pub const NOLOAD_LIMIT: usize = 0x4FF8_0000;
/// End of L2MEM (768 KB); `NOLOAD_LIMIT..L2MEM_END` is the L2 cache.
pub const L2MEM_END: usize = 0x4FFC_0000;

/// PSRAM cached alias (the only CPU write path) and its uncached alias (read-only for M by PMA entry 6, #662).
pub const PSRAM_CACHED: usize = 0x4800_0000;
pub const PSRAM_UNCACHED: usize = 0x8800_0000;
/// The uncached alias of L2MEM: reads only (mailbox evidence), no PMA entry; U is kept out by PMP and APM.
pub const L2MEM_UNCACHED: usize = 0x8FF0_0000;

/// The display framebuffer (#684), physical PSRAM `(offset, bytes)`: 16 whole MMU pages in kernel PSRAM
/// (0..0x28_0000, kcore `palloc::KERNEL_PSRAM`, #748), one page above the chip's base (the K0 guard page). kcore
/// `palloc::DISPLAY_FB` is the same (asserted in kernel/src/bringup_map.rs). 720x720 RGB565 fills `FB_BYTES` of it.
pub const PSRAM_DISPLAY_FB: (usize, usize) = (0x1_0000, 0x10_0000);
pub const FB_BYTES: usize = 720 * 720 * 2;
/// Its cached-alias address: what the CPU draws through and what the scan-out DMA reads (the DMA bypasses the cache).
pub const DISPLAY_FB_CACHED: usize = PSRAM_CACHED + PSRAM_DISPLAY_FB.0;
/// The second framebuffer (#632 double buffering): one guard page above FB0, the same size. kcore
/// `palloc::DISPLAY_FB1` is the same (asserted in kernel/src/bringup_map.rs).
pub const PSRAM_DISPLAY_FB1: (usize, usize) = (PSRAM_DISPLAY_FB.0 + PSRAM_DISPLAY_FB.1 + 0x1_0000, 0x10_0000);
pub const DISPLAY_FB1_CACHED: usize = PSRAM_CACHED + PSRAM_DISPLAY_FB1.0;
const _: () = assert!(
    PSRAM_DISPLAY_FB1.1 >= FB_BYTES
        && PSRAM_DISPLAY_FB1.0.is_multiple_of(crate::psram::map::PAGE_BYTES)
        && PSRAM_DISPLAY_FB1.1.is_multiple_of(crate::psram::map::PAGE_BYTES)
        && PSRAM_DISPLAY_FB1.0 + PSRAM_DISPLAY_FB1.1 <= crate::psram::map::EXCLUDED_START
);
const _: () =
    assert!(PSRAM_DISPLAY_FB.1 >= FB_BYTES && PSRAM_DISPLAY_FB.0.is_multiple_of(crate::psram::map::PAGE_BYTES));
const _: () = assert!(PSRAM_DISPLAY_FB.1.is_multiple_of(crate::psram::map::PAGE_BYTES));
const _: () = assert!(PSRAM_DISPLAY_FB.0 + PSRAM_DISPLAY_FB.1 <= crate::psram::map::EXCLUDED_START);

/// The L2MEM regions in address order, `(start, end, name)`; consecutive and covering `L2MEM_BASE..L2MEM_END`. These
/// are a check image's: elsewhere "slots" is more kernel NOLOAD memory (#852).
pub const L2MEM_REGIONS: [(usize, usize, &str); 6] = [
    (HANDOFF_BASE, LOAD_BASE, "handoff"),
    (LOAD_BASE, LOAD_LIMIT, "load"),
    (LOAD_LIMIT, NOLOAD_BASE, "rom"),
    (NOLOAD_BASE, KERNEL_NOLOAD_LIMIT, "noload"),
    (SLOTS_BASE, NOLOAD_LIMIT, "slots"),
    (NOLOAD_LIMIT, L2MEM_END, "l2cache"),
];

const fn tiles() -> bool {
    let r = &L2MEM_REGIONS;
    let mut i = 0;
    while i < r.len() {
        let prev_end = if i == 0 { L2MEM_BASE } else { r[i - 1].1 };
        if r[i].0 != prev_end || r[i].0 >= r[i].1 {
            return false;
        }
        i += 1;
    }
    r[r.len() - 1].1 == L2MEM_END
}
// The map is consistent with itself and with the boot stage, at no image cost (the kcore constants are asserted
// against it in kernel/src/bringup_map.rs).
const _: () = assert!(tiles(), "L2MEM regions must tile L2MEM in order");
// The BootInfo (0x4FF00C00) lies in the handoff page, which the kernel never links over.
const _: () = assert!(
    HANDOFF_BASE <= boot_core::bootinfo::ADDR_ESP32P4 as usize
        && (boot_core::bootinfo::ADDR_ESP32P4 as usize) + boot_core::bootinfo::SIZE <= LOAD_BASE
);
// The stage's staging copy of the window (boot-esp32p4 hw.rs STAGING, at NOLOAD_BASE) ends below the cache carve.
const _: () = assert!(NOLOAD_BASE + (LOAD_LIMIT - LOAD_BASE) <= NOLOAD_LIMIT);
const _: () = assert!(PSRAM_CACHED == crate::psram::map::CACHED_BASE);
const _: () = assert!(PSRAM_UNCACHED == PSRAM_CACHED + crate::psram::map::UNCACHED_OFFSET);
const _: () = assert!(L2MEM_UNCACHED == L2MEM_BASE + crate::mailbox::UNCACHED_OFFSET);

/// The region `a` falls in, by name; None outside L2MEM.
pub fn region_of(a: usize) -> Option<&'static str> {
    L2MEM_REGIONS.iter().find(|r| a >= r.0 && a < r.1).map(|r| r.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_tile_l2mem() {
        assert!(tiles());
        assert_eq!(region_of(0x4FF0_0C00), Some("handoff"));
        assert_eq!(region_of(L2MEM_BASE), Some("handoff"));
        assert_eq!(region_of(0x4FF0_1000), Some("load"));
        assert_eq!(region_of(0x4FF0_FC00), Some("load"), "the pre-#740 handoff page is kernel image now");
        assert_eq!(region_of(LOAD_LIMIT - 1), Some("load"));
        assert_eq!(region_of(LOAD_LIMIT), Some("rom"));
        assert_eq!(region_of(UDATA), Some("slots"));
        assert_eq!(region_of(L2MEM_END - 1), Some("l2cache"));
        assert_eq!(region_of(L2MEM_END), None);
        assert_eq!(region_of(L2MEM_BASE - 1), None);
    }
}
