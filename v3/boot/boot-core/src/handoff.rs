//! The jump (#615, after #658). The kernel's load window overlaps the memory the stage itself runs in, so the stage
//! never writes the window. It verifies a slot while streaming its segments into a staging buffer that maps the window
//! 1:1, then copies a position-independent trampoline and the BootInfo into a handoff page. The trampoline, running
//! from that page with no stack of the stage's, copies staging over the whole window, syncs the caches and jumps to
//! the image's header entry with a0 = hart id and a1 = the BootInfo.
//!
//! This module holds the rules: which areas may share bytes (`Layout::validate`), the staging loader, and the
//! numbers handed to the trampoline (`plan`). The chip crate owns the addresses and the trampoline itself.
use crate::bootinfo;
use crate::image::{self, LoadError, Loader, Verified};
use crate::mem::{MemoryMap, Range, SegClass};

/// The trampoline's code starts the handoff page; the BootInfo sits at this offset and the trampoline's stack grows
/// down from it (sp = a1 & !15), so the stack never reaches the BootInfo.
pub const BOOTINFO_OFF: u32 = 0xC00;
/// Stack room the trampoline's ROM call needs below the BootInfo, past the end of its code.
pub const TRAMP_STACK: u32 = 0x400;
/// The handoff page is aligned to this: the trampoline's own trap vector is 256-aligned inside it (CLIC mtvec).
pub const HANDOFF_ALIGN: u32 = 256;
/// Cache sync ranges are aligned to this, a multiple of every L1/L2 line size the P4 can be set to (32..128 B).
pub const SYNC_ALIGN: u32 = 128;

/// Named areas, for the overlap report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Window,
    Staging,
    Handoff,
    Stage,
    Reserved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// Two areas that must stay apart share a byte.
    Overlap(Area, Area),
    /// Staging is smaller than the window it mirrors.
    StagingTooSmall,
    /// The window, staging or handoff page is not aligned (4 B, 4 B, `HANDOFF_ALIGN`), or the window length is not a
    /// whole number of words.
    Unaligned,
    /// The trampoline, its stack and the BootInfo do not fit the handoff page.
    HandoffTooSmall,
}

/// The memory the jump uses. All ranges half-open.
#[derive(Debug, Clone, Copy)]
pub struct Layout<'a> {
    /// Where a kernel's loaded segments go (the kernel link script's LOAD region).
    pub window: Range,
    /// Mirrors the window 1:1 while the stage still runs. Only its first `window` length is used.
    pub staging: Range,
    /// Trampoline code, its stack, then the BootInfo.
    pub handoff: Range,
    /// The running stage: image, bss and stack, from its linker symbols. It may overlap the window (that is the point)
    /// and nothing else.
    pub stage: Range,
    /// ROM data and stack, the L2 cache carve: memory nobody here may write.
    pub reserved: &'a [Range],
}

fn hits(a: &Range, b: &Range) -> bool {
    a.start < b.end && b.start < a.end && a.start < a.end && b.start < b.end
}

impl Layout<'_> {
    /// The part of `staging` that is written.
    pub fn staging_used(&self) -> Range {
        Range::new(self.staging.start, self.staging.start.saturating_add(self.window.end - self.window.start))
    }

    /// Check the layout for a trampoline of `tramp_len` bytes. Every rule here is what keeps the stage from writing
    /// over itself, the ROM's memory or the trampoline before the trampoline is done.
    pub fn validate(&self, tramp_len: u32) -> Result<(), LayoutError> {
        let (w, h) = (self.window, self.handoff);
        if w.start >= w.end || self.staging.start >= self.staging.end || h.start >= h.end {
            return Err(LayoutError::Unaligned);
        }
        if !w.start.is_multiple_of(4) || !(w.end - w.start).is_multiple_of(4) || !self.staging.start.is_multiple_of(4) {
            return Err(LayoutError::Unaligned);
        }
        if !h.start.is_multiple_of(HANDOFF_ALIGN) {
            return Err(LayoutError::Unaligned);
        }
        if self.staging.end - self.staging.start < w.end - w.start {
            return Err(LayoutError::StagingTooSmall);
        }
        let room = tramp_len.checked_add(TRAMP_STACK).ok_or(LayoutError::HandoffTooSmall)?;
        if room > BOOTINFO_OFF || h.end - h.start < BOOTINFO_OFF + bootinfo::SIZE as u32 {
            return Err(LayoutError::HandoffTooSmall);
        }
        let s = self.staging_used();
        let pairs = [
            (Area::Handoff, h, Area::Window, w),
            (Area::Handoff, h, Area::Staging, s),
            (Area::Handoff, h, Area::Stage, self.stage),
            (Area::Staging, s, Area::Window, w),
            (Area::Staging, s, Area::Stage, self.stage),
        ];
        for (an, a, bn, b) in pairs {
            if hits(&a, &b) {
                return Err(LayoutError::Overlap(an, bn));
            }
        }
        for r in self.reserved {
            for (an, a) in [(Area::Window, w), (Area::Staging, s), (Area::Handoff, h), (Area::Stage, self.stage)] {
                if hits(&a, r) {
                    return Err(LayoutError::Overlap(an, Area::Reserved));
                }
            }
        }
        Ok(())
    }
}

