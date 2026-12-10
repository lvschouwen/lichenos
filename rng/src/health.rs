//! The continuous health tests of NIST SP 800-90B section 4.4 over the counted samples (the P4's raw SAR ADC codes, #773),
//! with cutoffs for the claimed `CLAIMED_MILLIBITS` of min-entropy per code. A test that fails is sticky for the batch: the
//! caller throws the whole batch away.
//!
//! ## The claim: 0.5 bit per code
//! Source: ADC1 on reserved channel 10 (internal voltage), 12 dB, read every 14 us; the kernel serves the non-zero codes only
//! (the zero reads are a read artefact). Three bench captures (12-10: two of 65,536 reads, one of 131,072, of which 37,684,
//! 37,677 and 75,222 non-zero codes, 0xF8..0xFE around 0xFB) through our own implementation of the SP 800-90B section 6.3
//! non-IID estimators (checked on an IID stream, where they meet the most-common-value figure, and on a periodic one,
//! where the predictors fall to 0), in bits per code:
//!
//! | capture | MCV  | t-tuple | LRS  | MultiMCW | Lag  | MultiMMC | LZ78Y | Markov (bits x 3) | min  |
//! |---------|------|---------|------|----------|------|----------|-------|-------------------|------|
//! | S1      | 1.18 | 1.09    | 1.58 | 1.20     | 1.59 | 1.18     | 1.18  | 2.41              | 1.09 |
//! | S2      | 1.26 | 1.17    | 1.61 | 1.29     | 1.65 | 1.26     | 1.26  | 2.11              | 1.17 |
//! | r9      | 1.31 | 1.25    | 1.62 | 1.22     | 1.60 | 1.30     | 1.30  | 2.38              | 1.22 |
//!
//! The claim is half the lowest estimate (1.09), because this is not a full 90B assessment: a subset of the estimators,
//! 38k to 75k codes per capture against the 1,000,000 the standard asks, no restart test, and the dumps were 8-code bursts
//! with print gaps of about 9 ms, so dependence beyond lag 7 at the steady pace is not measured. The rate holds only at the
//! 14 us read pace. The worst 512-code window's most common code was 52 % of it (the APT cutoff below is 80 %).

/// Min-entropy claimed per counted sample, in thousandths of a bit (H = 0.5).
pub const CLAIMED_MILLIBITS: u32 = 500;
/// Repetition count cutoff: `1 + ceil(20 / H)` identical samples in a row (alpha 2^-20).
pub const RCT_CUTOFF: u32 = 41;
/// Adaptive proportion window and cutoff: the first sample of a window may appear at most `APT_CUTOFF` times in
/// `APT_WINDOW` samples (binomial, p = 2^-H, alpha 2^-20: 410 for H = 0.5, 311 for H = 1).
pub const APT_WINDOW: u32 = 512;
pub const APT_CUTOFF: u32 = 410;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthError {
    /// Too many identical samples in a row: a stuck source.
    Repetition,
    /// One value too frequent in a window: a biased source.
    Proportion,
}

#[derive(Clone, Copy, Debug)]
pub struct Health {
    last: u32,
    run: u32,
    /// The window's reference sample, its count and how many samples the window has seen.
    first: u32,
    hits: u32,
    seen: u32,
    started: bool,
}

impl Health {
    pub const fn new() -> Self {
        Health { last: 0, run: 0, first: 0, hits: 0, seen: 0, started: false }
    }

    /// Feed one raw sample.
    pub fn feed(&mut self, x: u32) -> Result<(), HealthError> {
        if self.started && x == self.last {
            self.run += 1;
        } else {
            self.run = 1;
        }
        self.last = x;
        if self.run >= RCT_CUTOFF {
            return Err(HealthError::Repetition);
        }
        if !self.started || self.seen == APT_WINDOW {
            (self.first, self.hits, self.seen) = (x, 1, 1);
        } else {
            self.seen += 1;
            if x == self.first {
                self.hits += 1;
                if self.hits >= APT_CUTOFF {
                    return Err(HealthError::Proportion);
                }
            }
        }
        self.started = true;
        Ok(())
    }
}

impl Default for Health {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stuck_source_trips_the_repetition_count_at_the_cutoff() {
        let mut h = Health::new();
        for _ in 0..RCT_CUTOFF - 1 {
            assert_eq!(h.feed(7), Ok(()));
        }
        assert_eq!(h.feed(7), Err(HealthError::Repetition));
    }

    #[test]
    fn a_run_one_short_of_the_cutoff_passes() {
        let mut h = Health::new();
        for i in 0..RCT_CUTOFF - 1 {
            assert_eq!(h.feed(7), Ok(()), "at {i}");
        }
        assert_eq!(h.feed(8), Ok(()));
        assert_eq!(h.feed(7), Ok(()), "the count starts again");
    }

    #[test]
    fn a_biased_source_trips_the_proportion_test() {
        // most samples are the window's first value: no long run, but far above the cutoff share
        let mut h = Health::new();
        let mut tripped = None;
        for i in 0..APT_WINDOW {
            let x = if i % 10 != 9 { 5 } else { 1000 + i };
            // nine 5s then another value: runs far below the repetition cutoff, 90 % of the window above the proportion one
            if let Err(e) = h.feed(x) {
                tripped = Some(e);
                break;
            }
        }
        assert_eq!(tripped, Some(HealthError::Proportion));
    }

    #[test]
    fn bench_shaped_codes_pass() {
        // the measured shares of the non-zero codes (S1, 12-10), drawn by a small LCG
        let shares: [(u32, u32); 7] =
            [(0xF8, 5), (0xF9, 339), (0xFA, 5135), (0xFB, 16389), (0xFC, 12629), (0xFD, 2971), (0xFE, 216)];
        let total: u32 = shares.iter().map(|s| s.1).sum();
        let mut x = 99u32;
        let mut h = Health::new();
        for _ in 0..200_000 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let mut r = (x >> 8) % total;
            let code = shares
                .iter()
                .find(|s| {
                    r < s.1 || {
                        r -= s.1;
                        false
                    }
                })
                .unwrap()
                .0;
            assert_eq!(h.feed(code), Ok(()));
        }
    }

    #[test]
    fn a_spread_stream_passes_across_many_windows() {
        let mut h = Health::new();
        let mut x = 0x1234_5678u32;
        for _ in 0..50_000 {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); // not random, only varied: the tests are not a randomness proof
            assert_eq!(h.feed(x), Ok(()));
        }
    }
}
