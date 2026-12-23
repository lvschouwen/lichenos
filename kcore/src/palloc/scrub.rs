//! Deferred zeroing (#750, rev-750 L3). Zeroing a freed block runs on core 0's serve loop at about 8.4 µs per KB on
//! the badge (a 16 MB heap block: 134 ms), so a block larger than `SCRUB_CHUNK` is not zeroed when it is freed: its
//! pages stay dirty and its range waits in a short queue, and `scrub_some` zeroes at most a budget of it per call
//! (the reaper calls it once per serve pass). Nothing about the rules changes:
//! - a page is never granted dirty: `take` zeroes every dirty page of a new block first, a queued one included;
//! - only free pages are zeroed here (not used, not clean): a page a new block took since was zeroed by `take`, and
//!   is used or clean, so the scrub skips it and never touches live memory;
//! - a queued range was freed behind the reap fence (#664), so no view reaches its pages.
//!
//! The queue holds `DEFERRED` ranges; a large block freed while it is full stays dirty (a counted fallback) until a
//! start queues it or `take` zeroes it (rev-750 L4).
//!
//! Starts are bounded the same way (`alloc_scrubbed`): a heap block whose range holds more than `SCRUB_PASS` of dirty
//! pages (boot leaves the chip dirty, a reap leaves a large block dirty) is not zeroed in the start. Its range is
//! queued and the start refused with `Dirty`; the caller retries once the passes have zeroed it.
use super::{Kind, Palloc, PAGE};

/// Largest block zeroed when it is freed (about 2 ms: the place blocks of every app and the bring-up's blocks).
pub const SCRUB_CHUNK: usize = 256 << 10;
/// The budget of one background `scrub_some` pass, and the most a start zeroes inline (`alloc_scrubbed`): about
/// 0.3 ms. A pass zeroes through the cached alias (the uncached one is read-only for M, PMA 6); a start whose last
/// 256 KB were zeroed inline took 2.8 ms (0adfc8b1 start_us), so the start's bound is the pass's.
pub const SCRUB_PASS: usize = 32 << 10;
const _: () = assert!(SCRUB_PASS <= SCRUB_CHUNK && SCRUB_PASS.is_multiple_of(PAGE));
/// Ranges waiting for their zeroing at most. A range touching or overlapping a queued one of its kind joins it
/// (`defer`), so neighbouring frees take one entry.
pub const DEFERRED: usize = 8;

/// A freed range whose zeroing waits (`len` 0: an empty entry).
#[derive(Clone, Copy)]
pub(super) struct Pending {
    pub(super) off: usize,
    pub(super) len: usize,
    pub(super) kind: Kind,
}
impl Pending {
    /// `Kind::Exec` is 0: a non-zero entry would move the whole `Palloc` static from bss into .data (8 KB of the
    /// load region); an empty entry's kind is never read.
    pub(super) const NONE: Pending = Pending { off: 0, len: 0, kind: Kind::Exec };
}

impl Palloc {
    /// `alloc_with`, but zeroing at most `SCRUB_PASS` in this call, so a start stays as short as a pass (#750 L3).
    /// Where the first-fit range holds more dirty pages, the range is queued for `scrub_some` and `Dirty` comes back
    /// with nothing taken; a retry after enough passes finds it clean. With the queue full and the range not in it,
    /// the start is refused `Dirty` all the same and the fallback counted (rev-750 L4: never a whole large block
    /// zeroed inline, up to 134 ms of core 0); the queue drains in passes, and a retry then queues the range. The
    /// block lies wholly inside the physical range `within` (#755: its origin's half of the heap band); `NoSpace`
    /// when that range has no room.
    #[allow(clippy::too_many_arguments)] // `alloc_with`'s six, plus the range
    pub fn alloc_scrubbed(
        &mut self,
        owner: usize,
        kind: Kind,
        req: usize,
        purpose: super::Purpose,
        life: super::Life,
        within: (usize, usize),
        s: &mut dyn super::Scrub,
    ) -> Result<(super::Handle, super::Block), super::Error> {
        self.app_owner(owner)?;
        let w = self.rounded(owner, kind, req, purpose, life)?;
        let i = self.admit(owner, kind, w.len)?;
        let a = &self.arenas[kind as usize];
        let n = w.len / PAGE;
        let p = a.find_in(n, within).ok_or(super::Error::NoSpace)?;
        let dirty = (p..p + n).filter(|&q| !a.clean.get(q)).count() * PAGE;
        let off = a.base + p * PAGE;
        if dirty > SCRUB_PASS {
            if !self.queued(off, w.len) && !self.defer(off, w.len, kind) {
                self.scrub_fallbacks = self.scrub_fallbacks.saturating_add(1);
            }
            return Err(super::Error::Dirty);
        }
        self.take(i, p, w, s)
    }

