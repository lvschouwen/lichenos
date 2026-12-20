//! A process's heap (#750, #741 O5): where SBRK's break may move. Pure logic; the kernel keeps one `Heap` per process
//! (`sched::Pcb`), core 0's reaper takes the heap block (`reaper::prepare`) and core 1's SBRK moves the break.
//!
//! - **In place:** an app without a heap grant above the default (`lichen_abi::manifest::SD_LIMITS.heap_max`, every
//!   image built into the kernel among them) keeps today's heap: from the image header's heap start up to its data
//!   place's end less `STACK_RESERVE`.
//! - **Heap block:** an app whose effective `heap_max` is above the default gets a separate data block of its own, one
//!   NAPOT PMP entry (the owner's third block of `palloc::OWNER_BLOCKS`), first-fit in the data arena. Its heap is the
//!   block only: start and break at the block's base, so the break never jumps from the data place into the block
//!   (the SDK's heap grows only contiguously, `sdk/lichen-sdk/src/heap.rs`). The block is the grant rounded up to a
//!   power of two (`manifest::heap_block`, the size shown at install) and the app uses all of it (#750 L2, owner):
//!   SBRK runs to the block's end, the PMP's bound, and U faults one byte past.
//! - **Band:** a block is at least `BLOCK_MIN`, and a 1 MB-aligned block in the data arena can only start at or above
//!   0x80_0000 (DATA_LINK and its guard fill 0x60_0000..0x80_0000), so heap blocks live in the 8 MB slots of the
//!   first-fit band, never below it (`#741` revised map).
//! - **SD half (#755, option A):** the band is split by origin. An SD app's heap block goes only in `SD_BAND`
//!   (0x100_0000..0x1C0_0000: one 8 MB block, or a 4 MB block and smaller ones), a system app's only in `SYS_BAND`
//!   (0x80_0000 up to a guard below `SD_BAND`: a 4 MB block at 0x80_0000 and smaller blocks above it). However many SD
//!   apps run, the system half keeps its room; an SD start that does not fit its half is refused (`reaper`'s
//!   `HeapBudget`), as is a grant over its origin's cap (`SD_HEAP_MAX`, `SYS_HEAP_MAX`). Places stay
//!   `RESERVED_SYSTEM_PLACES`' business.
//! - **ECC (#917):** PSRAM ECC leaves 28 of the 32 MB (`palloc::PSRAM_BYTES`), so the band lost its third 8 MB slot:
//!   the SD half kept the 8 MB block (DOOM-class apps) and the system half went to 8 MB less a guard (`SYS_HEAP_MAX`).
//! - **Freed with the process:** the block belongs to the process's palloc owner, so the reap's `release_owner` frees
//!   and zeroes it on every end (exit, fault, kill, a refused start) with the text and data blocks.
use crate::palloc::{CACHED_BASE, DATA_LINK, GUARD, PAGE, PSRAM_BYTES};
use lichen_abi::manifest::{
    heap_block, service_heap_block, Origin, HEAP_BLOCK_MIN, HEAP_GRANT_MAX, SD_HEAP_MAX, SD_LIMITS, SVC_HEAP_BLOCK_MIN,
    SYS_HEAP_MAX,
};
use lichen_abi::{err, Errno};

/// The heap a process gets without a grant above it: in place.
pub const DEFAULT: usize = SD_LIMITS.heap_max as usize;
/// The most a heap grant may be (O5's kernel cap, #750 L1): manifest validation refuses a larger one at install
/// (`Manifest::decode`), and the reaper refuses one again at start (EINVAL), since a `Grant` can be built without a
/// manifest. Never clamped.
pub const CAP: usize = HEAP_GRANT_MAX as usize;
/// The smallest heap block: below 1 MB first-fit could place one under DATA_LINK (0x5C_0000..0x60_0000).
pub const BLOCK_MIN: usize = HEAP_BLOCK_MIN as usize;
/// Where the first-fit band starts (physical): every heap block lies at or above it.
pub const BAND: usize = 0x80_0000;
const _: () = assert!(DEFAULT < CAP && CAP <= PSRAM_BYTES - BAND && BLOCK_MIN.is_power_of_two());
const _: () = assert!(DATA_LINK.0 + DATA_LINK.1 + GUARD <= BAND && BAND.is_multiple_of(BLOCK_MIN));
/// The SD half of the band (physical `[lo, hi)`, #755): SD heap blocks only.
pub const SD_BAND: (usize, usize) = (0x100_0000, PSRAM_BYTES);
/// The system half: system heap blocks only, ending a guard below `SD_BAND`, so a system block never keeps an SD one
/// out of the SD half (the guard rule) and the reverse.
pub const SYS_BAND: (usize, usize) = (BAND, SD_BAND.0 - GUARD);
const _: () = assert!(SD_BAND.1 - SD_BAND.0 >= SD_HEAP_MAX as usize && SD_BAND.0.is_multiple_of(SD_HEAP_MAX as usize));
const _: () = assert!(
    SYS_BAND.0 + SYS_HEAP_MAX as usize <= SYS_BAND.1 && SYS_BAND.0.is_multiple_of(SYS_HEAP_MAX as usize),
    "the system half holds no largest block"
);

