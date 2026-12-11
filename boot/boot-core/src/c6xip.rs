//! XIP for the C6 kernel (#735, owner decision 2A of 2026-12-08): segments linked into the flash cache window run
//! from flash through the MMU instead of being copied into SRAM. Pure: the stage (`boot-esp32c6`), the gate's verify
//! example and the bench packer share the plan and the checks.
//!
//! The ESP32-C6 MMU (IDF v6.1 `hal/esp32c6/include/hal/mmu_ll.h`, `soc/esp32c6/include/soc/ext_mem_defs.h`): one
//! table of 256 entries (`SOC_MMU_ENTRY_NUM`) shared by instruction and data fetches (`SOC_MMU_DI_VADDR_SHARED`),
//! 64 KB pages (the page size field 0, IDF's default), so the window 0x4200_0000..0x4300_0000 is 16 MB. Entry `i` maps
//! virtual page `i` of the window; its value is the flash page number with bit 9 set (`SOC_MMU_VALID`), bit 10
//! (`SOC_MMU_SENSITIVE`) only under flash encryption, which the badge does not use.
//!
//! `esptool elf2image` places each flash-mapped segment so its data sits at the same offset within a 64 KB page as
//! its virtual address; both kernel slots start on a page (`c6::SLOT_AT`), so the flash address of a segment's data
//! is the slot's start + `data_off` and maps page for page, and one image runs from either slot (#734). A segment that breaks this is refused, never mapped skewed.
use crate::c6;
#[cfg(feature = "loader")]
use crate::image::{Segment, Verified};
use crate::mem::Range;
#[cfg(feature = "loader")]
use crate::mem::SegClass;

pub const WINDOW: Range = Range::new(0x4200_0000, 0x4300_0000);
/// The load address esptool elf2image gives the padding segment it inserts so the next flash segment's data lands on
/// its page offset: hashed with the rest, never loaded or mapped (IDF's bootloader skips it the same way).
pub const PADDING: u32 = 0;
pub const PAGE: u32 = 0x1_0000;
pub const ENTRIES: usize = 256;
/// `SOC_MMU_VALID`.
pub const VALID: u32 = 1 << 9;
/// `SOC_MMU_VALID_VAL_MASK`: the flash page number.
pub const PAGE_MASK: u32 = 0x1FF;
const _: () = assert!(WINDOW.end - WINDOW.start == PAGE * ENTRIES as u32);
const _: () = assert!(c6::SLOT_AT[0].is_multiple_of(PAGE) && c6::SLOT_AT[1].is_multiple_of(PAGE));

/// One flash-mapped segment: where it runs, how long, and where its data lies in flash (absolute).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XipSeg {
    pub vaddr: u32,
    pub len: u32,
    pub flash: u32,
}

#[cfg(feature = "loader")]
impl XipSeg {
    /// The image segment `s` of the kernel in slot `slot`.
    pub fn of(s: &Segment, slot: u8) -> Self {
        XipSeg { vaddr: s.load_addr, len: s.len, flash: c6::slot_range(slot).start + s.data_off }
    }
}

/// The index is the segment's position in the list `plan` was given (for `check_kernel`: among the XIP segments).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XipError {
    /// Segment `index` is not inside the window.
    Window(usize),
    /// Its flash data does not sit at its virtual address's offset within a page.
    Misaligned(usize),
    /// Its flash data runs outside the kernel slot.
    OutsideSlot(usize),
    /// It needs a page another segment maps to a different flash page.
    Conflict(usize),
}

