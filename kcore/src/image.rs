//! App image validation. An image is linked for one slot (fixed addresses, see apps/app.ld.in) and starts with a
//! header: magic, ABI version, entry, heap start, image end, and from `PLACE_LEN_ABI` on the place len (#749: the
//! length of its text and data regions, one place or a group of them). Everything in the header is checked against the slot
//! before a single byte is copied; a bad image is refused and nothing runs. A PSRAM image (#659) is linked at a fixed
//! place in the arenas: `psram_place` turns its link addresses into the two blocks `Palloc::alloc_at` must give.
use crate::palloc::{u_region_ok, Kind, CACHED_BASE, DATA_LINK, EXEC_LINK, GUARD, KERNEL_PSRAM, PAGE};
use crate::pmp::{Region, R, W, X};
use core::ops::RangeInclusive;
use lichen_abi::version::ABI_VERSION_MIN;
use lichen_abi::{image_header_len, ABI_VERSION, IMAGE_MAGIC, PLACE_LEN_ABI};

/// Room kept free for the app's stack at the top of its data region; sbrk may not grow into it.
pub const STACK_RESERVE: usize = 4096;
/// Header size in bytes of an image of this kernel's ABI: six little-endian words (#749).
pub const HEADER_LEN: usize = image_header_len(ABI_VERSION, PLACE_LEN_ABI);
/// The header of an image older than `PLACE_LEN_ABI`: five words, no place len.
pub const HEADER_LEN_V1: usize = 20;

/// The two fixed regions an app is linked for: text (R+X, `len` bytes) and data (R+W, `data_len` bytes). An app place has
/// both the same (`Slot::new`); a system place (#789) has its own size class for each, and `len` stays the text length
/// the image header's place-len word names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub text: usize,
    pub data: usize,
    pub len: usize,
    pub data_len: usize,
}
impl Slot {
    /// A slot whose text and data regions are `len` bytes each (every app place).
    pub const fn new(text: usize, data: usize, len: usize) -> Slot {
        Slot { text, data, len, data_len: len }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoadError {
    TooSmall,
    TooBig,
    Magic,
    Abi,
    Entry,
    Heap,
    ImageEnd,
    /// The header's place len is not the slot's length (#749): the image was linked for another group size.
    PlaceLen,
    /// The slot's last process ended with a forwarded call in flight: core 0 may still read its bounce buffer (#619).
    Busy,
}

fn word(b: &[u8], i: usize) -> usize {
    u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]) as usize
}

/// Check `blob` against slot `s`; returns (entry, heap start) when the image is acceptable. Its ABI version must be
/// one this kernel runs, `ABI_VERSION_MIN..=ABI_VERSION` (`version::accepts`, #624 decision 1).
pub fn validate(blob: &[u8], s: &Slot) -> Result<(usize, usize), LoadError> {
    validate_range(blob, s, ABI_VERSION_MIN..=ABI_VERSION)
}

/// The image header's ABI version word (what PROC_INFO reports); None for a blob shorter than the header.
pub fn header_abi(blob: &[u8]) -> Option<u32> {
    (blob.len() >= HEADER_LEN_V1).then(|| word(blob, 1) as u32)
}

/// The place len an image asks for, read before anything is checked (the kernel picks the group with it, then
/// `validate` checks the whole header against that group's slot): its header word, or `single` for an image older than
/// `PLACE_LEN_ABI`. None for a blob shorter than its header.
pub fn header_place_len(blob: &[u8], single: usize) -> Option<usize> {
    let abi = header_abi(blob)?;
    match image_header_len(abi, PLACE_LEN_ABI) {
        HEADER_LEN_V1 => Some(single),
        n => (blob.len() >= n).then(|| word(blob, 5)),
    }
}

/// `validate` for a kernel that runs ABI versions `abi`.
pub fn validate_range(blob: &[u8], s: &Slot, abi: RangeInclusive<u32>) -> Result<(usize, usize), LoadError> {
    validate_with(blob, s, abi, PLACE_LEN_ABI)
}