    /// `alloc_kernel`, zeroing at most `budget` bytes in this call (#967: an app chooses when a shared block is made and
    /// how large it is). The dirty pages of the first-fit range are zeroed front first; while some are left, `Dirty`
    /// comes back with nothing taken, and the next call goes on where this one stopped. So nobody sees the block before
    /// all of it is clean. The range is the call's own work, not queued behind the freed blocks `scrub_some` clears.
    pub fn alloc_kernel_stepped(
        &mut self,
        kind: Kind,
        req: usize,
        purpose: super::Purpose,
        life: super::Life,
        budget: usize,
        s: &mut dyn super::Scrub,
    ) -> Result<(super::Handle, super::Block), super::Error> {
        let w = self.rounded(super::KERNEL, kind, req, purpose, life)?;
        let i = self.admit(super::KERNEL, kind, w.len)?;
        let a = &mut self.arenas[kind as usize];
        let n = w.len / PAGE;
        let p = a.find(n).ok_or(super::Error::NoSpace)?;
        let mut left = budget / PAGE;
        let mut q = p;
        while let Some(d) = (q..p + n).find(|&q| !a.clean.get(q)) {
            if left == 0 {
                return Err(super::Error::Dirty);
            }
            let run = (d..p + n).take(left).take_while(|&r| !a.clean.get(r)).count();
            if !s.zero(a.base + d * PAGE, run * PAGE, kind) {
                return Err(super::Error::Scrub);
            }
            a.clean.set(d, run, true);
            (left, q) = (left - run, d + run);
        }
        self.take(i, p, w, s)
    }

    /// (fallbacks, failures) since boot: a large range the full queue could not take (`alloc_scrubbed`, `drop_slot`:
    /// its pages stay dirty until a start queues them or `take` zeroes them) and a zeroing pass that failed (its range
    /// was dropped from the queue, its pages stay dirty and are zeroed before any grant, or the grant fails).
    pub fn scrub_counts(&self) -> (u32, u32) {
        (self.scrub_fallbacks, self.scrub_failures)
    }

    /// Is all of `[off, off + len)` inside one queued range?
    fn queued(&self, off: usize, len: usize) -> bool {
        self.pending.iter().any(|q| q.len > 0 && q.off <= off && off + len <= q.off + q.len)
    }