/// The MMU table for `segs`: `table[i]` is the value for entry `i`, 0 for an entry left invalid. Returns the number
/// of pages mapped. Every page a segment touches is mapped; two segments may share a page only at the same flash page.
pub fn plan(segs: &[XipSeg], slot: u8, table: &mut [u32; ENTRIES]) -> Result<usize, XipError> {
    *table = [0; ENTRIES];
    let slot = c6::slot_range(slot);
    let mut pages = 0;
    for (index, s) in segs.iter().enumerate() {
        if s.len == 0 {
            continue;
        }
        if !WINDOW.contains(s.vaddr, s.len) {
            return Err(XipError::Window(index));
        }
        if s.vaddr % PAGE != s.flash % PAGE {
            return Err(XipError::Misaligned(index));
        }
        if !slot.contains(s.flash, s.len) {
            return Err(XipError::OutsideSlot(index));
        }
        let first = (s.vaddr - WINDOW.start) / PAGE;
        let last = (s.vaddr - WINDOW.start + s.len - 1) / PAGE;
        let fpage = s.flash / PAGE;
        for v in first..=last {
            let value = (fpage + (v - first)) | VALID;
            match table[v as usize] {
                0 => {
                    table[v as usize] = value;
                    pages += 1;
                }
                t if t == value => {}
                _ => return Err(XipError::Conflict(index)),
            }
        }
    }
    Ok(pages)
}

#[cfg(feature = "loader")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelError {
    /// Segment `index` is neither in the SRAM window nor in the flash window (or crosses into the stage, the ROM's
    /// data, or past the end).
    Segment {
        index: usize,
        class: SegClass,
    },
    /// The entry point is not in a RAM segment: `_start` must run before the cache is trusted.
    Entry,
    Xip(XipError),
}

/// What the C6 stage does with one kernel segment. The one rule `check_kernel`, `xip_segments` and the stage's
/// streaming loader (`Stream`) share, so the CRC the loader keeps for XIP segment i is the one the check compares with
/// segment i (rev-735x L2).
#[cfg(feature = "loader")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Copied into the SRAM window.
    Ram,
    /// Mapped from flash; its data is CRC'd while it streams.
    Xip,
    /// Hashed with the image, never stored: elf2image's padding, or an empty flash-window segment.
    Skip,
    /// The image is refused.
    Refuse(SegClass),
}

#[cfg(feature = "loader")]
impl Kind {
    pub fn refused(self) -> Option<SegClass> {
        match self {
            Kind::Refuse(c) => Some(c),
            _ => None,
        }
    }
}

#[cfg(feature = "loader")]
pub fn kind(addr: u32, len: u32) -> Kind {
    match c6::KERNEL_MAP.classify(addr, len) {
        SegClass::Ram => Kind::Ram,
        SegClass::Mapped if len == 0 => Kind::Skip,
        SegClass::Mapped => Kind::Xip,
        _ if addr == PADDING => Kind::Skip,
        class => Kind::Refuse(class),
    }
}

/// The XIP segments of a verified kernel image, in image order, into `out`; returns how many.
#[cfg(feature = "loader")]
pub fn xip_segments(v: &Verified, slot: u8, out: &mut [XipSeg; crate::image::MAX_SEGMENTS]) -> usize {
    let mut n = 0;
    for s in v.segments() {
        if kind(s.load_addr, s.len) == Kind::Xip {
            out[n] = XipSeg::of(s, slot);
            n += 1;
        }
    }
    n
}

/// The C6 stage's bookkeeping while `image::verify_into` streams the kernel: which segment the data belongs to, and a
/// CRC-32 (`crc::crc32_le`) per XIP segment, in `xip_segments` order. The stage's loader copies the RAM ranges it is
/// handed and nothing else.
#[cfg(feature = "loader")]
pub struct Stream {
    cur: Cur,
    pub crcs: [u32; crate::image::MAX_SEGMENTS],
    xip: usize,
}

#[cfg(feature = "loader")]
enum Cur {
    None,
    Ram(u32, u32),
    Xip(usize),
}

#[cfg(feature = "loader")]
impl Default for Stream {
    fn default() -> Self {
        Stream { cur: Cur::None, crcs: [0; crate::image::MAX_SEGMENTS], xip: 0 }
    }
}

