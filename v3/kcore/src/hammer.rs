//! The PSRAM hammer's pattern and verify (#701 A, the gfx-bench integrity pass under a PSRAM-heavy core 1).
//!
//! A round writes a block of words, then reads every word back and compares it with what the round left there. The
//! block is many times the 256 KB L2, so the read-back of its start comes from the chip, through the line fills and
//! dirty evictions the L2 line size (64 or 128 B) shapes.
//!
//! - **Pattern:** word `i` of round `r` is `i * K ^ seed(r)`. `K` is odd, so `i -> i * K` is a bijection of u32: no
//!   two words of a block (up to 16 GB) share a value, so a line landing at another address (a swapped half line, a
//!   256 KB alias) reads as wrong; and `seed` is a bijection of the round, so every word changes from one full round
//!   to the next and a stale word (an old line written back over a new one, a fill that missed) is caught.
//! - **Partial rounds:** rounds `4n + 1` write every third word and `4n + 3` the first 64 B of every 128 B; the other
//!   words must still hold the full round before. A partial store makes the cache fill the rest of the line from the
//!   chip and merge, the case a wrong line size or a lost half line breaks.
use core::ops::Range;

/// Odd: `i * K` is a bijection of u32 (2^32 / phi, Knuth's multiplicative hash).
pub const K: u32 = 0x9E37_79B1;
/// Odd as well, for the round's seed (murmur3's second constant).
const S: u32 = 0x85EB_CA6B;
/// Words per 128 B line.
const LINE_WORDS: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Every word.
    Full,
    /// Every third word (never aligned with a line, so most lines get a partial store).
    Third,
    /// The first 64 B of every 128 B: half lines at 128 B, whole lines at 64 B.
    HalfLine,
}

pub const fn kind(round: u32) -> Kind {
    match round % 4 {
        1 => Kind::Third,
        3 => Kind::HalfLine,
        _ => Kind::Full,
    }
}

pub const fn seed(round: u32) -> u32 {
    round.wrapping_add(1).wrapping_mul(S)
}

#[inline(always)]
pub const fn word(seed: u32, i: usize) -> u32 {
    (i as u32).wrapping_mul(K) ^ seed
}

#[inline(always)]
pub const fn writes(kind: Kind, i: usize) -> bool {
    match kind {
        Kind::Full => true,
        Kind::Third => i.is_multiple_of(3),
        Kind::HalfLine => i % LINE_WORDS < LINE_WORDS / 2,
    }
}

/// What word `i` holds after `round`: its own value where the round wrote, else the full round before's (a partial
/// round is always odd, so `round - 1` is a full one).
#[inline(always)]
pub const fn expect(round: u32, i: usize) -> u32 {
    if writes(kind(round), i) {
        word(seed(round), i)
    } else {
        word(seed(round.wrapping_sub(1)), i)
    }
}

/// Round `round`'s stores to the words in `range` (`store(i, value)`).
#[inline(always)]
pub fn fill(round: u32, range: Range<usize>, mut store: impl FnMut(usize, u32)) {
    let (k, s) = (kind(round), seed(round));
    for i in range {
        if writes(k, i) {
            store(i, word(s, i));
        }
    }
}

/// The first wrong word: its index, the value the round left there and the value read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bad {
    pub index: usize,
    pub want: u32,
    pub got: u32,
}

/// Mismatches since the start (saturating) and the first one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Tally {
    pub errors: u32,
    pub first: Option<Bad>,
}

