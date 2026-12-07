//! A/B comparison of a setting against the same image with it off (#648 P3b): N alternating runs, then median and spread per arm and
//! a verdict. The runs happen in one boot, so temperature and the state of the chip are shared by both arms.
use crate::stats::{summarize, Summary};

/// Most runs per arm; the samples live on the probe's stack (no allocator, little NOLOAD RAM).
pub const MAX_RUNS: usize = 11;
pub const MIN_RUNS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Better {
    Higher,
    Lower,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The ranges of the two arms overlap: no difference the repeats can tell from noise.
    Noise,
    /// B is better and its range does not touch A's.
    Win,
    /// B is worse and its range does not touch A's: a regression.
    Loss,
}
impl Verdict {
    pub const fn code(self) -> u64 {
        match self {
            Verdict::Noise => 0,
            Verdict::Win => 1,
            Verdict::Loss => 2,
        }
    }
}

/// Which arm run `round` (0-based) does first: A, B, then B, A, so a slow drift (temperature) does not favour one arm.
pub const fn b_first(round: usize) -> bool {
    round % 2 == 1
}

#[derive(Clone, Copy)]
pub struct Samples {
    a: [u32; MAX_RUNS],
    b: [u32; MAX_RUNS],
    na: usize,
    nb: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compare {
    pub a: Summary,
    pub b: Summary,
    /// Median of B against median of A in hundredths of a percent (1234 = +12.34 %); 0 when A's median is 0.
    pub delta_pct_x100: i64,
    pub verdict: Verdict,
    pub runs: usize,
}

impl Samples {
    pub const fn new() -> Samples {
        Samples { a: [0; MAX_RUNS], b: [0; MAX_RUNS], na: 0, nb: 0 }
    }
    /// False when the arm is full (the run count was chosen above `MAX_RUNS`).
    pub fn push(&mut self, arm_b: bool, v: u32) -> bool {
        let (buf, n) = if arm_b { (&mut self.b, &mut self.nb) } else { (&mut self.a, &mut self.na) };
        if *n >= MAX_RUNS {
            return false;
        }
        buf[*n] = v;
        *n += 1;
        true
    }
    /// `None` until both arms have at least one sample.
    pub fn compare(&self, better: Better) -> Option<Compare> {
        let (mut a, mut b) = (self.a, self.b);
        let sa = summarize(&mut a[..self.na])?;
        let sb = summarize(&mut b[..self.nb])?;
        Some(Compare {
            a: sa,
            b: sb,
            delta_pct_x100: delta_pct_x100(sa.median, sb.median),
            verdict: verdict(&sa, &sb, better),
            runs: self.na.min(self.nb),
        })
    }
}
impl Default for Samples {
    fn default() -> Self {
        Samples::new()
    }
}

/// The fill the A/B kernels write once and then check every run against: word `idx` is `v ^ idx`. Known without reading memory, so a
/// wrong read in either arm cannot also be the reference.
pub const fn fill_word(v: u32, idx: u32) -> u32 {
    v ^ idx
}
/// XOR of the first `words` words of the fill.
pub fn fill_xor(v: u32, words: u32) -> u32 {
    (0..words).fold(0, |x, i| x ^ fill_word(v, i))
}
/// CRC-32 state (`kern::crc32_update`, no final inversion) over the first `words` words of the fill, little endian.
pub fn fill_crc(v: u32, words: u32) -> u32 {
    (0..words).fold(!0, |c, i| crate::kern::crc32_update(c, &fill_word(v, i).to_le_bytes()))
}

pub fn delta_pct_x100(a_median: u32, b_median: u32) -> i64 {
    if a_median == 0 {
        return 0;
    }
    (b_median as i64 - a_median as i64) * 10_000 / a_median as i64
}

/// Win or Loss only when the two ranges do not overlap, with the medians on the same side: with 5 runs that is the plain rule that
/// a difference larger than the spread of the repeats is not noise.
pub fn verdict(a: &Summary, b: &Summary, better: Better) -> Verdict {
    let (b_above, b_below) = (b.min > a.max, b.max < a.min);
    match better {
        Better::Higher if b_above => Verdict::Win,
        Better::Higher if b_below => Verdict::Loss,
        Better::Lower if b_below => Verdict::Win,
        Better::Lower if b_above => Verdict::Loss,
        _ => Verdict::Noise,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(a: &[u32], b: &[u32]) -> Samples {
        let mut s = Samples::new();
        for &v in a {
            assert!(s.push(false, v));
        }
        for &v in b {
            assert!(s.push(true, v));
        }
        s
    }

    #[test]
    fn arms_alternate_and_balance() {
        let firsts: std::vec::Vec<bool> = (0..6).map(b_first).collect();
        assert_eq!(firsts, [false, true, false, true, false, true]);
        assert!(!b_first(0), "the first run of the image is always the arm with autoload off");
    }

    #[test]
    fn median_spread_and_delta() {
        let c = fill(&[100, 102, 98, 101, 99], &[150, 152, 148, 151, 149]).compare(Better::Higher).unwrap();
        assert_eq!((c.a.median, c.a.min, c.a.max), (100, 98, 102));
        assert_eq!((c.b.median, c.b.min, c.b.max), (150, 148, 152));
        assert_eq!(c.delta_pct_x100, 5000);
        assert_eq!((c.verdict, c.runs), (Verdict::Win, 5));
    }

    #[test]
    fn higher_and_lower_are_mirrored() {
        let (a, b) = ([100u32, 101, 99], [80u32, 81, 79]);
        let s = fill(&a, &b);
        assert_eq!(s.compare(Better::Higher).unwrap().verdict, Verdict::Loss);
        assert_eq!(s.compare(Better::Lower).unwrap().verdict, Verdict::Win);
        assert_eq!(s.compare(Better::Lower).unwrap().delta_pct_x100, -2000);
    }

    #[test]
    fn overlapping_ranges_are_noise_even_with_a_better_median() {
        let c = fill(&[100, 110, 90, 105, 95], &[104, 112, 96, 108, 99]).compare(Better::Higher).unwrap();
        assert_eq!(c.verdict, Verdict::Noise);
        assert!(c.delta_pct_x100 > 0);
    }

    #[test]
    fn one_outlier_does_not_make_a_win() {
        // B's median is far above A's, but one slow B run reaches into A's range
        let c = fill(&[100, 101, 99, 100, 100], &[150, 151, 149, 150, 99]).compare(Better::Higher).unwrap();
        assert_eq!(c.verdict, Verdict::Noise);
        assert_eq!(c.b.median, 150);
    }

    #[test]
    fn the_fill_references() {
        // the probe's write_words stores v ^ index; its read_words XORs a whole region
        assert_eq!(fill_xor(0, 8), 0, "0..7 xor to 0");
        assert_eq!(fill_xor(0, 7), 7);
        assert_eq!(fill_xor(0xFFFF_FFFF, 3), !3);
        assert_eq!(fill_xor(7, 0), 0);
        let bytes: std::vec::Vec<u8> = (0..16u32).flat_map(|i| fill_word(0x1234_5678, i).to_le_bytes()).collect();
        assert_eq!(fill_crc(0x1234_5678, 16), crate::kern::crc32_update(!0, &bytes));
    }

    #[test]
    fn empty_and_full_arms() {
        assert_eq!(Samples::new().compare(Better::Higher), None);
        assert_eq!(fill(&[1], &[]).compare(Better::Higher), None);
        let mut s = Samples::new();
        for i in 0..MAX_RUNS {
            assert!(s.push(false, i as u32));
        }
        assert!(!s.push(false, 99));
        assert_eq!(delta_pct_x100(0, 5), 0);
    }
}
