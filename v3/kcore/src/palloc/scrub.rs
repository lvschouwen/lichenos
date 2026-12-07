//! Deferred zeroing (#750, rev-750 L3). Zeroing a freed block runs on core 0's serve loop at about 8.4 µs per KB on
//! the badge (a 16 MB heap block: 134 ms), so a block larger than `SCRUB_CHUNK` is not zeroed when it is freed: its
//! pages stay dirty and its range waits in a short queue, and `scrub_some` zeroes at most a budget of it per call
//! (the reaper calls it once per serve pass). Nothing about the rules changes:
//! - a page is never granted dirty: `take` zeroes every dirty page of a new block first, a queued one included;
//! - only free pages are zeroed here (not used, not clean): a page a new block took since was zeroed by `take`, and
//!   is used or clean, so the scrub skips it and never touches live memory;
//! - a queued range was freed behind the reap fence (#664), so no view reaches its pages.
//!
//! The queue holds `DEFERRED` ranges; a block freed while it is full is zeroed at once, as before.
//!
//! Starts are bounded the same way (`alloc_scrubbed`): a heap block whose range holds more than `SCRUB_CHUNK` of dirty
//! pages (boot leaves the chip dirty, a reap leaves a large block dirty) is not zeroed in the start. Its range is
//! queued and the start refused with `Dirty`; the caller retries once the passes have zeroed it.
use super::{Kind, Palloc, PAGE};

/// Largest block zeroed when it is freed, and the default budget of one `scrub_some` pass (about 2 ms on the badge).
pub const SCRUB_CHUNK: usize = 256 << 10;
/// Ranges waiting for their zeroing at most.
pub const DEFERRED: usize = 4;

/// A freed range whose zeroing waits (`len` 0: an empty entry).
#[derive(Clone, Copy)]
pub(super) struct Pending {
    pub(super) off: usize,
    pub(super) len: usize,
    pub(super) kind: Kind,
}
impl Pending {
    pub(super) const NONE: Pending = Pending { off: 0, len: 0, kind: Kind::Data };
}

impl Palloc {
    /// `alloc_with`, but zeroing at most `SCRUB_CHUNK` in this call, so a start stays as short as a reap (#750 L3).
    /// Where the first-fit range holds more dirty pages, the range is queued for `scrub_some` and `Dirty` comes back
    /// with nothing taken; a retry after enough passes finds it clean. With the queue full and the range not in it,
    /// the block is zeroed here as `alloc_with` would (correct, just not bounded).
    pub fn alloc_scrubbed(
        &mut self,
        owner: usize,
        kind: Kind,
        req: usize,
        purpose: super::Purpose,
        life: super::Life,
        s: &mut dyn super::Scrub,
    ) -> Result<(super::Handle, super::Block), super::Error> {
        self.app_owner(owner)?;
        let w = self.rounded(owner, kind, req, purpose, life)?;
        let i = self.admit(owner, kind, w.len)?;
        let a = &self.arenas[kind as usize];
        let n = w.len / PAGE;
        let p = a.find(n).ok_or(super::Error::NoSpace)?;
        let dirty = (p..p + n).filter(|&q| !a.clean.get(q)).count() * PAGE;
        let off = a.base + p * PAGE;
        if dirty > SCRUB_CHUNK && (self.queued(off, w.len) || self.defer(off, w.len, kind)) {
            return Err(super::Error::Dirty);
        }
        self.take(i, p, w, s)
    }

    /// Is all of `[off, off + len)` inside one queued range?
    fn queued(&self, off: usize, len: usize) -> bool {
        self.pending.iter().any(|q| q.len > 0 && q.off <= off && off + len <= q.off + q.len)
    }

    /// Queue the zeroing of a freed range; false when the queue is full (the caller zeroes it now).
    pub(super) fn defer(&mut self, off: usize, len: usize, kind: Kind) -> bool {
        match self.pending.iter_mut().find(|p| p.len == 0) {
            Some(p) => {
                *p = Pending { off, len, kind };
                true
            }
            None => false,
        }
    }

    /// Bytes still queued for zeroing (some of them may have been taken and zeroed by `take` since).
    pub fn scrub_pending(&self) -> usize {
        self.pending.iter().map(|p| p.len).sum()
    }

