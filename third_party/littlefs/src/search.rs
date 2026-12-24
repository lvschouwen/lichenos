//! LOCAL ADDITION (Lichen #982, see PROVENANCE.md): the search for free blocks in steps, and the map it makes.
//!
//! Upstream walks the whole volume in one go when the allocator has nothing left, into a map on the stack, and keeps the
//! part of the map that fits its cache: 32 blocks after the next commit. Here the walk can stop after any read and go on
//! later, and the whole map stays, so the next walk comes when its blocks are used up.
//!
//! **Why no block in use is ever handed out.** A walk is about the volume as it was when it began. It is thrown away when
//! anything was handed out or any directory changed since (`Search::stamp`), and only those two can give a block an owner
//! that the walk did not see: data comes into blocks that were handed out, and a file or a pair gets another place by a
//! commit. A map that is complete stays right, because every block that gets an owner after that comes out of the map.
//!
//! After a change that ended in an error memory and card may not agree on who owns what (`Fs::interrupted`). The next change
//! puts that right first, and until then nothing is searched.

use crate::dir::{MDir, StructureKind, Survivors};
use crate::file::{F_DIRTY, F_DUSTY, F_PENDING_PARENT, F_WRITING};
use crate::fs::{advance, bounded_index, Fs};
use crate::tag::{pair_null, INLINE};
use crate::{Buffer, Error, Result, Storage};

/// With fewer free blocks than this left in the map the next search is due, while there is still something for the changes
/// that cannot wait for it: the files of a program that ended, a power-off.
const LOW: u32 = 64;

/// So many blocks that an operation took can be told apart while nothing refers to them yet. A new directory in a folder that
/// splits takes four; the data of a file has one at a time.
const TAKEN: usize = 8;

/// What is known of the free blocks (`Volume::free_map`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreeMap {
    /// Enough of them.
    Known,
    /// There were none, and something has changed since, so a search may find some: only what needs a block waits for it.
    Stale,
    /// Too few, or none yet: every change waits for the search, so that it need not begin again.
    Missing,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    None,
    /// On its way, begun because the map was so.
    Walking(FreeMap),
    Ready,
}

/// The blocks of a file that are still to be marked: `left` of them, `head` first.
#[derive(Clone, Copy)]
struct Chain {
    head: u32,
    left: u32,
}
impl Chain {
    const NONE: Self = Self { head: 0, left: 0 };

    fn of<S: Storage>(head: u32, size: u32) -> Self {
        Self { head, left: crate::count::chain::<S>(size) }
    }
}

/// Where a walk stands. All of it is copied from what it is about, so a step needs nothing of the one before.
#[derive(Clone, Copy)]
struct Walk {
    /// The pair under way, its log cut to what the entries before `ids` need; its tail is the pair after it.
    dir: MDir,
    ids: u32,
    /// Pairs so far. More than the volume has room for: the thread is a loop.
    pairs: u32,
    /// The open file to look at next, after all pairs.
    slot: usize,
    chains: [Chain; 2],
}

pub(crate) struct Search<L> {
    /// One bit for each block from `start` on, `size` of them: it is in use, or has been handed out.
    map: L,
    start: u32,
    size: u32,
    /// Blocks before this one have been given to the allocator (`Lookahead`), or are in use.
    at: u32,
    /// Free blocks from `at` on, which the allocator does not have yet, and how many there were at the end of the search.
    left: u32,
    found: u32,
    /// Blocks that the windows before this one covered, and whether there was a free one: too few to stay there.
    covered: u32,
    some: bool,
    /// Some of the blocks in use belong to open files only: they can come free without a change of a directory.
    held: bool,
    /// The first blocks handed out since the last checkpoint, and how many there were. No walk can see that they are in use.
    taken: [u32; TAKEN],
    count: usize,
    /// The map is from before the last checkpoint: what it calls used may be free by now.
    before: bool,
    stage: Stage,
    /// `Fs::changes` and `Counting::taken` when the walk began, or when it was through; `changes` one less after a walk inside
    /// an operation.
    stamp: (u32, u32),
    walk: Walk,
}

const START: Walk = Walk { dir: MDir::thread_start(), ids: 0, pairs: 0, slot: 0, chains: [Chain::NONE; 2] };

impl<L: Buffer> Search<L> {
    pub fn new() -> Self {
        Self {
            map: L::filled(0),
            start: 0,
            size: 0,
            at: 0,
            left: 0,
            found: 0,
            covered: 0,
            some: false,
            held: false,
            taken: [0; TAKEN],
            count: 0,
            before: false,
            stage: Stage::None,
            stamp: (0, 0),
            walk: START,
        }
    }