#[cfg(feature = "loader")]
impl Stream {
    /// A segment header (`Loader::segment`): `Err` refuses the image, as `check_kernel` would.
    pub fn segment(&mut self, addr: u32, len: u32) -> Result<(), SegClass> {
        self.cur = match kind(addr, len) {
            Kind::Ram => Cur::Ram(addr, addr + len),
            Kind::Xip => {
                self.xip += 1;
                Cur::Xip(self.xip - 1)
            }
            Kind::Skip => Cur::None,
            Kind::Refuse(c) => return Err(c),
        };
        Ok(())
    }
    /// A chunk of the current segment's data (`Loader::data`). Returns the RAM segment's [start, end) when the caller
    /// is to copy it (it bounds every write by that range itself); an XIP chunk goes into its CRC.
    pub fn data(&mut self, data: &[u8]) -> Option<(u32, u32)> {
        match self.cur {
            Cur::Ram(s, e) => Some((s, e)),
            Cur::Xip(i) => {
                if let Some(c) = self.crcs.get_mut(i) {
                    *c = crate::crc::crc32_le(*c, data);
                }
                None
            }
            Cur::None => None,
        }
    }
}

/// Can the C6 stage load and map this kernel? Every segment is SRAM-window RAM, flash-window XIP or elf2image's
/// padding (`PADDING`), the XIP ones plan
/// cleanly into `table`, and the entry lies in a RAM segment. Returns the pages mapped. The stage, the gate's
/// `verify c6-kernel` and `lichen-bench c6img pack-lichen` all call this, so the packed image is judged as the stage
/// will judge it.
#[cfg(feature = "loader")]
pub fn check_kernel(v: &Verified, slot: u8, table: &mut [u32; ENTRIES]) -> Result<usize, KernelError> {
    for (index, s) in v.segments().iter().enumerate() {
        if let Kind::Refuse(class) = kind(s.load_addr, s.len) {
            return Err(KernelError::Segment { index, class });
        }
    }
    let in_ram = |s: &&Segment| {
        s.len != 0 && kind(s.load_addr, s.len) == Kind::Ram && s.load_addr <= v.entry && v.entry - s.load_addr < s.len
    };
    if !v.segments().iter().any(|s| in_ram(&s)) {
        return Err(KernelError::Entry);
    }
    let mut segs = [XipSeg::default(); crate::image::MAX_SEGMENTS];
    let n = xip_segments(v, slot, &mut segs);
    plan(&segs[..n], slot, table).map_err(KernelError::Xip)
}

/// The page-size field of SPI_MEM_MMU_POWER_CTRL_REG(0) (bits 4:3) set to 64 KB (0), every other bit kept: bit 2,
/// MMU_MEM_FORCE_PU, must stay set or the table loses power.
pub const fn page_size_64k(power_ctrl: u32) -> u32 {
    power_ctrl & !(0b11 << 3)
}

#[cfg(all(test, feature = "loader"))]
mod tests {
    use super::*;
    use crate::image::{self, VerifyOpts};
    use crate::testutil::{build_image, VecFlash};
    use std::vec;
    use std::vec::Vec;

    fn seg(vaddr: u32, len: u32, flash: u32) -> XipSeg {
        XipSeg { vaddr, len, flash }
    }

    #[test]
    fn a_segment_maps_page_for_page_at_its_flash_offset() {
        let mut t = [0; ENTRIES];
        // text at 0x4200_0020 whose data lies at flash 0x2_0020 (image offset 0x1_0020), 0x1_8000 long: two pages
        assert_eq!(plan(&[seg(0x4200_0020, 0x1_8000, 0x2_0020)], 0, &mut t), Ok(2));
        assert_eq!((t[0], t[1], t[2]), (2 | VALID, 3 | VALID, 0));
        // rodata in the upper half of the window
        let mut t = [0; ENTRIES];
        assert_eq!(plan(&[seg(0x4280_0020, 0x100, 0x4_0020)], 0, &mut t), Ok(1));
        assert_eq!(t[0x80], 4 | VALID);
        assert_eq!(t.iter().filter(|&&e| e != 0).count(), 1);
    }