/// The half of the band a heap block of a process loaded from `origin` goes in.
pub const fn band(origin: Origin) -> (usize, usize) {
    match origin {
        Origin::System => SYS_BAND,
        Origin::Sd => SD_BAND,
    }
}

/// May a process from `origin` hold a heap grant of `heap_max` (#755, #917)? Not over its origin's cap: `SD_HEAP_MAX`
/// for an SD app, `SYS_HEAP_MAX` for a system one.
pub const fn origin_fits(heap_max: u32, origin: Origin) -> bool {
    match origin {
        Origin::Sd => heap_max <= SD_HEAP_MAX,
        Origin::System => heap_max <= SYS_HEAP_MAX,
    }
}

/// The heap block a start needs: None to stay in place (`heap_max` at most the default), the block's length for a
/// grant above it (`manifest::heap_block`: a power of two, at least `BLOCK_MIN`, holding `heap_max`), EINVAL for a
/// grant over `CAP`.
pub const fn block_len(heap_max: u32) -> Result<Option<usize>, Errno> {
    if heap_max > HEAP_GRANT_MAX {
        return Err(err::EINVAL);
    }
    match heap_block(heap_max) {
        Some(len) => Ok(Some(len as usize)),
        None => Ok(None),
    }
}

/// The smallest block of a system service (#770).
pub const SVC_BLOCK_MIN: usize = SVC_HEAP_BLOCK_MIN as usize;
const _: () = assert!(SVC_BLOCK_MIN.is_power_of_two() && SVC_BLOCK_MIN >= PAGE && BAND.is_multiple_of(SVC_BLOCK_MIN));

/// The heap block a start needs, for a system *service* (`svc`) or any other process: a service's grant from
/// `SVC_BLOCK_MIN` up gets a block of the service class (`manifest::service_heap_block`), everything else is
/// `block_len`. Services reach the same PMP budget as an app with a block: text, data and the heap are three entries.
pub const fn block_len_for(heap_max: u32, svc: bool) -> Result<Option<usize>, Errno> {
    if svc && heap_max >= SVC_HEAP_BLOCK_MIN {
        return match service_heap_block(heap_max) {
            Some(len) => Ok(Some(len as usize)),
            None => Err(err::EINVAL),
        };
    }
    block_len(heap_max)
}

/// Is a heap block at physical `off` of `len` bytes where a heap block of `origin` belongs (its half of the band)? The
/// reaper refuses one that is not.
pub const fn in_band(off: usize, len: usize, origin: Origin) -> bool {
    in_band_min(off, len, origin, BLOCK_MIN)
}

/// `in_band` for a block class whose smallest block is `min` (`BLOCK_MIN` for apps, `SVC_BLOCK_MIN` for services). A
/// service block below `BLOCK_MIN` is never in the SD half: services are system origin.
pub const fn in_band_min(off: usize, len: usize, origin: Origin, min: usize) -> bool {
    let (lo, hi) = band(origin);
    off >= lo && len >= min && off.is_multiple_of(len) && len <= hi && off <= hi - len
}

/// The cached-alias U address of the physical heap block at `off` (`palloc::u_region`'s base).
pub const fn u_base(off: usize) -> usize {
    CACHED_BASE + off
}

/// One process's heap: SBRK moves `brk` within `start..=end`. A heap block starts at `start` and is `block_len` bytes;
/// 0 for an in-place heap (it lies in the data place, which `user_range` already covers). Four words: one per process
/// in the kernel's tables, so the block is not stored as a second (base, len) pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heap {
    pub start: usize,
    pub brk: usize,
    pub end: usize,
    pub block_len: usize,
}

