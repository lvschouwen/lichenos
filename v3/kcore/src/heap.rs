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
//! - **Freed with the process:** the block belongs to the process's palloc owner, so the reap's `release_owner` frees
//!   and zeroes it on every end (exit, fault, kill, a refused start) with the text and data blocks.
use crate::palloc::{CACHED_BASE, DATA_LINK, GUARD, PAGE, PSRAM_BYTES};
use lichen_abi::manifest::{heap_block, HEAP_BLOCK_MIN, HEAP_GRANT_MAX, SD_LIMITS};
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

/// Is a heap block at physical `off` of `len` bytes where heap blocks belong? The reaper refuses one that is not.
pub const fn in_band(off: usize, len: usize) -> bool {
    off >= BAND && len >= BLOCK_MIN && off.is_multiple_of(len) && len <= PSRAM_BYTES && off <= PSRAM_BYTES - len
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
    use crate::palloc::{fence, u_region, Error, Kind, Life, Palloc, Purpose, Scrub, DATA_ARENA, EXEC_ARENA};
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
        assert_eq!(block_len(HEAP_GRANT_MAX), Ok(Some(16 << 20)));
        assert_eq!(block_len(HEAP_GRANT_MAX + 1), Err(err::EINVAL), "over the kernel cap");
        assert_eq!(block_len(u32::MAX), Err(err::EINVAL));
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

    /// The reaper's sequence for a process with a heap block, on the real allocator: text and data at the place, the
    /// heap first-fit, quota `QUOTA + block`, then the reap.
    fn start(a: &mut Palloc, owner: usize, heap_max: u32) -> Result<(usize, usize), Error> {
        let s = link_slot(owner).unwrap();
        let len = block_len(heap_max).unwrap().unwrap();
        a.set_quota(owner, QUOTA + len)?;
        a.alloc_at(owner, Kind::Exec, s.text - CACHED_BASE, s.len, &mut Zero)?;
        a.alloc_at(owner, Kind::Data, s.data - CACHED_BASE, s.len, &mut Zero)?;
        let (_, b) = a.alloc_with(owner, Kind::Data, heap_max as usize, Purpose::AppHeap, Life::Process, &mut Zero)?;
        assert!(in_band(b.off, b.len), "{b:?} outside the band");
        assert_eq!(u_region(&b).base as usize, u_base(b.off));
        Ok((b.off, b.len))
    }

    fn palloc() -> Palloc {
        let mut a = Palloc::EMPTY;
        a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
        a
    }

    #[test]
    fn heap_blocks_take_the_8_mb_slots_and_the_quota() {
        let mut a = palloc();
        assert_eq!(start(&mut a, 8, 8 << 20), Ok((0x80_0000, 8 << 20)));
        assert_eq!(a.usage(8), QUOTA + (8 << 20), "the quota is the place's two blocks plus the heap block");
        // the next 8 MB slot touches the first one (no guard), so the next 8 MB block takes the one after
        assert_eq!(start(&mut a, 9, 8 << 20), Ok((0x180_0000, 8 << 20)));
        // one heap block per grant: a second one is over the quota
        assert_eq!(
            a.alloc_with(8, Kind::Data, PAGE, Purpose::AppHeap, Life::Process, &mut Zero).map(|r| r.1),
            Err(Error::Quota)
        );
        // the heap block is freed at process end, with the place's blocks
        a.revoke(8);
        assert_eq!(a.release_owner(8, &AllDropped, &mut Zero), Ok(true));
        assert_eq!(a.usage(8), 0);
        assert!(a.blocks().all(|b| b.owner != 8));
        // and its slot is free again for the next large heap (a 16 MB one would overlap owner 9's: no room)
        assert_eq!(start(&mut a, 10, 16 << 20), Err(Error::NoSpace));
        a.revoke(10);
        assert_eq!(a.release_owner(10, &AllDropped, &mut Zero), Ok(true));
        assert_eq!(start(&mut a, 8, 8 << 20), Ok((0x80_0000, 8 << 20)));
    }

    #[test]
    fn a_16_mb_heap_has_one_place_in_the_band() {
        let mut a = palloc();
        assert_eq!(start(&mut a, 8, HEAP_GRANT_MAX), Ok((0x100_0000, 16 << 20)));
        assert_eq!(start(&mut a, 9, HEAP_GRANT_MAX), Err(Error::NoSpace));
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
        for (place, heap_max) in [(0, DEFAULT as u32 + 1), (8, 3 << 20), (15, 8 << 20), (3, HEAP_GRANT_MAX)] {
            let mut a = palloc();
            start(&mut a, place, heap_max).unwrap();
            let regions: std::vec::Vec<_> = a.blocks().filter(|b| b.owner == place).map(|b| u_region(&b)).collect();
            assert_eq!(regions.len(), 3);
            let p = crate::pmp::plan(&regions, 128).unwrap();
            assert!(p.used() <= 4, "place {place}, grant {heap_max}: {} entries", p.used());
            assert_eq!(p.used(), 3, "one NAPOT entry per block");
        }
    }

    proptest! {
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
