//! LOCAL ADDITION (Lichen #981, see PROVENANCE.md): the blocks in use, counted one directory pair at a time.
//!
//! `fs_size` visits every block, so it reads a pointer in each block of each file. Their number follows from the file's
//! size, so this count reads the directories only, and each pair's log once, from its end to its start.

use crate::dir::{MDir, StructureKind};
use crate::file::{OpenEntry, F_ATTRS_FRESH, F_DIRTY, F_DUSTY, F_PENDING_PARENT, F_WRITING};
use crate::fs::Fs;
use crate::tag::{pair_eq, pair_from, pair_null, CREATE, CTZSTRUCT, INLINE, NULL, SPLICE, STRUCT};
use crate::{Error, Result, Storage};

/// The volume's side of a count.
#[derive(Clone, Copy)]
pub struct Counting {
    /// Blocks handed out so far, wrapping.
    pub taken: u32,
    /// The pair to count next. It is kept here, as the pairs of open handles are, because a commit may take a pair out of
    /// the thread or put another in its place.
    pub next: [u32; 2],
    /// Pairs counted. More than the volume has room for: the thread is a loop.
    pub pairs: u32,
}

impl Counting {
    pub const NONE: Self = Self { taken: 0, next: [NULL; 2], pairs: 0 };

    /// The pair `from` left the thread, and `to` is where it goes on.
    pub fn follow(&mut self, from: [u32; 2], to: [u32; 2]) {
        if !pair_null(self.next) && pair_eq(&self.next, &from) { self.next = to; }
    }
}

/// Entry ids are ten bits.
const WORDS: usize = 1024 / 32;

/// The entries of a pair whose structure is known already, by the ids they had at one place of the log. Ids move when an
/// entry is made or removed, so the marks move with them while the walk goes back in time.
struct Known([u32; WORDS]);

impl Known {
    fn has(&self, id: u32) -> bool {
        self.0.get(id as usize / 32).is_some_and(|w| w & (1 << (id % 32)) != 0)
    }

    fn set(&mut self, id: u32) {
        if let Some(w) = self.0.get_mut(id as usize / 32) {
            *w |= 1 << (id % 32);
        }
    }

    /// Before entry `id` was made: it goes, and the ids behind it come down by one.
    fn unmake(&mut self, id: u32) {
        let at = id as usize / 32;
        let mut carry = 0;
        for w in self.0.iter_mut().skip(at + 1).rev() {
            (*w, carry) = (*w >> 1 | carry << 31, *w & 1);
        }
        if let Some(w) = self.0.get_mut(at) {
            let below = (1 << (id % 32)) - 1;
            *w = *w & below | (*w >> 1 | carry << 31) & !below;
        }
    }

    /// Before entry `id` was removed: it is there again, known because nobody asks for it, and the ids from it on go up.
    fn unremove(&mut self, id: u32) {
        let at = id as usize / 32;
        let mut carry = 0;
        if let Some(w) = self.0.get_mut(at) {
            let below = (1 << (id % 32)) - 1;
            carry = *w >> 31;
            *w = *w & below | (*w & !below) << 1;
        }
        for w in self.0.iter_mut().skip(at + 1) {
            (*w, carry) = (*w << 1 | carry, *w >> 31);
        }
        self.set(id);
    }
}

/// Blocks in the chain of a file of `size` bytes.
pub(crate) fn chain<S: Storage>(size: u32) -> u32 {
    if size == 0 { 0 } else { crate::ctz::index::<S>(&mut (size - 1)) + 1 }
}

impl<S: Storage, const N: usize> Fs<'_, S, N> {
    /// Count the blocks of the pair `counting.next` into `used`, and go to the pair behind it.
    /// The caller starts at `[0, 1]` and ends at the null pair.
    #[inline(never)]
    pub fn count_pair(&mut self, used: &mut u32) -> Result<()> {
        let mut dir = MDir::thread_start();
        dir.tail = self.counting.next;
        self.fetch_tail(&mut dir, false)?;
        let files = self.count_files(&dir)?;
        *used = used.saturating_add(2).saturating_add(files);
        // Not `used`: a file that moves between two steps can count twice.
        self.counting.pairs += 1;
        if self.counting.pairs > self.dev.block_count { return Err(Error::Corrupt); }
        self.counting.next = dir.tail;
        Ok(())
    }

    /// Blocks of the files in `dir`: the newest structure of each entry, in one walk back through the log.
    fn count_files(&mut self, dir: &MDir) -> Result<u32> {
        let mut known = Known([0; WORDS]);
        // A pending move hides its source entry, as in `locate`.
        if self.gdisk.has_move_here(dir.pair) { known.set(self.gdisk.tag.id()); }
        let (mut off, mut tag) = (dir.off, dir.etag);
        let mut used = 0u32;
        loop {
            let bytes = tag.disk_size();
            if off < 4 + bytes { return Ok(used); }
            off -= bytes;
            // The walk goes down, so the value is read before the word in front of it.
            if tag.type1() == SPLICE {
                if tag.type3() == CREATE { known.unmake(tag.id()) } else { known.unremove(tag.id()) }
            } else if tag.type1() == STRUCT && !known.has(tag.id()) {
                known.set(tag.id());
                if tag.type3() == CTZSTRUCT && tag.size() == 8 {
                    let mut value = [0; 8];
                    self.read(8, dir.pair[0], off + 4, &mut value)?;
                    used = used.saturating_add(chain::<S>(pair_from(&value)[1]));
                }
            }
            tag = self.previous_tag(dir.pair[0], off, tag)?;
        }
    }

    /// Blocks of the file that an open with `TRUNC` found; no read for one that it made.
    #[inline(never)]
    pub fn emptied_by(&mut self, entry: &OpenEntry) -> u32 {
        let mut words = [0; 2];
        if entry.state & F_ATTRS_FRESH == 0
            && matches!(self.entry_structure(&entry.dir, u32::from(entry.id), &mut words), Ok(StructureKind::Ctz)) {
            return chain::<S>(words[1]);
        }
        0
    }

    /// Blocks that only the open files hold, for what `visit_open_files` visits.
    pub fn count_open_files(&self) -> u32 {
        let mut used = 0u32;
        for s in self.slots.iter().filter(|s| s.is_file()) {
            if s.pins_inline::<S>() {
                used += 1;
            } else if s.head != INLINE
                && (s.flags & (F_PENDING_PARENT | F_DIRTY | F_DUSTY) != 0 || pair_null(s.pair)) {
                used = used.saturating_add(chain::<S>(s.size));
            }
            if s.flags & F_WRITING != 0 {
                used = used.saturating_add(chain::<S>(s.write_size_or_dir_pos)).saturating_add(1);
            }
        }
        used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against a plain list: the marks after any mix of steps back.
    #[test]
    fn the_marks_move_as_a_list_would() {
        let mut x = 0x2545_F491u32;
        let mut next = |n: u32| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x % n
        };
        let (mut known, mut list) = (Known([0; WORDS]), std::vec![false; 1024]);
        for _ in 0..20_000 {
            let id = next(1023);
            match next(3) {
                0 => {
                    known.set(id);
                    list[id as usize] = true;
                }
                1 => {
                    known.unmake(id);
                    list.remove(id as usize);
                    list.push(false);
                }
                _ => {
                    known.unremove(id);
                    list.insert(id as usize, true);
                    list.pop();
                }
            }
            let at = next(1024);
            assert_eq!(known.has(at), list[at as usize]);
        }
        assert!((0..1024).all(|i| known.has(i) == list[i as usize]));
    }
}