    /// Zero up to `budget` bytes of the queued ranges' free, dirty pages, front first. Returns the bytes it zeroed.
    /// A failed zeroing stops the pass; those pages stay dirty and queued, and `take` zeroes them before any grant.
    pub fn scrub_some(&mut self, budget: usize, s: &mut dyn super::Scrub) -> usize {
        let mut done = 0;
        for k in 0..DEFERRED {
            while self.pending[k].len > 0 && done < budget {
                let Pending { off, len, kind } = self.pending[k];
                let a = &mut self.arenas[kind as usize];
                let p = (off - a.base) / PAGE;
                let want = len.min(budget - done).max(PAGE) / PAGE;
                // the leading run of pages of one state: free and dirty (zero them) or not (skip them)
                let dirty = |q: usize| !a.used.get(q) && !a.clean.get(q);
                let first = dirty(p);
                let run = (p..p + want).take_while(|&q| dirty(q) == first).count();
                if first {
                    if !s.zero(off, run * PAGE, kind) {
                        return done;
                    }
                    a.clean.set(p, run, true);
                    done += run * PAGE;
                }
                self.pending[k] = if run * PAGE == len {
                    Pending::NONE
                } else {
                    Pending { off: off + run * PAGE, len: len - run * PAGE, kind }
                };
            }
        }
        done
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::super::{fence, Life, Palloc, Purpose, Scrub, DATA_ARENA, EXEC_ARENA};
    use super::*;
    use std::vec::Vec;

    struct Rec(Vec<(usize, usize)>);
    impl Scrub for Rec {
        fn zero(&mut self, off: usize, len: usize, _: Kind) -> bool {
            self.0.push((off, len));
            true
        }
    }
    struct Dropped;
    impl fence::Acks for Dropped {
        fn dropped(&self, _: usize, _: usize) -> u32 {
            u32::MAX
        }
    }
    const MB: usize = 1 << 20;

    fn heap(a: &mut Palloc, owner: usize, len: usize, z: &mut Rec) -> usize {
        a.set_quota(owner, 16 * MB).unwrap();
        a.alloc_with(owner, Kind::Data, len, Purpose::AppHeap, Life::Process, z).unwrap().1.off
    }

    fn palloc() -> Palloc {
        let mut a = Palloc::EMPTY;
        a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
        a
    }

    /// A large block is not zeroed in the reap; budgeted passes zero all of it, never more than the budget each.
    #[test]
    fn a_large_block_is_zeroed_in_budgeted_passes() {
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        let off = heap(&mut a, 1, 4 * MB, &mut z);
        z.0.clear();
        assert_eq!(a.release_owner(1, &Dropped, &mut z), Ok(true));
        assert!(z.0.is_empty(), "zeroed inside the reap");
        let mut passes = 0;
        while a.scrub_pending() > 0 {
            let n = a.scrub_some(SCRUB_CHUNK, &mut z);
            assert!(n > 0 && n <= SCRUB_CHUNK);
            passes += 1;
        }
        assert_eq!(passes, 4 * MB / SCRUB_CHUNK);
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), 4 * MB);
        assert!(z.0.iter().all(|&(o, l)| o >= off && o + l <= off + 4 * MB));
        // all clean now: the next block there needs no zeroing at grant
        z.0.clear();
        assert_eq!(heap(&mut a, 2, 4 * MB, &mut z), off);
        assert!(z.0.is_empty());
    }

    /// A queued range is never granted dirty, and the scrub never zeroes a page a new block took meanwhile.
    #[test]
    fn a_queued_range_is_never_granted_dirty_nor_zeroed_under_a_new_owner() {
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        let off = heap(&mut a, 1, 8 * MB, &mut z);
        assert_eq!(a.release_owner(1, &Dropped, &mut z), Ok(true));
        // a new 4 MB block takes the front of the queued range: `take` zeroes it before the grant
        z.0.clear();
        assert_eq!(heap(&mut a, 2, 4 * MB, &mut z), off);
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), 4 * MB);
        assert!(z.0.iter().all(|&(o, l)| o >= off && o + l <= off + 4 * MB));
        // the scrub then zeroes only the free back half, never owner 2's live front half
        z.0.clear();
        while a.scrub_pending() > 0 {
            a.scrub_some(SCRUB_CHUNK, &mut z);
        }
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), 4 * MB);
        assert!(z.0.iter().all(|&(o, _)| o >= off + 4 * MB), "{:x?}", z.0);
    }

    /// A start never zeroes more than one chunk (#750 L3): a dirty range is queued and refused (`Dirty`), nothing
    /// taken; once the passes have zeroed it, the same request takes it without zeroing anything.
    #[test]
    fn a_start_on_dirty_pages_waits_for_the_scrub() {
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        a.set_quota(1, 16 * MB).unwrap();
        let ask =
            |a: &mut Palloc, z: &mut Rec| a.alloc_scrubbed(1, Kind::Data, 4 * MB, Purpose::AppHeap, Life::Process, z);
        // every page starts dirty (boot): refused, queued, nothing zeroed or held
        assert_eq!(ask(&mut a, &mut z).map(|r| r.1.off), Err(super::super::Error::Dirty));
        assert!(z.0.is_empty());
        assert_eq!((a.usage(1), a.scrub_pending()), (0, 4 * MB));
        // asking again does not queue it twice
        assert_eq!(ask(&mut a, &mut z).map(|r| r.1.off), Err(super::super::Error::Dirty));
        assert_eq!(a.scrub_pending(), 4 * MB);
        while a.scrub_pending() > 0 {
            assert!(a.scrub_some(SCRUB_CHUNK, &mut z) <= SCRUB_CHUNK);
        }
        z.0.clear();
        let b = ask(&mut a, &mut z).unwrap().1;
        assert!(z.0.is_empty(), "zeroed again at grant: {:x?}", z.0);
        assert_eq!((b.len, a.usage(1)), (4 * MB, 4 * MB));
        // a small block is never refused: one chunk of zeroing is within the bound
        a.set_quota(2, MB).unwrap();
        assert!(a.alloc_scrubbed(2, Kind::Data, SCRUB_CHUNK, Purpose::AppHeap, Life::Process, &mut z).is_ok());
    }

    /// The bench order of check-b around `life.fault_perf` (#750 L3 regression hunt): a 16 MB heap freed into the
    /// queue, then 31 rogue lives at place 8 (text and data at the link place, reaped behind the fence) with a scrub
    /// pass after every step, as `reaper::poll` runs one per serve pass. No scrub pass ever zeroes a page of a live
    /// block, every rogue block is handed out clean, and the queue drains.
    #[test]
    fn scrub_passes_between_rogue_lives_never_touch_a_live_block() {
        struct Watch {
            live: Vec<(usize, usize)>,
            hits: usize,
        }
        impl Scrub for Watch {
            fn zero(&mut self, off: usize, len: usize, _: Kind) -> bool {
                self.hits += self.live.iter().filter(|&&(o, l)| off < o + l && o < off + len).count();
                true
            }
        }
        let mut a = palloc();
        let mut w = Watch { live: Vec::new(), hits: 0 };
        a.set_quota(1, 16 * MB).unwrap();
        let (_, big) = a.alloc_with(1, Kind::Data, 16 * MB, Purpose::AppHeap, Life::Process, &mut w).unwrap();
        assert_eq!(a.release_owner(1, &Dropped, &mut w), Ok(true));
        assert_eq!(a.scrub_pending(), big.len);
        let s = crate::life::link_slot(8).unwrap();
        a.set_quota(8, 2 * s.len).unwrap();
        for _ in 0..31 {
            let (_, t) = a.alloc_at(8, Kind::Exec, s.text - super::super::CACHED_BASE, s.len, &mut w).unwrap();
            let (_, d) = a.alloc_at(8, Kind::Data, s.data - super::super::CACHED_BASE, s.len, &mut w).unwrap();
            w.live = std::vec![(t.off, t.len), (d.off, d.len)];
            a.scrub_some(SCRUB_CHUNK, &mut w);
            a.revoke(8);
            w.live.clear();
            assert_eq!(a.release_owner(8, &Dropped, &mut w), Ok(true));
            a.scrub_some(SCRUB_CHUNK, &mut w);
        }
        assert_eq!(w.hits, 0, "a scrub pass zeroed a live block");
        // 62 passes of 256 KB: 512 KB of the 16 MB are left, two more passes
        assert_eq!(a.scrub_pending(), 2 * SCRUB_CHUNK);
        a.scrub_some(SCRUB_CHUNK, &mut w);
        a.scrub_some(SCRUB_CHUNK, &mut w);
        assert_eq!((a.scrub_pending(), w.hits), (0, 0));
    }

    /// A small block is zeroed at once, as before; with the queue full a large one is too.
    #[test]
    fn small_blocks_and_a_full_queue_zero_at_once() {
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        heap(&mut a, 1, SCRUB_CHUNK, &mut z);
        z.0.clear();
        assert_eq!(a.release_owner(1, &Dropped, &mut z), Ok(true));
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), SCRUB_CHUNK);
        assert_eq!(a.scrub_pending(), 0);
        for o in 1..=DEFERRED + 1 {
            heap(&mut a, o, MB, &mut z);
        }
        z.0.clear();
        for o in 1..=DEFERRED + 1 {
            assert_eq!(a.release_owner(o, &Dropped, &mut z), Ok(true));
        }
        assert_eq!(a.scrub_pending(), DEFERRED * MB);
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), MB, "the one past the queue is zeroed at once");
    }
}