/// The numbers the trampoline gets in a2..a7 (a0 = hart id, a1 = `boot_info`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Copy `len` bytes from `src` (staging) to `dst` (the window). Word-aligned, a whole number of words.
    pub dst: u32,
    pub src: u32,
    pub len: u32,
    /// The image header's entry point, never a fixed address.
    pub entry: u32,
    /// DCache write-back and ICache invalidate over the window, aligned to `SYNC_ALIGN`.
    pub sync_addr: u32,
    pub sync_size: u32,
    /// Where the BootInfo is written (handoff page + `BOOTINFO_OFF`).
    pub boot_info: u32,
}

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

/// `[addr, addr + len)` widened to `SYNC_ALIGN`. `None` for an empty range or one that wraps.
pub fn sync_range(addr: u32, len: u32) -> Option<(u32, u32)> {
    if len == 0 {
        return None;
    }
    let start = addr & !(SYNC_ALIGN - 1);
    let end = addr.checked_add(len)?.checked_add(SYNC_ALIGN - 1)? & !(SYNC_ALIGN - 1);
    Some((start, end - start))
}

/// The jump plan for a verified image that staged without strays. The layout must have passed `validate`.
pub fn plan(layout: &Layout, v: &Verified, map: &MemoryMap) -> Result<Plan, LoadError> {
    image::check_loadable(v, map)?;
    let w = layout.window;
    // check_loadable only asks the map; the copy covers the window, so every segment must be inside it as well.
    for (index, s) in v.segments().iter().enumerate() {
        if s.len != 0 && !w.contains(s.load_addr, s.len) {
            return Err(LoadError::Segment { index, class: SegClass::Outside });
        }
    }
    let len = w.end - w.start;
    let (sync_addr, sync_size) = sync_range(w.start, len).ok_or(LoadError::EntryOutsideSegments)?;
    Ok(Plan {
        dst: w.start,
        src: layout.staging.start,
        len,
        entry: v.entry,
        sync_addr,
        sync_size,
        boot_info: layout.handoff.start + BOOTINFO_OFF,
    })
}

/// The loader that fills staging: a segment is accepted only when the map calls it `Ram` and it lies inside the
/// window; data is written only at `addr - window.start`, bounds-checked against the buffer. Anything that would land
/// elsewhere is counted in `stray` and dropped (a nonzero count refuses the image).
pub struct Staging<'a> {
    window: Range,
    map: &'a MemoryMap<'a>,
    buf: &'a mut [u8],
    pub stray: u32,
}

impl<'a> Staging<'a> {
    /// `None` when `buf` is shorter than the window. Zeroes the used part: gaps between segments are deterministic,
    /// and nothing of a slot that failed before survives into the next.
    pub fn new(window: Range, map: &'a MemoryMap<'a>, buf: &'a mut [u8]) -> Option<Self> {
        let n = (window.end.checked_sub(window.start)?) as usize;
        buf.get_mut(..n)?.fill(0);
        Some(Staging { window, map, buf, stray: 0 })
    }
}

