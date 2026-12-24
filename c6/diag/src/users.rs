//! How much of one heap each of two users holds, and the most each ever held (#873): the Wi-Fi driver and the Bluetooth
//! controller share the C6's heap, and its size follows from both peaks. The caller says whose a block is when it is taken;
//! a bit per possible block start keeps that until it is given back, by whichever thread does so.
//!
//! Atomics only: blocks are taken and given back in threads and in the radio's interrupt.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Two blocks never start within the same 8 bytes: the allocator's smallest block is no smaller.
pub const GRAIN: usize = 8;

/// The words [`Users`] needs for a heap of `bytes`.
pub const fn words(bytes: usize) -> usize {
    bytes.div_ceil(GRAIN * 32)
}

/// What one user holds, and the most it held.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Use {
    pub now: u32,
    pub peak: u32,
}

struct Count {
    now: AtomicU32,
    peak: AtomicU32,
}

impl Count {
    const fn new() -> Count {
        Count { now: AtomicU32::new(0), peak: AtomicU32::new(0) }
    }
}

/// `WORDS` is [`words`] of the heap's size.
pub struct Users<const WORDS: usize> {
    /// Set: the block that starts here is the second user's.
    second: [AtomicU32; WORDS],
    first_use: Count,
    second_use: Count,
}

impl<const WORDS: usize> Users<WORDS> {
    pub const fn new() -> Self {
        Users { second: [const { AtomicU32::new(0) }; WORDS], first_use: Count::new(), second_use: Count::new() }
    }

    fn count(&self, second: bool) -> &Count {
        if second { &self.second_use } else { &self.first_use }
    }

    /// The mark of the block at `at` bytes into the heap; none outside it.
    fn mark(&self, at: usize) -> Option<(&AtomicU32, u32)> {
        Some((self.second.get(at / GRAIN / 32)?, 1 << (at / GRAIN % 32)))
    }

    /// A block of `size` bytes at `at` was taken.
    pub fn took(&self, at: usize, size: usize, by_second: bool) {
        let Some((word, bit)) = self.mark(at) else { return };
        if by_second {
            word.fetch_or(bit, Relaxed);
        } else {
            word.fetch_and(!bit, Relaxed);
        }
        let c = self.count(by_second);
        let now = c.now.fetch_add(size as u32, Relaxed).wrapping_add(size as u32);
        c.peak.fetch_max(now, Relaxed);
    }

    /// The block of `size` bytes at `at` is about to be given back.
    pub fn gave(&self, at: usize, size: usize) {
        let Some((word, bit)) = self.mark(at) else { return };
        self.count(word.load(Relaxed) & bit != 0).now.fetch_sub(size as u32, Relaxed);
    }

    pub fn get(&self, second: bool) -> Use {
        let c = self.count(second);
        Use { now: c.now.load(Relaxed), peak: c.peak.load(Relaxed) }
    }
}

impl<const WORDS: usize> Default for Users<WORDS> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_user_has_its_own_use_and_peak() {
        let u = Users::<{ words(4096) }>::new();
        u.took(0, 100, false);
        u.took(104, 200, true);
        u.took(304, 50, true);
        assert_eq!(u.get(false), Use { now: 100, peak: 100 });
        assert_eq!(u.get(true), Use { now: 250, peak: 250 });
        u.gave(104, 200);
        u.took(360, 60, true);
        assert_eq!(u.get(true), Use { now: 110, peak: 250 });
        assert_eq!(u.get(false), Use { now: 100, peak: 100 });
    }

    #[test]
    fn a_place_belongs_to_whoever_took_it_last() {
        let u = Users::<{ words(4096) }>::new();
        u.took(8, 16, true);
        u.gave(8, 16);
        u.took(8, 16, false);
        u.gave(8, 16);
        assert_eq!((u.get(false).now, u.get(true).now), (0, 0));
        assert_eq!((u.get(false).peak, u.get(true).peak), (16, 16));
    }

    #[test]
    fn neighbours_and_the_ends_of_the_heap_do_not_mix() {
        const SIZE: usize = 200 * 1024;
        let u = Users::<{ words(SIZE) }>::new();
        for i in 0..SIZE / GRAIN {
            u.took(i * GRAIN, 8, i % 3 == 0);
        }
        let of_second = (SIZE / GRAIN).div_ceil(3) as u32 * 8;
        assert_eq!(u.get(true).now, of_second);
        assert_eq!(u.get(false).now, SIZE as u32 - of_second);
        for i in 0..SIZE / GRAIN {
            u.gave(i * GRAIN, 8);
        }
        assert_eq!((u.get(false).now, u.get(true).now), (0, 0));
        // an address of another heap (or none at all) counts for nobody
        u.took(SIZE, 8, true);
        u.took(usize::MAX, 8, false);
        u.gave(SIZE, 8);
        assert_eq!((u.get(false).now, u.get(true).now), (0, 0));
    }
}
