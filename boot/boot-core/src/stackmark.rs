//! Stack high-water marking for the boot stages' verbose builds (#784). The stage paints the unused part of its stack
//! with `PATTERN` at entry; before the hand-off (and on the trap path) it counts the untouched words from the bottom.
//! The deepest the stack ever got is then `total - untouched`, ROM calls included, which no static bound can say.
//! This module is the arithmetic and the report line; the volatile memory walk is in each chip crate.

use crate::console::Console;

/// The paint: an odd value no pointer, return address or small integer produces by accident.
pub const PATTERN: u32 = 0x5AFE_57AC;
/// Bytes below the entry `sp` left unpainted: the painting function's own frame lives there.
pub const GAP: usize = 1024;

/// How many words from the bottom of the stack still hold `PATTERN`.
pub fn untouched<I: IntoIterator<Item = u32>>(words: I) -> usize {
    words.into_iter().take_while(|&w| w == PATTERN).count()
}

/// The report line: `stack: used <n> of <total> B, untouched <m> B`. `used` counts from the top, so the unpainted
/// `GAP` below the entry sp is included in it (a lower bound of the deepest point, never above it).
pub fn report<C: Console>(con: &mut C, total: usize, untouched_words: usize) {
    let untouched = untouched_words * 4;
    con.puts("stack: used ");
    con.dec(total.saturating_sub(untouched) as u32);
    con.puts(" of ");
    con.dec(total as u32);
    con.puts(" B, untouched ");
    con.dec(untouched as u32);
    con.line(" B");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;
    use std::vec::Vec;

    struct Buf(String);
    impl Console for Buf {
        fn put(&mut self, b: u8) {
            self.0.push(b as char);
        }
    }

    #[test]
    fn counts_the_pattern_from_the_bottom_and_stops_at_the_first_other_word() {
        assert_eq!(untouched(Vec::<u32>::new()), 0);
        assert_eq!(untouched([PATTERN; 8]), 8);
        assert_eq!(untouched([PATTERN, PATTERN, 0, PATTERN, PATTERN]), 2);
        assert_eq!(untouched([0, PATTERN]), 0);
        // a pattern word above the first dirty one is not counted: the stack grows down into the paint from above
        let mut v = std::vec![PATTERN; 100];
        v[60] = 1;
        assert_eq!(untouched(v), 60);
    }

    #[test]
    fn the_report_line_says_used_total_and_untouched() {
        let mut b = Buf(String::new());
        report(&mut b, 24576, 4096);
        assert_eq!(b.0, "stack: used 8192 of 24576 B, untouched 16384 B\n");
        let mut b = Buf(String::new());
        report(&mut b, 8192, 0);
        assert_eq!(b.0, "stack: used 8192 of 8192 B, untouched 0 B\n");
    }
}