impl Heap {
    pub const EMPTY: Heap = Heap { start: 0, brk: 0, end: 0, block_len: 0 };

    /// The in-place heap of an image whose header says `start`, in a data place `[data, data + len)`.
    pub const fn in_place(start: usize, data: usize, len: usize, stack_reserve: usize) -> Heap {
        Heap { start, brk: start, end: data + len - stack_reserve, block_len: 0 }
    }

    /// The heap of a block at U address `base`, `len` bytes: all of it (L2: the app is charged for the whole block).
    pub const fn in_block(base: usize, len: usize) -> Heap {
        Heap { start: base, brk: base, end: base + len, block_len: len }
    }

    /// The heap block's U range `(base, len)`; None for an in-place heap.
    pub const fn block(&self) -> Option<(usize, usize)> {
        if self.block_len == 0 {
            None
        } else {
            Some((self.start, self.block_len))
        }
    }

    /// SBRK: move the break by `incr`; the old break, ENOMEM past `end`, EINVAL below `start` or on a wrap.
    pub fn sbrk(&mut self, incr: isize) -> isize {
        match self.brk.checked_add_signed(incr) {
            Some(nb) if nb < self.start => err::EINVAL,
            Some(nb) if nb <= self.end => {
                let old = self.brk;
                self.brk = nb;
                old as isize
            }
            Some(_) => err::ENOMEM,
            None => err::EINVAL,
        }
    }
}