    #[test]
    fn shared_pages_must_agree_and_a_skewed_segment_is_refused() {
        let mut t = [0; ENTRIES];
        let a = seg(0x4200_0020, 0x100, 0x2_0020);
        let b = seg(0x4200_0200, 0x100, 0x2_0200); // same page, same flash page
        assert_eq!(plan(&[a, b], 0, &mut t), Ok(1));
        let c = seg(0x4200_0200, 0x100, 0x3_0200); // same virtual page, another flash page
        assert_eq!(plan(&[a, c], 0, &mut t), Err(XipError::Conflict(1)));
        assert_eq!(plan(&[seg(0x4200_0020, 0x100, 0x2_0040)], 0, &mut t), Err(XipError::Misaligned(0)));
    }

    #[test]
    fn a_segment_outside_the_slot_or_the_window_is_refused() {
        let mut t = [0; ENTRIES];
        let end = c6::slot_range(0).end;
        assert_eq!(plan(&[seg(0x4200_0000, 0x100, end)], 0, &mut t), Err(XipError::OutsideSlot(0)));
        assert_eq!(
            plan(&[seg(0x4200_0000, 0x100, 0x0)], 0, &mut t),
            Err(XipError::OutsideSlot(0)),
            "the stage's flash"
        );
        assert_eq!(plan(&[seg(0x42FF_FF00, 0x200, 0x2_FF00)], 0, &mut t), Err(XipError::Window(0)));
        assert_eq!(plan(&[seg(0x4200_0000, 0, 0)], 0, &mut t), Ok(0), "empty segments map nothing");
    }

    /// #734: one image runs from either slot. The same segment, at the same offset into slot B, maps the same virtual
    /// page onto B's flash page; a flash address in A is outside B (and the other way round).
    #[test]
    fn one_segment_maps_from_either_slot_and_never_across_them() {
        let (a, b) = (c6::SLOT_AT[0], c6::SLOT_AT[1]);
        let off = 0x2_0020;
        let (mut ta, mut tb) = ([0; ENTRIES], [0; ENTRIES]);
        assert_eq!(plan(&[seg(0x4200_0020, 0x1_0000, a + off)], 0, &mut ta), Ok(2));
        assert_eq!(plan(&[seg(0x4200_0020, 0x1_0000, b + off)], 1, &mut tb), Ok(2));
        assert_eq!(ta[0], ((a + off) / PAGE) | VALID);
        assert_eq!(tb[0], ((b + off) / PAGE) | VALID);
        assert_eq!(tb[1] - ta[1], (b - a) / PAGE, "the same pages, shifted by the slot distance");
        let mut t = [0; ENTRIES];
        assert_eq!(plan(&[seg(0x4200_0020, 0x100, a + off)], 1, &mut t), Err(XipError::OutsideSlot(0)));
        assert_eq!(plan(&[seg(0x4200_0020, 0x100, b + off)], 0, &mut t), Err(XipError::OutsideSlot(0)));
        // the last byte of B is in B; one past A's end is not in A
        let last = c6::slot_range(1).end - 0x100;
        assert_eq!(plan(&[seg(0x4200_0000 + last % PAGE, 0x100, last)], 1, &mut t), Ok(1));
        assert_eq!(c6::slot_range(0).end, a + c6::SLOT_LEN);
    }

    #[test]
    fn the_page_size_write_keeps_force_power_up() {
        assert_eq!(page_size_64k(0b1_1100), 0b0_0100);
        assert_eq!(page_size_64k(0xFFFF_FFFF), 0xFFFF_FFE7);
    }

    /// A packed image of `segs` (as build_image lays it out) checked as the stage checks it.
    fn check(entry: u32, segs: &[(u32, Vec<u8>)]) -> Result<usize, KernelError> {
        let img = build_image(entry, segs, true);
        let len = img.len() as u32;
        let mut f = VecFlash::at(0, img);
        let opts = VerifyOpts { chip_id: crate::image::CHIP_ID_ESP32P4, require_hash: true };
        let v = image::verify(&mut f, 0, len, opts, &mut || {}).expect("verifies");
        check_kernel(&v, 0, &mut [0; ENTRIES])
    }