impl Loader for Staging<'_> {
    fn segment(&mut self, _: usize, load_addr: u32, len: u32) -> Result<(), SegClass> {
        match self.map.classify(load_addr, len) {
            SegClass::Ram if len == 0 || self.window.contains(load_addr, len) => Ok(()),
            SegClass::Ram => Err(SegClass::Outside),
            c => Err(c),
        }
    }

    fn data(&mut self, addr: u32, data: &[u8]) {
        let fits = u32::try_from(data.len()).ok().is_some_and(|n| self.window.contains(addr, n));
        let dst = if fits {
            let o = (addr - self.window.start) as usize;
            o.checked_add(data.len()).and_then(|e| self.buf.get_mut(o..e))
        } else {
            None
        };
        match dst {
            Some(d) => d.copy_from_slice(data),
            None => self.stray += 1,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::image::{verify_into, ImageError, VerifyOpts, CHIP_ID_ESP32P4};
    use crate::testutil::{build_image, VecFlash};
    use proptest::prelude::*;
    use std::vec;
    use std::vec::Vec;

    // The badge's numbers (boot-esp32p4 hw.rs; kernel/link-esp32p4.ld).
    pub(crate) const WINDOW: Range = Range::new(0x4FF1_0000, 0x4FF3_ABD0);
    pub(crate) const STAGING: Range = Range::new(0x4FF4_0000, 0x4FF6_ABD0);
    pub(crate) const HANDOFF: Range = Range::new(0x4FF0_F000, 0x4FF1_0000);
    pub(crate) const STAGE: Range = Range::new(0x4FF2_8ED0, 0x4FF3_ABD0);
    pub(crate) const RESERVED: [Range; 2] =
        [Range::new(0x4FF3_ABD0, 0x4FF4_0000), Range::new(0x4FF8_0000, 0x4FFC_0000)];
    pub(crate) const LAYOUT: Layout =
        Layout { window: WINDOW, staging: STAGING, handoff: HANDOFF, stage: STAGE, reserved: &RESERVED };
    const RAM: [Range; 1] = [WINDOW];
    const FORB: [Range; 2] = [HANDOFF, Range::new(0x4FF3_ABD0, 0x4FF4_0000)];
    const MAPPED: [Range; 1] = [Range::new(0x4000_0000, 0x4C00_0000)];
    pub(crate) const MAP: MemoryMap = MemoryMap { ram: &RAM, forbidden: &FORB, mapped: &MAPPED };
    const STRICT: VerifyOpts = VerifyOpts { chip_id: CHIP_ID_ESP32P4, require_hash: true };

    fn nop() {}

    #[test]
    fn the_badge_layout_is_valid_also_with_the_stage_linked_low() {
        assert_eq!(LAYOUT.validate(0x300), Ok(()));
        // pack.sh --low: the stage at 0x4FF10000, right where the kernel lands
        let low = Layout { stage: Range::new(0x4FF1_0000, 0x4FF2_1D00), ..LAYOUT };
        assert_eq!(low.validate(0x300), Ok(()));
    }

    #[test]
    fn overlaps_are_refused() {
        let bad = Layout { staging: Range::new(0x4FF3_0000, 0x4FF6_0000), ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Overlap(Area::Staging, Area::Window)));
        let bad = Layout { handoff: Range::new(0x4FF1_0000, 0x4FF1_1000), ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Overlap(Area::Handoff, Area::Window)));
        let bad = Layout { stage: Range::new(0x4FF0_F800, 0x4FF2_0000), ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Overlap(Area::Handoff, Area::Stage)));
        let bad = Layout { stage: Range::new(0x4FF3_0000, 0x4FF4_1000), ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Overlap(Area::Staging, Area::Stage)));
        // a 512 KB L2 cache carves from 0x4FF40000: staging would sit in the cache
        let carve = [Range::new(0x4FF3_ABD0, 0x4FF4_0000), Range::new(0x4FF4_0000, 0x4FFC_0000)];
        let bad = Layout { reserved: &carve, ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Overlap(Area::Staging, Area::Reserved)));
        // a window that runs into the ROM's memory
        let bad = Layout {
            window: Range::new(0x4FF1_0000, 0x4FF3_B000),
            staging: Range::new(0x4FF4_0000, 0x4FF7_0000),
            ..LAYOUT
        };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Overlap(Area::Window, Area::Reserved)));
    }

    #[test]
    fn size_and_alignment_rules() {
        let small = Layout { staging: Range::new(0x4FF4_0000, 0x4FF6_0000), ..LAYOUT };
        assert_eq!(small.validate(0x300), Err(LayoutError::StagingTooSmall));
        assert_eq!(LAYOUT.validate(BOOTINFO_OFF - TRAMP_STACK), Ok(()));
        assert_eq!(LAYOUT.validate(BOOTINFO_OFF - TRAMP_STACK + 4), Err(LayoutError::HandoffTooSmall));
        assert_eq!(LAYOUT.validate(u32::MAX), Err(LayoutError::HandoffTooSmall));
        let bad = Layout { handoff: Range::new(0x4FF0_F080, 0x4FF1_0000), ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Unaligned));
        let bad = Layout { handoff: Range::new(0x4FF0_F000, 0x4FF0_FC20), ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::HandoffTooSmall));
        let bad = Layout { window: Range::new(0x4FF1_0000, 0x4FF3_ABCE), ..LAYOUT };
        assert_eq!(bad.validate(0x300), Err(LayoutError::Unaligned));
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

    #[test]
    fn sync_range_widens_to_lines() {
        assert_eq!(sync_range(0x4FF1_0000, 0x2ABD0), Some((0x4FF1_0000, 0x2AC00)));
        assert_eq!(sync_range(0x4FF1_0004, 4), Some((0x4FF1_0000, 0x80)));
        assert_eq!(sync_range(0x4FF1_007C, 8), Some((0x4FF1_0000, 0x100)));
        assert_eq!(sync_range(0, 0), None);
        assert_eq!(sync_range(0xFFFF_FF80, 0x80), None);
    }

    fn stage(img: &[u8], buf: &mut [u8]) -> (Result<Verified, ImageError>, u32) {
        let mut st = Staging::new(WINDOW, &MAP, buf).unwrap();
        let n = img.len() as u32;
        let r = verify_into(&mut VecFlash::at(0, img.to_vec()), 0, n, STRICT, &mut nop, &mut st);
        (r, st.stray)
    }

    fn window_buf() -> Vec<u8> {
        vec![0xAAu8; (STAGING.end - STAGING.start) as usize + 16]
    }

    #[test]
    fn a_kernel_over_the_stage_window_stages_and_plans() {
        // the #658 case: a segment at the top of the window, where the stage runs
        let segs = vec![(0x4FF1_0000, vec![1u8; 64]), (0x4FF3_AB00, (0..0xD0u8).collect::<Vec<u8>>())];
        let img = build_image(0x4FF1_0000, &segs, true);
        let mut buf = window_buf();
        let (r, stray) = stage(&img, &mut buf);
        let v = r.unwrap();
        assert_eq!(stray, 0);
        assert_eq!(&buf[..64], &[1u8; 64][..]);
        assert!(buf[64..0x2AB00].iter().all(|&b| b == 0), "gaps are zeroed");
        assert_eq!(&buf[0x2AB00..0x2ABD0], &segs[1].1[..]);
        assert_eq!(buf[0x2ABD0], 0xAA, "nothing past the window's mirror is written");
        let p = plan(&LAYOUT, &v, &MAP).unwrap();
        assert_eq!(
            p,
            Plan {
                dst: 0x4FF1_0000,
                src: 0x4FF4_0000,
                len: 0x2ABD0,
                entry: 0x4FF1_0000,
                sync_addr: 0x4FF1_0000,
                sync_size: 0x2AC00,
                boot_info: 0x4FF0_FC00,
            }
        );
    }

    #[test]
    fn the_entry_comes_from_the_header() {
        let segs = vec![(0x4FF1_0000, vec![1u8; 64]), (0x4FF2_0000, vec![2u8; 64])];
        let img = build_image(0x4FF2_0010, &segs, true);
        let mut buf = window_buf();
        let v = stage(&img, &mut buf).0.unwrap();
        assert_eq!(plan(&LAYOUT, &v, &MAP).unwrap().entry, 0x4FF2_0010);
    }

    #[test]
    fn refusals_happen_at_the_segment_header() {
        let mut buf = window_buf();
        for (addr, class) in [
            (0x4200_0020, SegClass::Mapped),    // IDF flash-mapped
            (0x4FF0_FC00, SegClass::Forbidden), // the handoff page
            (0x4FF3_ABC0, SegClass::Forbidden), // runs into the ROM's memory
            (0x4FF4_0000, SegClass::Outside),   // staging itself
            (0x4FF0_0000, SegClass::Outside),   // below the window
        ] {
            let img = build_image(0x4FF1_0000, &[(0x4FF1_0000, vec![1u8; 8]), (addr, vec![9u8; 64])], true);
            let (r, stray) = stage(&img, &mut buf);
            assert_eq!(r, Err(ImageError::NotLoadable { index: 1, class }), "{addr:#x}");
            assert_eq!(stray, 0, "{addr:#x}: refused before any data");
        }
    }

    #[test]
    fn a_corrupt_image_is_refused_after_staging() {
        let img = build_image(0x4FF1_0000, &[(0x4FF1_0000, vec![1u8; 64])], true);
        let mut bad = img.clone();
        bad[4] ^= 1; // header entry byte: checksum still fine, SHA not
        let mut buf = window_buf();
        assert_eq!(stage(&bad, &mut buf).0, Err(ImageError::BadHash));
    }

    #[test]
    fn plan_refuses_an_entry_outside_and_a_map_wider_than_the_window() {
        let img = build_image(0x4FF1_0100, &[(0x4FF1_0000, vec![1u8; 64])], true);
        let mut buf = window_buf();
        let v = stage(&img, &mut buf).0.unwrap();
        assert_eq!(plan(&LAYOUT, &v, &MAP), Err(LoadError::EntryOutsideSegments));
        // a map whose RAM is larger than the window: plan still holds the copy to the window
        let wide = [Range::new(0x4FF0_0000, 0x4FF3_ABD0)];
        let m = MemoryMap { ram: &wide, forbidden: &[], mapped: &MAPPED };
        let img = build_image(0x4FF0_8000, &[(0x4FF0_8000, vec![1u8; 64])], true);
        let v = crate::image::verify(&mut VecFlash::at(0, img.clone()), 0, img.len() as u32, STRICT, &mut nop).unwrap();
        assert_eq!(plan(&LAYOUT, &v, &m), Err(LoadError::Segment { index: 0, class: SegClass::Outside }));
    }

    #[test]
    fn staging_drops_and_counts_writes_outside_the_window() {
        let mut buf = window_buf();
        let mut st = Staging::new(WINDOW, &MAP, &mut buf).unwrap();
        st.data(0x4FF0_FFFC, &[1, 2, 3, 4, 5, 6, 7, 8]); // straddles the start
        st.data(0x4FF3_ABCC, &[1, 2, 3, 4, 5, 6, 7, 8]); // straddles the end
        st.data(0xFFFF_FFFC, &[1, 2, 3, 4, 5, 6, 7, 8]); // wraps
        st.data(0x4FF3_ABCC, &[7, 7, 7, 7]); // the last word: fine
        assert_eq!(st.stray, 3);
        assert_eq!(&buf[0x2ABCC..0x2ABD0], &[7, 7, 7, 7]);
        assert!(buf[..0x2ABCC].iter().all(|&b| b == 0));
        let mut short = vec![0u8; 16];
        assert!(Staging::new(WINDOW, &MAP, &mut short).is_none());
    }

    proptest! {
        /// Whatever the image, staging never writes past the window's mirror, and an accepted plan copies exactly the
        /// window with every segment inside it.
        #[test]
        fn staging_stays_inside(addrs in proptest::collection::vec((0x4FF0_0000u32..0x4FF8_0000, 0usize..32), 1..5), entry in 0x4FF0_0000u32..0x4FF4_0000) {
            let s: Vec<(u32, Vec<u8>)> = addrs.iter().map(|&(a, w)| (a & !3, vec![0x5Au8; w * 4])).collect();
            let img = build_image(entry, &s, true);
            let mut buf = vec![0xAAu8; (STAGING.end - STAGING.start) as usize + 64];
            let n = img.len() as u32;
            let r = {
                let mut st = Staging::new(WINDOW, &MAP, &mut buf).unwrap();
                let r = verify_into(&mut VecFlash::at(0, img), 0, n, STRICT, &mut nop, &mut st);
                prop_assert_eq!(st.stray, 0);
                r
            };
            prop_assert!(buf[(STAGING.end - STAGING.start) as usize..].iter().all(|&b| b == 0xAA));
            if let Ok(v) = r {
                if let Ok(p) = plan(&LAYOUT, &v, &MAP) {
                    prop_assert_eq!((p.dst, p.len), (WINDOW.start, WINDOW.end - WINDOW.start));
                    for sg in v.segments() {
                        prop_assert!(sg.len == 0 || WINDOW.contains(sg.load_addr, sg.len));
                    }
                }
            }
        }
    }
}