/// Read the words in `range` back (`load(i)`) after round `round` and count each one that is not what it left.
#[inline(always)]
pub fn check(round: u32, range: Range<usize>, mut load: impl FnMut(usize) -> u32, t: &mut Tally) {
    for i in range {
        let (want, got) = (expect(round, i), load(i));
        if want != got {
            t.errors = t.errors.saturating_add(1);
            t.first.get_or_insert(Bad { index: i, want, got });
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use proptest::prelude::*;
    use std::vec;
    use std::vec::Vec;

    /// 1 MB of words: four times the L2, enough for the 256 KB alias case.
    const WORDS: usize = 1 << 18;

    /// Run rounds 0..=last over `mem` with `fault` applied after the last round's stores; the tally of its check.
    fn run(last: u32, fault: impl Fn(&mut Vec<u32>)) -> Tally {
        let mut mem = vec![0u32; WORDS];
        let mut t = Tally::default();
        for r in 0..=last {
            fill(r, 0..WORDS, |i, v| mem[i] = v);
            if r == last {
                fault(&mut mem);
            }
            check(r, 0..WORDS, |i| mem[i], &mut t);
        }
        t
    }

    #[test]
    fn clean_rounds_of_every_kind_verify() {
        assert_eq!(run(8, |_| {}), Tally::default());
    }

    #[test]
    fn a_bit_flip_is_caught_with_its_index_and_values() {
        for last in 0..4 {
            let t = run(last, |m| m[12345] ^= 1 << 8);
            let want = expect(last, 12345);
            assert_eq!(t, Tally { errors: 1, first: Some(Bad { index: 12345, want, got: want ^ 1 << 8 }) }, "{last}");
        }
    }

    #[test]
    fn a_stale_word_from_the_round_before_is_caught_in_every_word_a_round_writes() {
        // A store lost (a fill that missed it, an old line written back over it): the previous round's value stays.
        for last in 1..8 {
            for i in (0..64).chain([WORDS - 1]) {
                if !writes(kind(last), i) {
                    continue;
                }
                let t = run(last, |m| m[i] = expect(last - 1, i));
                assert_eq!(t.errors, 1, "round {last} word {i}");
                assert_eq!(t.first.unwrap().index, i);
            }
        }
    }

    #[test]
    fn swapped_64b_halves_of_a_128b_line_are_caught() {
        for last in 0..4 {
            let t = run(last, |m| {
                let (a, b) = m[64..96].split_at_mut(16);
                a.swap_with_slice(b);
            });
            assert_eq!(t.errors, 32, "round {last}");
            assert_eq!(t.first.unwrap().index, 64);
        }
    }

    #[test]
    fn a_line_aliased_256k_away_is_caught() {
        // Line 0's 128 B landing on the line 256 KB further (an L2-sized alias).
        let t = run(0, |m| {
            let src: Vec<u32> = m[0..32].to_vec();
            m[65536..65536 + 32].copy_from_slice(&src);
        });
        assert_eq!(t.errors, 32);
        assert_eq!(t.first.unwrap().index, 65536);
    }

    #[test]
    fn a_full_round_changes_every_word_and_a_partial_round_only_its_own() {
        for r in 1..8u32 {
            for i in 0..4096 {
                let changed = expect(r, i) != expect(r - 1, i);
                assert_eq!(changed, writes(kind(r), i) || kind(r - 1) != Kind::Full, "round {r} word {i}");
            }
        }
    }

    #[test]
    fn the_partial_kinds_store_part_of_every_128b_line() {
        for k in [Kind::Third, Kind::HalfLine] {
            for line in 0..64 {
                let n = (line * LINE_WORDS..(line + 1) * LINE_WORDS).filter(|&i| writes(k, i)).count();
                assert!(n > 0 && n < LINE_WORDS, "{k:?} line {line}: {n}");
            }
        }
        assert_eq!(
            (0..LINE_WORDS).filter(|&i| writes(Kind::HalfLine, i)).collect::<Vec<_>>(),
            (0..16).collect::<Vec<_>>()
        );
    }

    #[test]
    fn errors_saturate_and_keep_the_first() {
        let mut t = Tally { errors: u32::MAX - 1, first: None };
        check(0, 7..10, |_| 0xDEAD_BEEF, &mut t);
        assert_eq!(t.errors, u32::MAX);
        assert_eq!(t.first.unwrap().index, 7);
    }

    proptest! {
        #[test]
        fn no_two_words_of_a_round_match(r in 0u32..1000, i in 0usize..(1 << 24), d in 1usize..(1 << 24)) {
            prop_assert_ne!(word(seed(r), i), word(seed(r), i + d));
        }
        #[test]
        fn consecutive_seeds_differ(r in any::<u32>()) {
            prop_assert_ne!(seed(r), seed(r.wrapping_add(1)));
        }
    }
}