    /// What the stage's loader does, minus the copy: `Stream` behind `image::verify_into`.
    struct Probe(Stream);
    impl image::Loader for Probe {
        fn segment(&mut self, _: usize, addr: u32, len: u32) -> Result<(), SegClass> {
            self.0.segment(addr, len)
        }
        fn data(&mut self, _: u32, data: &[u8]) {
            self.0.data(data);
        }
    }

    #[test]
    fn the_streamed_crcs_pair_with_xip_segments_in_order() {
        // padding and an empty flash segment between the XIP ones must not shift the indices (rev-735x L2)
        let xa: Vec<u8> = (0..0x40u8).collect();
        let xb: Vec<u8> = (0..0x80u8).map(|b| b ^ 0x5A).collect();
        let segs = [
            (0x4080_0000, vec![1u8; 0x20]),
            (PADDING, vec![0u8; 0x10]),
            (0x4200_1000, xa.clone()),
            (0x4280_0000, Vec::new()),
            (0x4280_2000, xb.clone()),
        ];
        let img = build_image(0x4080_0000, &segs, true);
        let len = img.len() as u32;
        let mut f = VecFlash::at(0, img);
        let opts = VerifyOpts { chip_id: crate::image::CHIP_ID_ESP32P4, require_hash: true };
        let mut probe = Probe(Stream::default());
        let v = image::verify_into(&mut f, 0, len, opts, &mut || {}, &mut probe).expect("verifies");
        let mut xs = [XipSeg::default(); crate::image::MAX_SEGMENTS];
        assert_eq!(xip_segments(&v, 0, &mut xs), 2);
        assert_eq!((xs[0].vaddr, xs[1].vaddr), (0x4200_1000, 0x4280_2000));
        assert_eq!(probe.0.crcs[0], crate::crc::crc32_le(0, &xa));
        assert_eq!(probe.0.crcs[1], crate::crc::crc32_le(0, &xb));
        assert_eq!(probe.0.crcs[2], 0);
        // a refused segment refuses in the stream exactly as in the check
        let mut s = Stream::default();
        assert_eq!(s.segment(c6::STAGE_RAM.start, 4), Err(kind(c6::STAGE_RAM.start, 4).refused().unwrap()));
        assert_eq!(s.segment(0x4080_0000, 8).map(|_| s.data(&[0; 8])), Ok(Some((0x4080_0000, 0x4080_0008))));
    }

    #[test]
    fn the_kernel_check_takes_ram_and_xip_and_wants_the_entry_in_ram() {
        let ram = (0x4080_0000, vec![0u8; 0x100]);
        assert_eq!(check(0x4080_0000, core::slice::from_ref(&ram)), Ok(0));
        // the test builder packs segments back to back, so an XIP segment is skewed unless placed by hand: its data
        // starts at 24 + 8 + 0x100 + 8 = 0x128 into the image, flash slot A + 0x128
        let xip = (0x4200_0128, vec![0u8; 0x40]);
        assert_eq!(check(0x4080_0000, &[ram.clone(), xip.clone()]), Ok(1));
        assert_eq!(check(0x4200_0128, &[ram.clone(), xip.clone()]), Err(KernelError::Entry), "entry in flash");
        let skewed = (0x4200_0000, vec![0u8; 0x40]);
        assert_eq!(
            check(0x4080_0000, &[ram.clone(), skewed]),
            Err(KernelError::Xip(XipError::Misaligned(0))),
            "index among the XIP segments"
        );
        let padding = (PADDING, vec![0u8; 0x40]);
        assert_eq!(check(0x4080_0000, &[ram.clone(), padding]), Ok(0), "elf2image's padding segment");
        let stage = (c6::STAGE_RAM.start, vec![0u8; 0x40]);
        assert!(matches!(check(0x4080_0000, &[ram, stage]), Err(KernelError::Segment { index: 1, .. })));
    }
}