/// `validate_range` where the place-len word starts at ABI version `place_len_abi` (`PLACE_LEN_ABI`).
pub fn validate_with(
    blob: &[u8],
    s: &Slot,
    abi: RangeInclusive<u32>,
    place_len_abi: u32,
) -> Result<(usize, usize), LoadError> {
    if blob.len() < HEADER_LEN_V1 {
        return Err(LoadError::TooSmall);
    }
    let header = image_header_len(word(blob, 1) as u32, place_len_abi);
    if blob.len() < header {
        return Err(LoadError::TooSmall);
    }
    if blob.len() > s.len {
        return Err(LoadError::TooBig);
    }
    if word(blob, 0) != IMAGE_MAGIC as usize {
        return Err(LoadError::Magic);
    }
    if !u32::try_from(word(blob, 1)).is_ok_and(|v| abi.contains(&v)) {
        return Err(LoadError::Abi);
    }
    let (entry, heap, end) = (word(blob, 2), word(blob, 3), word(blob, 4));
    let text_end = s.text.saturating_add(blob.len());
    if entry < s.text.saturating_add(header) || entry >= text_end || entry % 2 != 0 {
        return Err(LoadError::Entry);
    }
    let heap_max = s.data.saturating_add(s.data_len.saturating_sub(STACK_RESERVE));
    if heap < s.data || heap > heap_max {
        return Err(LoadError::Heap);
    }
    if end != text_end {
        return Err(LoadError::ImageEnd);
    }
    if header > HEADER_LEN_V1 && word(blob, 5) != s.len {
        return Err(LoadError::PlaceLen);
    }
    Ok((entry, heap))
}