    /// Queue the zeroing of a range; false when the queue is full (the caller counts a fallback). A range touching or
    /// overlapping a queued one of its kind widens that entry: their union is one run of pages, and the passes skip
    /// what is used or clean in it anyway.
    pub(super) fn defer(&mut self, off: usize, len: usize, kind: Kind) -> bool {
        if let Some(p) =
            self.pending.iter_mut().find(|p| p.len > 0 && p.kind == kind && off <= p.off + p.len && p.off <= off + len)
        {
            let (lo, hi) = (p.off.min(off), (p.off + p.len).max(off + len));
            *p = Pending { off: lo, len: hi - lo, kind };
            return true;
        }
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
    /// A failed zeroing stops the pass and drops that range from the queue (rev-750 L6: counted, never retried every
    /// pass; a failure is the controller's sticky error, so the next try would fail too). Its pages stay dirty, and
    /// `take` zeroes them before any grant or refuses it (`Scrub`).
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
                        self.pending[k] = Pending::NONE;
                        self.scrub_failures = self.scrub_failures.saturating_add(1);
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
    use super::super::{fence, Error, Handle, Life, Palloc, Purpose, Scrub, APP_BLOCKS, DATA_ARENA, EXEC_ARENA};
    use super::*;
    use std::vec::Vec;

    /// An all-zero `Palloc::EMPTY` keeps the static in bss; a non-zero empty entry moved 8 KB into the load region.
    #[test]
    fn an_empty_entry_is_all_zero() {
        assert_eq!(Pending::NONE.kind as u8, 0);
        assert_eq!((Pending::NONE.off, Pending::NONE.len), (0, 0));
    }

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
    const ALL: (usize, usize) = (0, super::super::PSRAM_BYTES);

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

    /// #967: a dirty kernel block is made over several calls, none of which zeroes more than its budget, and it is only
    /// given out once every page of it was zeroed.
    #[test]
    fn a_kernel_block_is_cleared_in_steps_before_it_is_given_out() {
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        let make = |a: &mut Palloc, budget, z: &mut Rec| {
            a.alloc_kernel_stepped(Kind::Data, MB, Purpose::ShmObject, Life::Service, budget, z)
        };
        // boot leaves every page dirty
        let mut steps = 1;
        let b = loop {
            let before = z.0.len();
            let r = make(&mut a, SCRUB_PASS, &mut z);
            assert!(z.0[before..].iter().map(|r| r.1).sum::<usize>() <= SCRUB_PASS, "over the budget");
            match r {
                Ok((_, b)) => break b,
                Err(e) => assert_eq!(e, Error::Dirty),
            }
            assert_eq!(a.blocks().count(), 0, "nothing taken yet");
            steps += 1;
        };
        assert_eq!(steps, MB / SCRUB_PASS);
        let mut at = b.off;
        for &(off, len) in &z.0 {
            assert_eq!(off, at, "front first, each page once");
            at += len;
        }
        assert_eq!(at, b.off + b.len);
        // clean pages cost nothing: no budget is needed
        let h = a.kernel_block(Handle(APP_BLOCKS as u32)).map(|_| Handle(APP_BLOCKS as u32)).unwrap();
        assert_eq!(a.free_shm(h, &mut z), Ok(true));
        while a.scrub_some(SCRUB_PASS, &mut z) > 0 {}
        z.0.clear();
        assert_eq!(make(&mut a, 0, &mut z).unwrap().1.off, b.off);
        assert!(z.0.is_empty());
    }

    /// A step that fails to zero gives nothing out.
    #[test]
    fn a_failed_step_gives_out_nothing() {
        struct Bad;
        impl Scrub for Bad {
            fn zero(&mut self, _: usize, _: usize, _: Kind) -> bool {
                false
            }
        }
        let mut a = palloc();
        let r = a.alloc_kernel_stepped(Kind::Data, MB, Purpose::ShmObject, Life::Service, SCRUB_PASS, &mut Bad);
        assert_eq!(r.unwrap_err(), Error::Scrub);
        assert_eq!(a.blocks().count(), 0);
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
        let ask = |a: &mut Palloc, z: &mut Rec| {
            a.alloc_scrubbed(1, Kind::Data, 4 * MB, Purpose::AppHeap, Life::Process, ALL, z)
        };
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
        // a block of one pass is never refused; a 256 KB dirty one is (0adfc8b1: its inline zeroing took 2.8 ms)
        a.set_quota(2, MB).unwrap();
        assert!(a.alloc_scrubbed(2, Kind::Data, SCRUB_PASS, Purpose::AppHeap, Life::Process, ALL, &mut z).is_ok());
        a.set_quota(3, MB).unwrap();
        let big = a.alloc_scrubbed(3, Kind::Data, SCRUB_CHUNK, Purpose::AppHeap, Life::Process, ALL, &mut z);
        assert_eq!(big.map(|r| r.1.len), Err(super::super::Error::Dirty), "256 KB dirty: more than one pass");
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
        a.set_quota(1, 8 * MB).unwrap();
        let (_, big) = a.alloc_with(1, Kind::Data, 8 * MB, Purpose::AppHeap, Life::Process, &mut w).unwrap();
        assert_eq!(a.release_owner(1, &Dropped, &mut w), Ok(true));
        assert_eq!(a.scrub_pending(), big.len);
        let s = crate::life::link_slot(8).unwrap();
        a.set_quota(8, 2 * s.len).unwrap();
        for _ in 0..15 {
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
        // 30 passes of 256 KB: 512 KB of the 8 MB are left, two more passes
        assert_eq!(a.scrub_pending(), 2 * SCRUB_CHUNK);
        a.scrub_some(SCRUB_CHUNK, &mut w);
        a.scrub_some(SCRUB_CHUNK, &mut w);
        assert_eq!((a.scrub_pending(), w.hits), (0, 0));
    }

    /// A small block is zeroed at once, as before. rev-750 L4: with the queue full a large block is never zeroed
    /// inline, at free or at a start: the fallback is counted, its pages stay dirty and are never granted dirty.
    #[test]
    fn a_full_queue_never_zeroes_a_large_block_inline() {
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        heap(&mut a, 1, SCRUB_CHUNK, &mut z);
        z.0.clear();
        assert_eq!(a.release_owner(1, &Dropped, &mut z), Ok(true));
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), SCRUB_CHUNK);
        assert_eq!(a.scrub_pending(), 0);
        // 1 MB blocks first-fit 2 MB apart (the guard): never touching, one queue entry each
        let offs: Vec<usize> = (1..=DEFERRED + 1).map(|o| heap(&mut a, o, MB, &mut z)).collect();
        z.0.clear();
        for o in 1..=DEFERRED + 1 {
            assert_eq!(a.release_owner(o, &Dropped, &mut z), Ok(true));
        }
        assert!(z.0.is_empty(), "zeroed inline: {:x?}", z.0);
        assert_eq!(a.scrub_pending(), DEFERRED * MB);
        assert_eq!(a.scrub_counts(), (1, 0));
        // the block the queue could not take is still dirty: the next block there is zeroed before its grant
        z.0.clear();
        while a.scrub_pending() > 0 {
            a.scrub_some(SCRUB_PASS, &mut z);
        }
        assert!(z.0.iter().all(|&(o, l)| o + l <= offs[DEFERRED] || o >= offs[DEFERRED] + MB), "{:x?}", z.0);
    }