    /// `new`, written at `p`, as `Cache::init_at` does it.
    ///
    /// # Safety
    /// `p` is valid for writes of `Self` and aligned; nothing refers into it.
    #[allow(unsafe_code)]
    pub unsafe fn init_at(p: *mut Self) {
        use core::ptr::addr_of_mut;
        // SAFETY: the caller's contract; every field is written exactly once, none is read before.
        unsafe {
            addr_of_mut!((*p).map).write(L::filled(0));
            addr_of_mut!((*p).start).write(0);
            addr_of_mut!((*p).size).write(0);
            addr_of_mut!((*p).at).write(0);
            addr_of_mut!((*p).left).write(0);
            addr_of_mut!((*p).found).write(0);
            addr_of_mut!((*p).covered).write(0);
            addr_of_mut!((*p).some).write(false);
            addr_of_mut!((*p).held).write(false);
            addr_of_mut!((*p).taken).write([0; TAKEN]);
            addr_of_mut!((*p).count).write(0);
            addr_of_mut!((*p).before).write(false);
            addr_of_mut!((*p).stage).write(Stage::None);
            addr_of_mut!((*p).stamp).write((0, 0));
            addr_of_mut!((*p).walk).write(START);
        }
    }

    pub fn forget(&mut self) {
        self.stage = Stage::None;
    }

    /// Everything that was handed out has an owner now, or is given up.
    pub fn checkpoint(&mut self) {
        (self.count, self.before) = (0, true);
    }

    pub fn took(&mut self, block: u32) {
        if let Some(place) = self.taken.get_mut(self.count) { *place = block; }
        self.count = self.count.saturating_add(1);
    }

    /// `block` was handed out since the checkpoint, and may be again.
    pub fn gave_back(&mut self, block: u32) {
        let known = self.count.min(TAKEN);
        if let Some(i) = self.taken.iter().take(known).position(|b| *b == block) {
            self.taken.copy_within(i + 1..known, i);
            self.count -= 1;
        }
    }

    fn mark(&mut self, block: u32, count: u32) -> Result<()> {
        crate::fs::marker(&mut self.map, self.start, self.size, count)(block)
    }

    /// The 32 blocks from `at` on. Behind the window everything is in use.
    fn word(&self, at: u32) -> u32 {
        let mut bytes = [0xff; 8];
        for (b, m) in bytes.iter_mut().zip(self.map.as_ref().iter().skip((at / 8) as usize)) { *b = *m; }
        let word = (u64::from_le_bytes(bytes) >> (at % 8)) as u32;
        let inside = self.size.saturating_sub(at);
        if inside < 32 { word | u32::MAX << inside } else { word }
    }

    /// The first block from `at` on that is free (or in use, for `used`), or the end of the window.
    fn next(&self, mut at: u32, used: bool) -> u32 {
        while at < self.size {
            let word = if used { self.word(at) } else { !self.word(at) };
            if word != 0 { return (at + word.trailing_zeros()).min(self.size); }
            at += 32;
        }
        self.size
    }

    fn count_free(&self) -> u32 {
        (0..self.size).step_by(32).map(|at| self.word(at).count_zeros()).sum()
    }
}

/// Compile-time guard for `Search::init_at`: every field named, so a new one breaks the build until it is initialised.
#[allow(dead_code)]
fn init_at_names_every_field<L>(s: Search<L>) {
    let Search { map: _, start: _, size: _, at: _, left: _, found: _, covered: _, some: _, held: _, taken: _, count: _, before: _, stage: _,
        stamp: _, walk: _ } = s;
}

impl crate::fs::Lookahead {
    /// Free blocks in a window that came from the map: a run of them, or 32 blocks at most and a bit for each in use.
    fn free(&self) -> u32 {
        if self.size > 32 { return self.size; }
        (!u64::from(self.next) & ((1 << self.size) - 1)).count_ones()
    }
}