/// The two PSRAM blocks an image linked for PSRAM needs (#659): physical offsets for `Palloc::alloc_at`, text in the
/// exec arena and data in the data arena, `len` bytes each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub text: usize,
    pub data: usize,
    /// The text block's length and the data block's (equal for an app place, a size class each for a system place).
    pub text_len: usize,
    pub data_len: usize,
}
impl Place {
    /// The `alloc_at` requests: (kind, offset, length).
    pub fn blocks(&self) -> [(Kind, usize, usize); 2] {
        [(Kind::Exec, self.text, self.text_len), (Kind::Data, self.data, self.data_len)]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceError {
    /// `len` is not a power of two of at least one page (a block is one NAPOT entry).
    Size,
    /// Text or data is not aligned to `len`.
    Align,
    /// Text is not a cached-alias PSRAM range inside the exec arena (the data arena, the hole and the uncached alias
    /// included: code is never placed where U may write).
    Text,
    /// Data is not a cached-alias PSRAM range inside the data arena.
    Data,
    /// Text and data are closer than `GUARD`.
    Overlap,
    /// A region is within `GUARD` of a range the kernel keeps for itself (`KERNEL_PSRAM`, or one passed in).
    Kernel,
    /// Text is not inside `EXEC_LINK` or data not inside `DATA_LINK`: only there is a place never taken by `alloc`.
    Window,
}

/// Where in PSRAM an image linked for `s` (its cached-alias U addresses, apps/app.ld.in) must live, checked against
/// the arenas and the kernel's own ranges (physical `(offset, bytes)`) before anything is allocated or copied. The
/// image is linked for it or was moved there (`moves`, #756), so the only valid place is the one its header names. `KERNEL_PSRAM` is always
/// refused; `kernel` adds ranges on top (an empty slice never switches the check off).
pub fn psram_place(
    s: &Slot,
    exec: (usize, usize),
    data: (usize, usize),
    kernel: &[(usize, usize)],
) -> Result<Place, PlaceError> {
    let len = s.len;
    // an app place has one length for both blocks; a system place (`elf::system_blocks`) never comes through here
    if !len.is_power_of_two() || len < PAGE || s.data_len != len {
        return Err(PlaceError::Size);
    }
    if !s.text.is_multiple_of(len) || !s.data.is_multiple_of(len) {
        return Err(PlaceError::Align);
    }
    let text = psram_off(s.text, len, R | X, exec).ok_or(PlaceError::Text)?;
    let data = psram_off(s.data, len, R | W, data).ok_or(PlaceError::Data)?;
    if near(text, data, len, len) {
        return Err(PlaceError::Overlap);
    }
    if core::iter::once(&KERNEL_PSRAM).chain(kernel).any(|&(k, kl)| near(text, k, len, kl) || near(data, k, len, kl)) {
        return Err(PlaceError::Kernel);
    }
    let inside = |o: usize, (w, wl): (usize, usize)| o >= w && o + len <= w + wl;
    if !inside(text, EXEC_LINK) || !inside(data, DATA_LINK) {
        return Err(PlaceError::Window);
    }
    Ok(Place { text, data, text_len: len, data_len: len })
}

/// The physical offset of the U range `addr .. addr + len`, if U may hold it with `perm` (`u_region_ok`: the cached
/// alias, not the hole, W^X) and it lies inside `arena`.
fn psram_off(addr: usize, len: usize, perm: u8, arena: (usize, usize)) -> Option<usize> {
    let base = u32::try_from(addr).ok()?;
    let end = addr.checked_add(len)? as u64;
    if !u_region_ok(&Region { base, end, perm }) {
        return None;
    }
    let off = addr - CACHED_BASE;
    (off >= arena.0 && off + len <= arena.0.checked_add(arena.1)?).then_some(off)
}

/// Are `a .. a + al` and `b .. b + bl` closer than `GUARD` (overlapping included)?
fn near(a: usize, b: usize, al: usize, bl: usize) -> bool {
    a < b.saturating_add(bl).saturating_add(GUARD) && b < a.saturating_add(al).saturating_add(GUARD)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use proptest::prelude::*;
    use std::vec::Vec;

    const S: Slot = Slot::new(0x8040_0000, 0x8080_0000, 0x1_0000);

    fn image<const W: usize>(words: [u32; W], total: usize) -> Vec<u8> {
        let mut v: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        v.resize(total, 0);
        v
    }
    fn good() -> [u32; 6] {
        [IMAGE_MAGIC, ABI_VERSION, S.text as u32 + 24, S.data as u32, S.text as u32 + 64, S.len as u32]
    }

    #[test]
    fn accepts_a_good_image() {
        assert_eq!(validate(&image(good(), 64), &S), Ok((S.text + 24, S.data)));
    }
    #[test]
    fn rejects_each_header_fault() {
        let mut w = good();
        w[0] = 0x4B4F_4F42;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::Magic));
        let mut w = good();
        w[1] = 99;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::Abi));
        let mut w = good();
        w[2] = S.text as u32 + 0x10_0000;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::Entry));
        let mut w = good();
        w[2] = S.text as u32 + 24;
        assert_eq!(validate(&image(w, 24), &S), Err(LoadError::Entry), "entry at the image end (#656)");
        let mut w = good();
        w[2] = S.text as u32 + 20;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::Entry), "entry inside the 24-byte header");
        let mut w = good();
        w[2] = S.text as u32 + 21;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::Entry), "odd entry");
        let mut w = good();
        w[3] = (S.data + S.len) as u32;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::Heap));
        let mut w = good();
        w[4] = S.text as u32 + 60;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::ImageEnd));
        let mut w = good();
        w[5] = 2 * S.len as u32;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::PlaceLen), "linked for a group of two");
        let mut w = good();
        w[5] = 0;
        assert_eq!(validate(&image(w, 64), &S), Err(LoadError::PlaceLen));
        assert_eq!(validate(&image(good(), 64)[..22], &S), Err(LoadError::TooSmall), "a header cut in the place len");
        assert_eq!(validate(&[0; 19], &S), Err(LoadError::TooSmall));
        assert_eq!(validate(&std::vec![0u8; S.len + 1], &S), Err(LoadError::TooBig));
    }
    /// The version is a range, not an equality (#624 decision 1): a kernel that still runs v1 next to v2 takes both
    /// and refuses the rest, and the shipped range is exactly `version::accepts`.
    #[test]
    fn the_abi_version_is_a_range() {
        let with = |v: u32| {
            let mut w = good();
            w[1] = v;
            image(w, 64)
        };
        for v in [1, 2] {
            assert!(validate_range(&with(v), &S, 1..=2).is_ok(), "v{v}");
        }
        for v in [0, 3, 99, u32::MAX] {
            assert_eq!(validate_range(&with(v), &S, 1..=2), Err(LoadError::Abi), "v{v}");
        }
        for v in [0, 1, 2, 3, 99, u32::MAX] {
            assert_eq!(validate(&with(v), &S).is_ok(), lichen_abi::version::accepts(v), "v{v}");
        }
        assert_eq!(header_abi(&with(7)), Some(7));
        assert_eq!(header_abi(&[0; 19]), None);
    }
    /// #749: an image older than the place-len word (here: the word starts at v2) has the five-word header and is a
    /// single place; from that version on the sixth word is required and must be the slot's length.
    #[test]
    fn the_place_len_word_starts_at_its_version() {
        let v1 = [IMAGE_MAGIC, 1, S.text as u32 + 20, S.data as u32, S.text as u32 + 64];
        assert_eq!(validate_with(&image(v1, 64), &S, 1..=2, 2), Ok((S.text + 20, S.data)));
        let mut v2 = good();
        v2[1] = 2;
        assert_eq!(validate_with(&image(v2, 64), &S, 1..=2, 2), Ok((S.text + 24, S.data)));
        v2[5] = 0x2_0000;
        assert_eq!(validate_with(&image(v2, 64), &S, 1..=2, 2), Err(LoadError::PlaceLen));
        // a v2 header without the word: its entry is inside the header
        let v2_short = [IMAGE_MAGIC, 2, S.text as u32 + 20, S.data as u32, S.text as u32 + 64];
        assert_eq!(validate_with(&image(v2_short, 64), &S, 1..=2, 2), Err(LoadError::Entry));
        assert_eq!(header_place_len(&image(good(), 64), 0x1_0000), Some(S.len));
        let mut g = good();
        g[5] = 0x8_0000;
        assert_eq!(header_place_len(&image(g, 64), 0x1_0000), Some(0x8_0000));
        assert_eq!(header_place_len(&image(good(), 64)[..22], 0x1_0000), None);
        assert_eq!(header_place_len(&[0; 19], 0x1_0000), None);
    }
    /// A slot smaller than STACK_RESERVE used to underflow `len - STACK_RESERVE`.
    #[test]
    fn tiny_slot_does_not_underflow() {
        let tiny = Slot::new(0x1000, 0x2000, 64);
        let w = [IMAGE_MAGIC, ABI_VERSION, 0x1000 + 24, 0x2000, 0x1000 + 32, 64];
        assert_eq!(validate(&image(w, 32), &tiny), Ok((0x1000 + 24, 0x2000)));
        let w = [IMAGE_MAGIC, ABI_VERSION, 0x1000 + 24, 0x2001, 0x1000 + 32, 64];
        assert_eq!(validate(&image(w, 32), &tiny), Err(LoadError::Heap));
    }

    mod psram {
        use super::*;
        use crate::palloc::{
            Palloc, Scrub, DATA_ARENA, EXEC_ARENA, HOLE_START, KERNEL_PSRAM, KERNEL_SPARE, LINK_REGION, LINK_STRIDE,
            PSRAM_BYTES, UNCACHED_BASE,
        };

        const LEN: usize = 0x1_0000;
        /// The window bases (#748: neither is its arena's base any more).
        const T0: usize = EXEC_LINK.0;
        const D0: usize = DATA_LINK.0;
        /// Text 64 KB into the exec link window, data at the start of the data link window.
        const A: Slot = Slot::new(CACHED_BASE + T0 + 0x1_0000, CACHED_BASE + D0, LEN);
        const B: Slot = Slot::new(CACHED_BASE + T0 + 0x2_0000, CACHED_BASE + D0 + LEN, LEN);

        fn place(s: &Slot) -> Result<Place, PlaceError> {
            psram_place(s, EXEC_ARENA, DATA_ARENA, &[])
        }

        struct Zero;
        impl Scrub for Zero {
            fn zero(&mut self, _: usize, _: usize, _: Kind) -> bool {
                true
            }
        }

        #[test]
        fn a_psram_link_inside_both_arenas_is_placed_at_its_link_address() {
            assert_eq!(place(&A), Ok(Place { text: T0 + 0x1_0000, data: D0, text_len: LEN, data_len: LEN }));
            let p = place(&A).unwrap();
            assert_eq!(p.blocks(), [(Kind::Exec, T0 + 0x1_0000, LEN), (Kind::Data, D0, LEN)]);
        }

        #[test]
        fn each_bad_psram_link_is_refused() {
            let at = |text: usize, data: usize, len: usize| place(&Slot::new(text, data, len));
            let (t, d) = (A.text, A.data);
            assert_eq!(at(t, d, 3 * PAGE), Err(PlaceError::Size));
            assert_eq!(at(t, d, PAGE / 2), Err(PlaceError::Size));
            assert_eq!(at(t + PAGE, d, LEN), Err(PlaceError::Align));
            assert_eq!(at(t, d + PAGE, LEN), Err(PlaceError::Align));
            assert_eq!(at(d, d + 2 * LEN, LEN), Err(PlaceError::Text), "code in the data arena");
            assert_eq!(at(t, t + 2 * LEN, LEN), Err(PlaceError::Data), "data in the exec arena");
            assert_eq!(at(UNCACHED_BASE + T0 + 0x1_0000, d, LEN), Err(PlaceError::Text), "the uncached alias");
            assert_eq!(at(t, UNCACHED_BASE + D0, LEN), Err(PlaceError::Data), "the uncached alias");
            assert_eq!(at(CACHED_BASE + HOLE_START, d, LEN), Err(PlaceError::Text), "the excluded range");
            assert_eq!(at(t, CACHED_BASE + HOLE_START, LEN), Err(PlaceError::Data), "the excluded range");
            assert_eq!(at(CACHED_BASE + KERNEL_SPARE.0, d, LEN), Err(PlaceError::Text), "kernel PSRAM, in no arena");
            assert_eq!(at(CACHED_BASE, d, LEN), Err(PlaceError::Text), "the K0 guard page");
            assert_eq!(at(t, CACHED_BASE + PSRAM_BYTES, LEN), Err(PlaceError::Data), "past the chip");
            assert_eq!(
                at(t, CACHED_BASE + PSRAM_BYTES - LEN, LEN),
                Err(PlaceError::Window),
                "in the arena, past the window"
            );
            let past = CACHED_BASE + EXEC_LINK.0 + EXEC_LINK.1;
            assert_eq!(at(past, d, LEN), Err(PlaceError::Window), "text just past its window");
            assert_eq!(at(CACHED_BASE + T0 - LEN, d, LEN), Err(PlaceError::Window), "text just below its window");
            assert_eq!(at(t, CACHED_BASE + D0 - LEN, LEN), Err(PlaceError::Window), "data just below its window");
            let past = CACHED_BASE + DATA_LINK.0 + DATA_LINK.1;
            assert_eq!(at(t, past, LEN), Err(PlaceError::Window), "data just past its window");
            let last = DATA_LINK.0 + DATA_LINK.1 - LEN;
            assert_eq!(
                at(t, CACHED_BASE + last, LEN),
                Ok(Place { text: T0 + 0x1_0000, data: last, text_len: LEN, data_len: LEN }),
                "the last place"
            );
            assert_eq!(at(0x1_0000, d, LEN), Err(PlaceError::Text), "not PSRAM at all (an L2MEM-style address)");
            assert_eq!(at(usize::MAX & !(LEN - 1), d, LEN), Err(PlaceError::Text), "wraps");
        }

        #[test]
        fn text_and_data_keep_a_guard_and_kernel_ranges_are_avoided() {
            // Arenas that share a range (a caller bug) still never give text and data overlapping or touching blocks.
            let all = (EXEC_ARENA.0, HOLE_START - EXEC_ARENA.0);
            let s = |text: usize, data: usize| Slot::new(CACHED_BASE + text, CACHED_BASE + data, LEN);
            assert_eq!(psram_place(&s(T0, T0), all, all, &[]), Err(PlaceError::Overlap));
            assert_eq!(psram_place(&s(T0, T0 + LEN), all, all, &[]), Err(PlaceError::Overlap), "touching: no guard");
            let apart = psram_place(&s(T0, T0 + 2 * LEN), all, all, &[]);
            assert_eq!(apart, Err(PlaceError::Window), "apart, but no window");
            let k = |off: usize, len: usize| psram_place(&A, EXEC_ARENA, DATA_ARENA, &[(off, len)]);
            assert_eq!(k(T0 + 0x1_0000 + PAGE, PAGE), Err(PlaceError::Kernel), "inside the text");
            assert_eq!(k(T0 + 0x2_0000, PAGE), Err(PlaceError::Kernel), "within a guard of the text");
            assert_eq!(k(D0 + LEN, PAGE), Err(PlaceError::Kernel), "touching the data");
            assert!(k(T0 + 0x2_0000 + GUARD, PAGE).is_ok(), "one guard away");
        }

        /// The kernel's PSRAM is refused even when the arenas a caller passes cover it and no range is passed in.
        #[test]
        fn the_kernel_psram_is_refused_with_an_empty_kernel_list() {
            // #748: kernel PSRAM is the chip's bottom, so "touching" is a block starting at its top.
            let (kb, ke) = (KERNEL_PSRAM.0, KERNEL_PSRAM.0 + KERNEL_PSRAM.1);
            let wide = (0, HOLE_START);
            let s = |text: usize| Slot::new(CACHED_BASE + text, A.data, LEN);
            // Inside it, `u_region_ok` already refuses the U range (#684), so the text is not even a U address.
            assert_eq!(psram_place(&s(kb), wide, DATA_ARENA, &[]), Err(PlaceError::Text));
            assert_eq!(psram_place(&s(ke), wide, DATA_ARENA, &[]), Err(PlaceError::Kernel), "touching");
            assert_eq!(psram_place(&s(ke - LEN), wide, DATA_ARENA, &[]), Err(PlaceError::Text), "its top");
            // Data too: a data arena that covers the kernel's range still never places data in it or touching it.
            let d = |data: usize| Slot::new(A.text, CACHED_BASE + data, LEN);
            assert_eq!(psram_place(&d(kb), EXEC_ARENA, wide, &[]), Err(PlaceError::Data), "data in it");
            assert_eq!(psram_place(&d(ke), EXEC_ARENA, wide, &[]), Err(PlaceError::Kernel), "data touching it");
            let top = psram_place(&d(ke - LEN), EXEC_ARENA, wide, &[]);
            assert_eq!(top, Err(PlaceError::Data), "data at its top");
            // A guard above it is no longer the kernel's, but it is outside the exec link window.
            let above = psram_place(&s(ke + LEN), wide, DATA_ARENA, &[]);
            assert_eq!(above, Err(PlaceError::Window));
        }

        /// Review-659-2b M2: heaps and stacks allocated first never take a link place, so all 16 images linked at the
        /// window's places still start, whatever ran before them.
        #[test]
        fn heaps_first_then_every_linked_image_still_gets_its_place() {
            let mut a = Palloc::EMPTY;
            a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
            for o in 0..crate::palloc::OWNERS {
                a.set_quota(o, 8 << 20).unwrap();
                // Two first-fit blocks per owner, of both kinds and growing sizes, before any image starts.
                a.alloc(o, Kind::Data, PAGE << (o % 6), &mut Zero).unwrap();
                // the first-fit exec tail outside the link windows is 120 KiB since #789 (net's place took the rest, `palloc` test
                // `the_first_fit_exec_tail_after_the_system_places`): six pages of it, the other owners Data only
                if o < 6 {
                    a.alloc(o, Kind::Exec, PAGE, &mut Zero).unwrap();
                }
            }
            for i in 0..16 {
                let s = Slot::new(
                    CACHED_BASE + EXEC_LINK.0 + i * LINK_STRIDE,
                    CACHED_BASE + DATA_LINK.0 + i * LINK_STRIDE,
                    LINK_REGION,
                );
                let p = psram_place(&s, EXEC_ARENA, DATA_ARENA, &[]).unwrap();
                for (kind, off, l) in p.blocks() {
                    let r = a.alloc_at(i, kind, off, l, &mut Zero);
                    assert_eq!(r.map(|(_, b)| (b.off, b.kind)), Ok((off, kind)), "image {i}");
                }
            }
        }

        /// #748: an image linked for the places before the static-first map (text 0x4800_0000, data 0x485C_0000, the
        /// same stride) fails closed. Its text is now kernel PSRAM (`Text`); with a new text, its data place 0 is below
        /// the new data window (`Window`); and its header never validates against the new place of the same index.
        #[test]
        fn an_image_linked_for_the_pre_748_places_is_refused() {
            const OLD_TEXT0: usize = 0x4800_0000;
            const OLD_DATA0: usize = 0x485C_0000;
            for i in 0..crate::life::PLACES {
                let old = Slot::new(OLD_TEXT0 + i * LINK_STRIDE, OLD_DATA0 + i * LINK_STRIDE, LINK_REGION);
                assert_eq!(place(&old), Err(PlaceError::Text), "old place {i}");
                let new = crate::life::link_slot(i).unwrap();
                assert!(place(&new).is_ok(), "new place {i}");
                let w =
                    [IMAGE_MAGIC, ABI_VERSION, old.text as u32 + 24, old.data as u32, old.text as u32 + 64, 0x1_0000];
                assert_eq!(validate(&image(w, 64), &new), Err(LoadError::Entry), "old header at new place {i}");
            }
            let new0 = crate::life::link_slot(0).unwrap();
            let mixed = Slot::new(new0.text, OLD_DATA0, LINK_REGION);
            assert_eq!(place(&mixed), Err(PlaceError::Window), "old data place 0 is below DATA_LINK");
        }

        /// An image linked for place A is refused at place B: its header points into A (#659: no relocation).
        #[test]
        fn an_image_linked_for_one_place_is_refused_at_another() {
            let w = [IMAGE_MAGIC, ABI_VERSION, A.text as u32 + 24, A.data as u32, A.text as u32 + 64, A.len as u32];
            let img = image(w, 64);
            assert_eq!(validate(&img, &A), Ok((A.text + 24, A.data)));
            assert_eq!(validate(&img, &B), Err(LoadError::Entry));
            assert_ne!(place(&A), place(&B));
        }

        proptest! {
            /// Any accepted link is a pair of NAPOT blocks inside their arenas, W^X, a guard apart, clear of the
            /// kernel ranges, and `alloc_at` gives exactly those blocks on a fresh allocator.
            #[test]
            fn an_accepted_link_is_exactly_what_alloc_at_gives(
                text in 0x20_0000usize..0x60_0000, data in HOLE_START..0x90_0000, len_log2 in 10u32..20,
                k in proptest::option::of((0usize..PSRAM_BYTES, 1usize..0x4_0000)),
            ) {
                let len = 1usize << len_log2;
                let s = Slot::new(CACHED_BASE + (text & !(len - 1)), CACHED_BASE + (data & !(len - 1)), len);
                let kernel: std::vec::Vec<(usize, usize)> = k.into_iter().collect();
                if let Ok(p) = psram_place(&s, EXEC_ARENA, DATA_ARENA, &kernel) {
                    prop_assert!(p.text_len == len && p.data_len == len && len >= PAGE && p.text % len == 0 && p.data % len == 0);
                    prop_assert!(p.text >= EXEC_ARENA.0 && p.text + len <= EXEC_ARENA.0 + EXEC_ARENA.1);
                    prop_assert!(p.data >= DATA_ARENA.0 && p.data + len <= DATA_ARENA.0 + DATA_ARENA.1);
                    prop_assert!(p.text >= EXEC_LINK.0 && p.text + len <= EXEC_LINK.0 + EXEC_LINK.1);
                    prop_assert!(p.data >= DATA_LINK.0 && p.data + len <= DATA_LINK.0 + DATA_LINK.1);
                    prop_assert!(!near(p.text, p.data, len, len));
                    prop_assert!(kernel.iter().chain([&KERNEL_PSRAM]).all(|&(o, l)| !near(p.text, o, len, l) && !near(p.data, o, len, l)));
                    let mut a = Palloc::EMPTY;
                    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
                    a.set_quota(0, 2 * len).unwrap();
                    for (kind, off, l) in p.blocks() {
                        let (_, b) = a.alloc_at(0, kind, off, l, &mut Zero).unwrap();
                        prop_assert_eq!((b.off, b.len, b.kind), (off, l, kind));
                        prop_assert!(u_region_ok(&crate::palloc::u_region(&b)));
                    }
                }
            }
        }
    }

    proptest! {
        /// Whatever the bytes and the slot, validate never panics, and an accepted image keeps every promise the
        /// loader relies on before it copies anything.
        #[test]
        fn validate_never_panics_and_accepted_images_are_inside_the_slot(
            blob in proptest::collection::vec(any::<u8>(), 0..96),
            text in 0usize..0x8000_0000, data in 0usize..0x8000_0000, len in 0usize..0x2_0000,
            hdr in proptest::option::of((any::<u32>(), any::<u32>(), any::<u32>())),
        ) {
            let s = Slot::new(text, data, len);
            let mut blob = blob;
            if let (Some((e, h, end)), true) = (hdr, blob.len() >= HEADER_LEN) {
                blob[0..4].copy_from_slice(&IMAGE_MAGIC.to_le_bytes());
                blob[4..8].copy_from_slice(&ABI_VERSION.to_le_bytes());
                blob[8..12].copy_from_slice(&e.to_le_bytes());
                blob[12..16].copy_from_slice(&h.to_le_bytes());
                blob[16..20].copy_from_slice(&end.to_le_bytes());
            }
            if let Ok((entry, heap)) = validate(&blob, &s) {
                prop_assert!(blob.len() <= s.len);
                prop_assert!(entry >= s.text + HEADER_LEN && entry < s.text + blob.len() && entry % 2 == 0);
                prop_assert!(heap >= s.data && heap + STACK_RESERVE <= s.data + s.len);
            }
        }
        #[test]
        // The entry sits at text + 24 (just past the header), so the image must hold at least one 2-byte instruction
        // after it: total 24 puts the entry at the image end, which `validate` rightly refuses (#656).
        fn a_header_built_from_the_slot_is_accepted(total in 26usize..0x1_0000, heap_off in 0usize..(0x1_0000 - 4096)) {
            let w = [
                IMAGE_MAGIC, ABI_VERSION, S.text as u32 + 24, (S.data + heap_off) as u32, (S.text + total) as u32,
                S.len as u32,
            ];
            prop_assert_eq!(validate(&image(w, total), &S), Ok((S.text + 24, S.data + heap_off)));
        }
    }
}