    /// rev-750 L4 at a start: with the queue full of ranges its own does not touch, a start on dirty pages is refused
    /// `Dirty` and counted, nothing zeroed or held; once the queue drains, the retry queues its range, and after the
    /// passes it takes it clean.
    #[test]
    fn a_start_with_the_queue_full_waits_instead_of_zeroing_inline() {
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        // fill the queue with exec ranges, which never join a data range
        for k in 0..DEFERRED {
            assert!(a.defer(EXEC_ARENA.0 + 2 * k * PAGE, PAGE, Kind::Exec));
        }
        a.set_quota(1, 16 * MB).unwrap();
        let ask = |a: &mut Palloc, z: &mut Rec| {
            a.alloc_scrubbed(1, Kind::Data, 4 * MB, Purpose::AppHeap, Life::Process, ALL, z).map(|r| r.1)
        };
        assert_eq!(ask(&mut a, &mut z), Err(super::super::Error::Dirty));
        assert_eq!((a.scrub_counts(), a.usage(1), z.0.len()), ((1, 0), 0, 0));
        while a.scrub_pending() > 0 {
            a.scrub_some(SCRUB_PASS, &mut z);
        }
        assert_eq!(ask(&mut a, &mut z), Err(super::super::Error::Dirty), "now queued");
        assert_eq!((a.scrub_counts(), a.scrub_pending()), ((1, 0), 4 * MB));
        while a.scrub_pending() > 0 {
            a.scrub_some(SCRUB_PASS, &mut z);
        }
        z.0.clear();
        assert_eq!(ask(&mut a, &mut z).map(|b| b.len), Ok(4 * MB));
        assert!(z.0.is_empty(), "zeroed at grant: {:x?}", z.0);
    }

    /// Ranges that touch join one entry, so adjacent frees never fill the queue.
    #[test]
    fn touching_ranges_share_one_entry() {
        let mut a = palloc();
        for k in 0..2 * DEFERRED {
            assert!(a.defer(0x80_0000 + k * MB, MB, Kind::Data));
        }
        assert_eq!(a.pending.iter().filter(|p| p.len > 0).count(), 1);
        assert_eq!(a.scrub_pending(), 2 * DEFERRED * MB);
        assert!(a.defer(0x80_0000 + MB / 2, MB, Kind::Data), "an overlap joins too");
        assert_eq!(a.scrub_pending(), 2 * DEFERRED * MB);
    }

    /// rev-750 L6: a zeroing pass that fails is counted and its range dropped, never retried every pass; its pages
    /// stay dirty, so `take` zeroes them before any grant.
    #[test]
    fn a_failed_pass_is_counted_and_not_retried() {
        struct Fails(usize);
        impl Scrub for Fails {
            fn zero(&mut self, _: usize, _: usize, _: Kind) -> bool {
                self.0 += 1;
                false
            }
        }
        let (mut a, mut z) = (palloc(), Rec(Vec::new()));
        heap(&mut a, 1, 4 * MB, &mut z);
        assert_eq!(a.release_owner(1, &Dropped, &mut z), Ok(true));
        let mut f = Fails(0);
        assert_eq!(a.scrub_some(SCRUB_PASS, &mut f), 0);
        assert_eq!((f.0, a.scrub_counts(), a.scrub_pending()), (1, (0, 1), 0));
        assert_eq!(a.scrub_some(SCRUB_PASS, &mut f), 0);
        assert_eq!(f.0, 1, "retried");
        // still dirty: the next owner's take zeroes the whole block before the grant
        z.0.clear();
        heap(&mut a, 2, 4 * MB, &mut z);
        assert_eq!(z.0.iter().map(|&(_, l)| l).sum::<usize>(), 4 * MB);
    }
}
