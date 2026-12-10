//! The continuous health tests of NIST SP 800-90B section 4.4 over raw 32-bit samples, for a source claimed to give at
//! least `CLAIMED_ENTROPY_BITS` of min-entropy per sample. The claim is deliberately low until the bench has characterised
//! the raw stream (SP 800-90B estimators on a raw dump); a better claim only loosens the cutoffs and shortens the seeding.
//! A test that fails is sticky for the batch: the caller throws the whole batch away.

/// Min-entropy claimed per 32-bit sample, in bits (H).
pub const CLAIMED_ENTROPY_BITS: u32 = 1;
/// Repetition count cutoff: `1 + ceil(20 / H)` identical samples in a row (alpha 2^-20).
pub const RCT_CUTOFF: u32 = 21;
/// Adaptive proportion window and cutoff: the first sample of a window may appear at most `APT_CUTOFF` times in
/// `APT_WINDOW` samples (binomial, p = 2^-H, alpha 2^-20: 311 for H = 1; 177 for H = 2, 62 for H = 4).
pub const APT_WINDOW: u32 = 512;
pub const APT_CUTOFF: u32 = 311;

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
        // every other sample is the window's first value: no long run, but far above the cutoff share
        let mut h = Health::new();
        let mut tripped = None;
        for i in 0..APT_WINDOW {
            let x = if i % 3 != 2 { 5 } else { 1000 + i };
            // avoid long runs of 5: pattern 5,5,other
            if let Err(e) = h.feed(x) {
                tripped = Some(e);
                break;
            }
        }
        assert_eq!(tripped, Some(HealthError::Proportion));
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