const _: () = assert!(PAGE <= BLOCK_MIN);

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::forward::{user_range, Dir};
    use crate::image::Slot;
    use crate::life::{link_slot, QUOTA};
    use crate::palloc::{fence, u_region, Block, Error, Kind, Life, Palloc, Purpose, Scrub, DATA_ARENA, EXEC_ARENA};
    use proptest::prelude::*;

    struct Zero;
    impl Scrub for Zero {
        fn zero(&mut self, _: usize, _: usize, _: Kind) -> bool {
            true
        }
    }
    /// Hart 1 dropped every owner's views and reloaded since: nothing is in view.
    struct AllDropped;
    impl fence::Acks for AllDropped {
        fn dropped(&self, _: usize, _: usize) -> u32 {
            u32::MAX
        }
    }

    #[test]
    fn only_a_grant_above_the_default_gets_a_block() {
        assert_eq!(block_len(0), Ok(None));
        assert_eq!(block_len(SD_LIMITS.heap_max), Ok(None), "the default stays in place");
        assert_eq!(block_len(SD_LIMITS.heap_max + 1), Ok(Some(2 << 20)));
        assert_eq!(block_len(3 << 20), Ok(Some(4 << 20)));
        assert_eq!(block_len(8 << 20), Ok(Some(8 << 20)));
        assert_eq!(block_len(HEAP_GRANT_MAX), Ok(Some(8 << 20)));
        assert_eq!(block_len(HEAP_GRANT_MAX + 1), Err(err::EINVAL), "over the kernel cap");
        assert_eq!(block_len(u32::MAX), Err(err::EINVAL));
    }

    #[test]
    fn a_service_grant_from_64_kib_gets_a_block_of_its_class() {
        assert_eq!(block_len_for(0, true), Ok(None), "a service without a grant stays in place");
        assert_eq!(block_len_for(SVC_HEAP_BLOCK_MIN - 1, true), Ok(None));
        assert_eq!(block_len_for(SVC_HEAP_BLOCK_MIN, true), Ok(Some(64 << 10)));
        assert_eq!(block_len_for(200 << 10, true), Ok(Some(256 << 10)));
        assert_eq!(block_len_for(512 << 10, true), Ok(Some(512 << 10)));
        assert_eq!(block_len_for(HEAP_GRANT_MAX + 1, true), Err(err::EINVAL));
        // a core app with the same grant keeps its in-place heap (home-app asks 256 KiB), and big grants are alike
        assert_eq!(block_len_for(256 << 10, false), Ok(None));
        assert_eq!(block_len_for(3 << 20, true), block_len(3 << 20));
    }

    #[test]
    fn service_blocks_are_aligned_in_the_system_half_and_never_overlap() {
        let mut a = palloc();
        // net-like (256 KiB), a second 64 KiB service, a 512 KiB one: each at its own alignment, all in SYS_BAND
        let mut seen: std::vec::Vec<(usize, usize)> = std::vec::Vec::new();
        for (owner, grant) in [(8usize, 256u32 << 10), (9, 64 << 10), (10, 512 << 10), (11, 200 << 10)] {
            a.set_quota(owner, 1 << 20).unwrap();
            let b = heap_in(&mut a, owner, grant, Origin::System).unwrap();
            assert_eq!(Some(b.len), block_len_for(grant, true).unwrap());
            assert!(in_band_min(b.off, b.len, Origin::System, SVC_BLOCK_MIN), "{b:?}");
            assert!(!in_band(b.off, b.len, Origin::System), "below an app block, so only the service class accepts it");
            assert!(b.off >= BAND, "never under the link windows");
            assert!(seen.iter().all(|&(o, l)| b.off + b.len <= o || o + l <= b.off), "{b:?} overlaps {seen:?}");
            seen.push((b.off, b.len));
        }
        for owner in 8..12 {
            end(&mut a, owner);
        }
        assert_eq!(a.usage(8), 0);
    }

    /// PMP: a service's view with a block is text + data + heap = 3 entries, leaving 5 of 8 (net uses four SHM windows).
    #[test]
    fn a_service_view_with_a_block_leaves_room_for_four_shm_windows() {
        let mut a = palloc();
        let s = link_slot(8).unwrap();
        a.set_quota(8, QUOTA + (256 << 10)).unwrap();
        a.alloc_at(8, Kind::Exec, s.text - CACHED_BASE, s.len, &mut Zero).unwrap();
        a.alloc_at(8, Kind::Data, s.data - CACHED_BASE, s.len, &mut Zero).unwrap();
        heap_in(&mut a, 8, 256 << 10, Origin::System).unwrap();
        let regions: std::vec::Vec<_> = a.blocks().filter(|b| b.owner == 8).map(|b| u_region(&b)).collect();
        assert_eq!(regions.len(), 3);
        let p = crate::pmp::plan(&regions, 128).unwrap();
        assert_eq!(p.used(), 3);
        assert!(p.used() + 4 <= 8, "four shm windows still fit");
    }

    #[test]
    fn sbrk_past_the_data_place_lands_in_the_heap_block() {
        let s: Slot = link_slot(8).unwrap();
        let base = u_base(BAND);
        // a 6 MB grant gets an 8 MB block, and the app may use all of it (L2)
        let len = block_len(6 << 20).unwrap().unwrap();
        assert_eq!(len, 8 << 20);
        let mut h = Heap::in_block(base, len);
        // the first break is the block's base, far past the data place
        let old = h.sbrk(s.len as isize * 2);
        assert_eq!(old, base as isize);
        assert!(old as usize >= s.data + s.len);
        assert_eq!(h.brk, base + 2 * s.len);
        // what SBRK gave is the app's to pass to a syscall, both ways; the data place stays its own too
        assert!(user_range(&s, h.block(), base, 2 * s.len, Dir::Out));
        assert!(user_range(&s, h.block(), s.data, s.len, Dir::Out));
        assert!(!user_range(&s, None, base, 4, Dir::In), "no block, no heap there");
        // past the grant, up to the block's end exactly, then ENOMEM; the break never moves on a refusal
        assert_eq!(h.sbrk((8 << 20) - 2 * s.len as isize), (base + 2 * s.len) as isize);
        assert_eq!(h.brk, base + (8 << 20));
        assert_eq!(h.sbrk(1), err::ENOMEM, "a request past the block is refused");
        assert_eq!(h.sbrk(-(9 << 20)), err::EINVAL, "below the heap's start");
        assert_eq!(h.brk, base + (8 << 20));
        // the PMP bound is the block's end too: the kernel accepts the block, never a byte past it
        assert!(user_range(&s, h.block(), base + (8 << 20) - 4, 4, Dir::Out));
        assert!(!user_range(&s, h.block(), base + (8 << 20) - 4, 5, Dir::In));
    }

    #[test]
    fn an_in_place_heap_is_todays() {
        let s = link_slot(0).unwrap();
        let mut h = Heap::in_place(s.data + 0x100, s.data, s.len, crate::image::STACK_RESERVE);
        assert_eq!((h.block(), h.end), (None, s.data + s.len - crate::image::STACK_RESERVE));
        assert_eq!(h.sbrk((h.end - h.start) as isize), (s.data + 0x100) as isize);
        assert_eq!(h.sbrk(1), err::ENOMEM);
        assert_eq!(h.sbrk(isize::MIN), err::EINVAL, "wraps");
    }

    /// A heap block for `owner` the way the reaper takes it: in its origin's half of the band, zeroing at most a chunk
    /// per call (`alloc_scrubbed`), with the scrub passes run in between while the range is `Dirty`.
    fn heap_in(a: &mut Palloc, owner: usize, heap_max: u32, origin: Origin) -> Result<Block, Error> {
        loop {
            let r = a.alloc_scrubbed(
                owner,
                Kind::Data,
                heap_max as usize,
                Purpose::AppHeap,
                Life::Process,
                band(origin),
                &mut Zero,
            );
            match r {
                Err(Error::Dirty) => {
                    while a.scrub_pending() > 0 {
                        a.scrub_some(crate::palloc::SCRUB_CHUNK, &mut Zero);
                    }
                }
                r => return r.map(|r| r.1),
            }
        }
    }

    /// The reaper's sequence for a process with a heap block, on the real allocator: text and data at the place, the
    /// heap first-fit in its origin's half of the band, quota `QUOTA + block`.
    fn start_as(a: &mut Palloc, owner: usize, heap_max: u32, origin: Origin) -> Result<(usize, usize), Error> {
        let s = link_slot(owner).unwrap();
        let len = block_len(heap_max).unwrap().unwrap();
        a.set_quota(owner, QUOTA + len)?;
        a.alloc_at(owner, Kind::Exec, s.text - CACHED_BASE, s.len, &mut Zero)?;
        a.alloc_at(owner, Kind::Data, s.data - CACHED_BASE, s.len, &mut Zero)?;
        let b = heap_in(a, owner, heap_max, origin)?;
        assert!(in_band(b.off, b.len, origin), "{b:?} outside the {origin:?} half");
        assert_eq!(u_region(&b).base as usize, u_base(b.off));
        Ok((b.off, b.len))
    }

    fn start(a: &mut Palloc, owner: usize, heap_max: u32) -> Result<(usize, usize), Error> {
        start_as(a, owner, heap_max, Origin::System)
    }

    fn end(a: &mut Palloc, owner: usize) {
        a.revoke(owner);
        assert_eq!(a.release_owner(owner, &AllDropped, &mut Zero), Ok(true));
        assert_eq!(a.usage(owner), 0);
    }

    fn palloc() -> Palloc {
        let mut a = Palloc::EMPTY;
        a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
        a
    }

    #[test]
    fn a_system_heap_takes_the_4_mb_slot_and_the_quota() {
        let mut a = palloc();
        assert_eq!(start(&mut a, 8, SYS_HEAP_MAX), Ok((0x80_0000, 4 << 20)));
        assert_eq!(a.usage(8), QUOTA + (4 << 20), "the quota is the place's two blocks plus the heap block");
        // the system half has one 4 MB slot (#917: the next one would end on the SD half's start, closer than a guard)
        assert_eq!(start(&mut a, 9, SYS_HEAP_MAX), Err(Error::NoSpace));
        // and no 8 MB block at all
        assert_eq!(start(&mut a, 10, 8 << 20), Err(Error::NoSpace));
        end(&mut a, 10);
        end(&mut a, 9);
        // one heap block per grant: a second one is over the quota
        assert_eq!(heap_in(&mut a, 8, (1 << 20) + 1, Origin::System), Err(Error::Quota));
        // the heap block is freed at process end, with the place's blocks, and its slot is free again
        end(&mut a, 8);
        assert!(a.blocks().all(|b| b.owner != 8));
        assert_eq!(start(&mut a, 9, SYS_HEAP_MAX), Ok((0x80_0000, 4 << 20)));
    }

    /// #755: SD apps fill only their half; the next SD heap finds no room there, and system apps still get theirs.
    #[test]
    fn sd_apps_fill_their_half_and_system_apps_keep_their_room() {
        let mut a = palloc();
        assert_eq!(start_as(&mut a, 8, SD_HEAP_MAX, Origin::Sd), Ok((SD_BAND.0, 8 << 20)));
        // the rest of the SD half (0x180_0000..0x1C0_0000) holds no 8 MB or 4 MB block next to it
        for (o, g) in [(9, SD_HEAP_MAX), (10, (2 << 20) + 1)] {
            assert_eq!(
                start_as(&mut a, o, g, Origin::Sd),
                Err(Error::NoSpace),
                "SD half full: the reaper's HeapBudget"
            );
            end(&mut a, o);
        }
        assert_eq!(start_as(&mut a, 11, SYS_HEAP_MAX, Origin::System), Ok((0x80_0000, 4 << 20)));
        // above the 4 MB block, a guard on, no 2 MB block fits the system half (0xC0_0000 touches the 4 MB block,
        // 0xE0_0000 would end on the SD half's start), however free the SD half's rest is
        assert_eq!(start_as(&mut a, 12, (1 << 20) + 1, Origin::System), Err(Error::NoSpace));
        end(&mut a, 12);
        // once the SD app ends, its half takes the next SD heap
        end(&mut a, 8);
        assert_eq!(start_as(&mut a, 9, 2 << 20, Origin::Sd), Ok((SD_BAND.0, 2 << 20)));
    }

    /// #755, #917: a grant over its origin's cap is refused (never clamped); exactly the cap is accepted.
    #[test]
    fn a_grant_over_its_origins_cap_is_refused() {
        assert!(origin_fits(SD_HEAP_MAX, Origin::Sd) && !origin_fits(SD_HEAP_MAX + 1, Origin::Sd));
        assert!(origin_fits(SYS_HEAP_MAX, Origin::System) && !origin_fits(SYS_HEAP_MAX + 1, Origin::System));
        assert!(!origin_fits(HEAP_GRANT_MAX, Origin::System), "no 8 MB system heap since ECC (#917)");
        assert_eq!(block_len(SD_HEAP_MAX), Ok(Some(SD_HEAP_MAX as usize)));
        assert_eq!(block_len(HEAP_GRANT_MAX + 1), Err(err::EINVAL), "over every origin's cap");
    }

    /// #755: system heap blocks never enter the SD half, however many there are; the SD half then still takes its
    /// largest block.
    #[test]
    fn a_system_block_never_enters_the_sd_half() {
        let mut a = palloc();
        let mut placed = 0;
        for owner in 0..crate::palloc::OWNERS {
            a.set_quota(owner, 16 << 20).unwrap();
            match heap_in(&mut a, owner, (1 << 20) + 1, Origin::System) {
                Ok(b) => {
                    assert!(b.off + b.len <= SYS_BAND.1, "{b:?}");
                    placed += 1;
                }
                Err(e) => {
                    assert_eq!(e, Error::NoSpace);
                    break;
                }
            }
        }
        assert!(placed >= 2, "{placed}");
        let sd = crate::palloc::OWNERS - 1;
        end(&mut a, sd);
        a.set_quota(sd, 16 << 20).unwrap();
        assert_eq!(heap_in(&mut a, sd, SD_HEAP_MAX, Origin::Sd).map(|b| b.off), Ok(SD_BAND.0));
    }

    /// Records what was zeroed.
    struct Rec(std::vec::Vec<(usize, usize)>);
    impl Scrub for Rec {
        fn zero(&mut self, off: usize, len: usize, _: Kind) -> bool {
            self.0.push((off, len));
            true
        }
    }
    /// Hart 1 acknowledged dropping views up to this sequence number.
    struct Upto(u32);
    impl fence::Acks for Upto {
        fn dropped(&self, hart: usize, _: usize) -> u32 {
            if hart == 1 {
                self.0
            } else {
                0
            }
        }
    }

    /// The reaper's whole sequence with the fence (#664): all three blocks granted to hart 1 and in one view. The heap
    /// block is held until hart 1 acknowledges dropping that view, then freed and zeroed with the place's blocks.
    #[test]
    fn the_heap_block_is_freed_at_process_end_behind_the_fence() {
        let (owner, heap_max) = (8, 3 << 20);
        let s = link_slot(owner).unwrap();
        let len = block_len(heap_max).unwrap().unwrap();
        let mut a = palloc();
        let mut z = Rec(std::vec::Vec::new());
        a.set_quota(owner, QUOTA + len).unwrap();
        let (hx, _) = a.alloc_at(owner, Kind::Exec, s.text - CACHED_BASE, s.len, &mut z).unwrap();
        let (hd, _) = a.alloc_at(owner, Kind::Data, s.data - CACHED_BASE, s.len, &mut z).unwrap();
        let (hh, b) =
            a.alloc_with(owner, Kind::Data, heap_max as usize, Purpose::AppHeap, Life::Process, &mut z).unwrap();
        assert_eq!((b.off, b.len), (BAND, len));
        let g = [hx, hd, hh].map(|h| a.grant(owner, h, 1).unwrap());
        let regions = g.map(|g| g.region());
        let plan = crate::pmp::plan(&regions, crate::pmp::GRAN_P4).unwrap();
        let v = a.view(plan, crate::pmp::GRAN_P4, &g, &mut None, &Upto(0)).unwrap();
        let seq = v.tag().unwrap().seq();
        z.0.clear();
        // the process ended, hart 1 has not acknowledged the drop: nothing is freed, the heap block included
        a.revoke(owner);
        assert_eq!(a.release_owner(owner, &Upto(seq - 1), &mut z), Err(Error::InView));
        assert_eq!(a.usage(owner), QUOTA + len);
        assert!(z.0.is_empty());
        // acknowledged: all three blocks go; the place's two are zeroed at once, the heap block (larger than
        // SCRUB_CHUNK) in budgeted passes after it (#750 L3), every byte of it
        assert_eq!(a.release_owner(owner, &Upto(seq), &mut z), Ok(true));
        assert_eq!(a.usage(owner), 0);
        assert!(a.blocks().all(|b| b.owner != owner));
        assert!(z.0.iter().all(|&(o, _)| o < BAND), "the heap block was zeroed inside the reap: {:?}", z.0);
        assert_eq!(a.scrub_pending(), len);
        z.0.clear();
        while a.scrub_pending() > 0 {
            assert!(a.scrub_some(crate::palloc::SCRUB_CHUNK, &mut z) <= crate::palloc::SCRUB_CHUNK);
        }
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), len);
        assert!(z.0.iter().all(|&(o, l)| o >= BAND && o + l <= BAND + len));
    }

    /// #626 takes PMP entries 4-7 for shared-memory windows: an app view with a heap block stays within 4 entries
    /// (text, data, the heap block, one left for a stack block), wherever its place and whatever its grant.
    #[test]
    fn a_view_with_a_heap_block_takes_at_most_4_entries() {
        let cases = [
            (0, DEFAULT as u32 + 1, Origin::System),
            (8, 3 << 20, Origin::System),
            (15, SYS_HEAP_MAX, Origin::System),
            (3, SD_HEAP_MAX, Origin::Sd),
        ];
        for (place, heap_max, origin) in cases {
            let mut a = palloc();
            start_as(&mut a, place, heap_max, origin).unwrap();
            let regions: std::vec::Vec<_> = a.blocks().filter(|b| b.owner == place).map(|b| u_region(&b)).collect();
            assert_eq!(regions.len(), 3);
            let p = crate::pmp::plan(&regions, 128).unwrap();
            assert!(p.used() <= 4, "place {place}, grant {heap_max}: {} entries", p.used());
            assert_eq!(p.used(), 3, "one NAPOT entry per block");
        }
    }

    proptest! {
        /// #755: any sequence of heap starts and ends from either origin places every block in its own half of the
        /// band; an SD start never takes system room.
        #[test]
        fn every_heap_block_stays_in_its_origins_half(ops in prop::collection::vec((0usize..8, 1u32..=8, any::<bool>()), 1..24)) {
            let mut a = palloc();
            for (owner, mb, sd) in ops {
                let origin = if sd { Origin::Sd } else { Origin::System };
                a.revoke(owner);
                prop_assert_eq!(a.release_owner(owner, &AllDropped, &mut Zero), Ok(true));
                a.set_quota(owner, 16 << 20).unwrap();
                let grant = (mb << 20).max(DEFAULT as u32 + 1);
                if let Ok(b) = heap_in(&mut a, owner, grant, origin) {
                    prop_assert!(in_band(b.off, b.len, origin), "{:?} {:?}", b, origin);
                }
            }
        }

        /// Any grant: the block holds it, and SBRK never gives below its base or past its end (the PMP's bound).
        #[test]
        fn the_block_holds_the_grant(heap_max in (DEFAULT as u32 + 1)..=HEAP_GRANT_MAX, steps in prop::collection::vec(-(1isize << 22)..(1isize << 22), 1..20)) {
            let len = block_len(heap_max).unwrap().unwrap();
            prop_assert!(len.is_power_of_two() && len >= heap_max as usize && len < 2 * heap_max as usize + BLOCK_MIN);
            let base = u_base(BAND.next_multiple_of(len));
            let mut h = Heap::in_block(base, len);
            for incr in steps {
                let _ = h.sbrk(incr);
                prop_assert!(h.brk >= base && h.brk <= base + len);
            }
        }
    }
}