impl<S: Storage, const N: usize> Fs<'_, S, N> {
    fn stamp(&self) -> (u32, u32) {
        (self.changes, self.counting.taken)
    }

    pub fn free_map(&self) -> FreeMap {
        // Nothing to wait for: the next change recovers before it takes a block, and a map from before the error still holds.
        if self.interrupted() { return FreeMap::Known; }
        let s = &self.search;
        let left = s.left + self.la.free();
        match s.stage {
            Stage::None => FreeMap::Missing,
            Stage::Walking(why) => why,
            Stage::Ready if left < LOW.min(s.found.div_ceil(2)) => FreeMap::Missing,
            Stage::Ready if left == 0 && s.stamp.0 != self.changes => FreeMap::Stale,
            Stage::Ready => FreeMap::Known,
        }
    }

    fn begin_search(&mut self, size: u32, covered: u32, why: FreeMap) {
        self.normalize_alloc_start();
        let (stamp, start) = (self.stamp(), self.la.start);
        let s = &mut self.search;
        s.map.as_mut().fill(0);
        (s.start, s.size, s.at, s.covered) = (start, size, 0, covered);
        s.held &= covered != 0;
        s.some &= covered != 0;
        (s.stage, s.stamp, s.walk) = (Stage::Walking(why), stamp, START);
    }

    /// Goes on with the search until `reads` reads are done or it is through (true). The unit it is in is finished first:
    /// an entry, a link of a file or a directory pair, about 16 reads at most.
    pub fn search_step(&mut self, reads: u32) -> Result<bool> {
        let why = self.free_map();
        if self.interrupted() || self.search.stage == Stage::Ready && why == FreeMap::Known { return Ok(true); }
        let whole = Self::LOOKAHEAD_BITS.min(self.dev.block_count);
        if !self.search_goes_on() { self.begin_search(whole, 0, why); }
        let from = self.dev.reads;
        while !self.search_unit(None).inspect_err(|_| self.search.forget())? {
            if self.dev.reads.wrapping_sub(from) >= reads { return Ok(false); }
        }
        // Hardly a free block in the window: on with the next one. After all of them any free block will do.
        let count = self.dev.block_count;
        let s = &mut self.search;
        let covered = s.covered.saturating_add(s.size);
        s.some |= s.left > 0;
        if if covered < count { s.left < LOW } else { s.left == 0 && s.some } {
            self.la.start = advance(s.start, s.size, count);
            // For the same reason: whoever waited for this part waits for the next one too.
            self.begin_search(whole, covered, why);
            return Ok(false);
        }
        Ok(true)
    }

    /// How many blocks the last searches found all in use, if nothing has changed since; 0 when there was a free one.
    fn none_free(&self) -> u32 {
        let s = &self.search;
        let same = s.stage == Stage::Ready && s.found == 0 && !s.some && s.stamp == self.stamp();
        if same { s.covered.saturating_add(s.size) } else { 0 }
    }

    fn search_goes_on(&self) -> bool {
        matches!(self.search.stage, Stage::Walking(_)) && self.search.stamp == self.stamp()
    }

    /// The allocator has nothing left: the next part of the map, or all of a search now.
    pub fn refill_from_search(&mut self, survivor: Option<&Survivors<'_>>) -> Result<()> {
        if self.take_free() { return Ok(()); }
        if self.map_is_old() { self.la.ckpoint = self.dev.block_count; }
        if self.la.ckpoint == 0 { return Ok(()); }
        if !self.search_goes_on() {
            let covered = self.none_free();
            if covered >= self.dev.block_count && !self.search.held {
                // Known without another look: every block is in use by a directory, and none has changed.
                self.la.ckpoint = 0;
                return Ok(());
            }
            self.begin_search(Self::LOOKAHEAD_BITS.min(self.la.ckpoint), covered, FreeMap::Missing);
            self.mark_taken()?;
        }
        loop {
            match self.search_unit(survivor) {
                Ok(false) => {}
                Ok(true) => break,
                Err(e) => {
                    self.alloc_drop();
                    return Err(e);
                }
            }
        }
        // It may have looked while a commit was under way that gives blocks back: that change is after the search.
        if !self.search.before { self.search.stamp.0 = self.changes.wrapping_sub(1); }
        self.take_free();
        Ok(())
    }

    /// What the map calls used may be free by now, and this operation went past it: all of the volume is to be looked at once
    /// more. Not when too many blocks were taken to mark them (`mark_taken`): the checkpoint alone keeps the search from
    /// them then, and "no space" may come too early.
    pub fn map_is_old(&self) -> bool {
        let s = &self.search;
        s.before && s.count <= TAKEN && s.stage == Stage::Ready && (s.held || s.stamp.0 != self.changes)
    }

    /// The walk that begins inside an operation: the blocks that the operation has taken are in use.
    fn mark_taken(&mut self) -> Result<()> {
        self.search.before = false;
        let taken = self.search.taken;
        for block in taken.into_iter().take(self.search.count) { self.mark_used(block)?; }
        Ok(())
    }

    /// The next free blocks of the map become the allocator's window: a run of them, or the 32 that begin with one.
    /// False: the map has none.
    fn take_free(&mut self) -> bool {
        let count = self.dev.block_count;
        let s = &mut self.search;
        if s.stage != Stage::Ready { return false; }
        // The window went on where the map did not (a resize, a format): it is not the map's any more.
        if advance(s.start, s.at, count) != self.la.start {
            s.forget();
            return false;
        }
        let first = s.next(s.at, false);
        let skip = (first - s.at).min(self.la.ckpoint);
        self.la.start = advance(self.la.start, skip, count);
        self.la.ckpoint -= skip;
        s.at += skip;
        if first == s.size || self.la.ckpoint == 0 { return false; }
        let run = s.next(first, true) - first;
        let (size, next) = if run >= 32 { (run, 0) } else { (32.min(s.size - first), s.word(first)) };
        self.la.size = size.min(self.la.ckpoint);
        self.la.next = next;
        s.at += self.la.size;
        s.left = s.left.saturating_sub(self.la.free());
        self.release_bitmap();
        true
    }

    /// One unit of the walk: a link of a file, an entry, a pair or an open file. True: that was all, and the map is ready.
    fn search_unit(&mut self, survivor: Option<&Survivors<'_>>) -> Result<bool> {
        let mut w = self.search.walk;
        if let Some(chain) = w.chains.iter_mut().find(|c| c.left > 0) {
            *chain = self.mark_link(*chain)?;
        } else if w.ids > 0 {
            w.ids -= 1;
            w.chains[0] = self.mark_entry(&mut w.dir, w.ids)?;
        } else if !pair_null(w.dir.tail) {
            w.pairs += 1;
            if w.pairs > self.dev.block_count { return Err(Error::Corrupt); }
            for block in w.dir.tail { self.mark_used(block)?; }
            self.fetch_tail_with(&mut w.dir, true, survivor)?;
            w.ids = u32::from(w.dir.count);
        } else if w.slot < N {
            w.chains = self.mark_open(w.slot)?;
            w.slot += 1;
        } else {
            let stamp = self.stamp();
            let s = &mut self.search;
            s.left = s.count_free();
            (s.found, s.stage, s.stamp) = (s.left, Stage::Ready, stamp);
            // What the allocator still had is free in the map too, and comes from there now.
            self.la.size = 0;
            return Ok(true);
        }
        self.search.walk = w;
        Ok(false)
    }

    fn mark_used(&mut self, block: u32) -> Result<()> {
        self.search.mark(block, self.dev.block_count)
    }

    /// Marks the head of `chain` and reads where the next one is: what is left of the chain. The only read of the walk that
    /// is not for a directory.
    fn mark_link(&mut self, chain: Chain) -> Result<Chain> {
        self.mark_used(chain.head)?;
        let idx = chain.left - 1;
        if idx == 0 { return Ok(Chain::NONE); }
        // Positive even indices also carry a link two blocks back.
        let two = idx % 2 == 0;
        let mut links = [0; 8];
        let len = if two { 8 } else { 4 };
        self.read(len, chain.head, 0, crate::bd::head_mut(&mut links, len as usize))?;
        let [before, before_that] = crate::tag::pair_from(&links);
        if !two { return Ok(Chain { head: before, left: idx }); }
        self.mark_used(before)?;
        Ok(Chain { head: before_that, left: idx - 1 })
    }

    /// The blocks of entry `id` of `dir`, as `BlockView::inventory` finds them: a directory's now, a file's to come.
    fn mark_entry(&mut self, dir: &mut MDir, id: u32) -> Result<Chain> {
        if Self::CAN_HOLD_FULL_RUN { self.trim_structure_log(&mut dir.cursor, id)?; }
        let mut words = [0; 2];
        match self.entry_structure(dir, id, &mut words) {
            Ok(StructureKind::Ctz) => return Ok(Chain::of::<S>(words[0], words[1])),
            Ok(StructureKind::Directory) => for block in words { self.mark_used(block)?; },
            Ok(_) | Err(Error::NoEntry) => {}
            Err(e) => return Err(e),
        }
        Ok(Chain::NONE)
    }

    /// The blocks that only open file `slot` holds, as `BlockView::visit_open_files` finds them.
    fn mark_open(&mut self, slot: usize) -> Result<[Chain; 2]> {
        let s = self.slots[bounded_index(slot, N)];
        let mut chains = [Chain::NONE; 2];
        if !s.is_file() { return Ok(chains); }
        let pinned = s.pending_parent() || s.pins_inline::<S>();
        if s.pending_parent() { self.mark_used(s.pair[0])?; }
        if s.pins_inline::<S>() {
            self.mark_used(s.head)?;
        } else if s.head != INLINE
            && (s.flags & (F_PENDING_PARENT | F_DIRTY | F_DUSTY) != 0 || pair_null(s.pair)) {
            chains[0] = Chain::of::<S>(s.head, s.size);
        }
        if s.flags & F_WRITING != 0 {
            self.mark_used(s.block)?;
            chains[1] = Chain::of::<S>(s.whead, s.write_size_or_dir_pos);
        }
        self.search.held |= pinned || s.flags & F_WRITING != 0 || chains[0].left != 0;
        Ok(chains)
    }
}

#[cfg(test)]
mod tests;
