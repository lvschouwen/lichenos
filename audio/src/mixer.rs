//! One stream's way to the output: resampling to `RATE_OUT` (linear), the volume, and no clicks. All integer.
//!
//! - **Levels never wrap.** A voice adds at most a full-scale sample to an `i32` sum; `clip` cuts the sum of all voices to
//!   16 bits at the very end.
//! - **No clicks.** The volume moves to its target over at most `RAMP` output samples, and a voice whose source runs dry lets its last level
//!   die away instead of jumping to 0.
use lichen_abi::svc::audio::{RATE_OUT, VOLUME_MAX};

/// Full volume: a voice at this gain and at the output rate passes its samples on unchanged.
pub const UNITY: i32 = 1 << 15;
/// Output samples from silence to full volume: 5 ms.
pub const RAMP: i32 = 240;
/// One source sample, in the position's fraction.
const ONE: u32 = 1 << 16;

/// The gain of a volume in percent. The ear hears levels by ratio, so the square makes even steps; more than
/// `VOLUME_MAX` counts as that.
pub fn gain(volume: u8) -> i32 {
    let v = i32::from(volume.min(VOLUME_MAX));
    let max = i32::from(VOLUME_MAX);
    v * v * UNITY / (max * max)
}

#[derive(Clone, Copy, Debug)]
pub struct Voice {
    /// The two source samples the output lies between, and how far it is (0..ONE).
    from: i32,
    to: i32,
    at: u32,
    /// Source samples per output sample, in 1/ONE.
    step: u32,
    gain: i32,
}

impl Voice {
    /// A silent voice for a source of `rate` samples a second, at most `RATE_OUT`.
    pub fn new(rate: u32) -> Self {
        // rounded: a stream is at most 0.01 % off its pitch
        let step = ((rate.min(RATE_OUT) << 16) + RATE_OUT / 2) / RATE_OUT;
        Voice { from: 0, to: 0, at: 0, step, gain: 0 }
    }

    /// Adds this voice to `out`, the volume on its way to `target`. `next` gives the source's samples; once it has none the last
    /// level dies away. Returns whether it had none.
    pub fn mix(&mut self, out: &mut [i32], target: i32, mut next: impl FnMut() -> Option<i16>) -> bool {
        const SLEW: i32 = (UNITY + RAMP - 1) / RAMP;
        let mut dry = false;
        for o in out {
            self.at += self.step;
            // the step is at most ONE, so at most one sample
            if self.at >= ONE {
                self.at -= ONE;
                self.from = self.to;
                self.to = match next() {
                    Some(s) => i32::from(s),
                    None => {
                        dry = true;
                        self.to * 15 / 16
                    }
                };
            }
            self.gain += (target - self.gain).clamp(-SLEW, SLEW);
            // the difference has 17 bits and the fraction 15: the product just fits
            let s = self.from + (((self.to - self.from) * (self.at >> 1) as i32) >> 15);
            *o += (s * self.gain) >> 15;
        }
        dry
    }

    /// Nothing is left to hear unless the source gives more.
    pub fn silent(&self) -> bool {
        self.from == 0 && self.to == 0
    }
    /// The volume is down to nothing: whatever the source holds is not heard.
    pub fn faded(&self) -> bool {
        self.gain == 0
    }
}

/// The sum of all voices as output samples: what is too loud is cut off, never wrapped.
pub fn clip(sum: &[i32], out: &mut [i16]) {
    for (o, s) in out.iter_mut().zip(sum) {
        *o = (*s).clamp(i16::MIN.into(), i16::MAX.into()) as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    /// `frames` of output of one voice at `rate` and full volume, already ramped up on silence.
    fn play(rate: u32, src: &[i16], frames: usize) -> (Vec<i32>, usize) {
        let mut v = Voice::new(rate);
        v.mix(&mut vec![0; RAMP as usize], UNITY, || Some(0));
        v.at = 0;
        let mut out = vec![0; frames];
        let mut it = src.iter().copied();
        v.mix(&mut out, UNITY, || it.next());
        (out, src.len() - it.len())
    }

    #[test]
    fn at_the_output_rate_and_full_volume_samples_pass_unchanged() {
        let src: Vec<i16> = (0..500).map(|i| (i * 7919) as i16).chain([i16::MIN, i16::MAX, 0]).collect();
        let (out, took) = play(RATE_OUT, &src, src.len());
        assert_eq!(took, src.len());
        // one sample later: the voice lies between two samples
        assert_eq!(out[0], 0);
        assert!(out[1..].iter().zip(&src).all(|(o, s)| *o == i32::from(*s)));
    }

    #[test]
    fn every_rate_takes_its_own_number_of_samples_a_second() {
        for rate in [8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000] {
            let src = vec![0i16; rate as usize + 100];
            let (_, took) = play(rate, &src, RATE_OUT as usize);
            assert!(took.abs_diff(rate as usize) <= rate as usize / 10_000 + 1, "{rate}: took {took}");
        }
    }

    #[test]
    fn a_lower_rate_is_a_straight_line_between_its_samples() {
        // a third of the output rate: every source step is three output steps
        let (out, _) = play(16_000, &[0, 3000, 0, -3000, 0], 15);
        let near = |i: usize, want: i32| assert!((out[i] - want).abs() <= 2, "{i}: {} for {want}", out[i]);
        for (i, want) in [(5, 0), (6, 1000), (7, 2000), (8, 3000), (9, 2000), (10, 1000), (11, 0), (12, -1000)] {
            near(i, want);
        }
    }

    #[test]
    fn full_swings_do_not_overflow_between_samples() {
        for rate in [8_000, 44_100, 47_999] {
            let src: Vec<i16> = (0..2000).map(|i| if i % 2 == 0 { i16::MAX } else { i16::MIN }).collect();
            let (out, _) = play(rate, &src, 1800);
            assert!(out.iter().all(|o| (i32::from(i16::MIN)..=i32::from(i16::MAX)).contains(o)), "{rate}");
        }
    }

    #[test]
    fn the_sum_of_many_loud_voices_is_cut_not_wrapped() {
        for (level, want) in [(i16::MAX, i16::MAX), (i16::MIN, i16::MIN)] {
            let mut sum = [0i32; 400];
            for _ in 0..32 {
                Voice::new(RATE_OUT).mix(&mut sum, UNITY, || Some(level));
            }
            let mut out = [0i16; 400];
            clip(&sum, &mut out);
            assert_eq!(out[399], want);
            assert!(out.iter().all(|o| o.signum() * want.signum() >= 0), "one sign all the way");
        }
    }

    #[test]
    fn the_volume_moves_without_a_step() {
        let mut v = Voice::new(RATE_OUT);
        let mut out = vec![0; RAMP as usize + 2];
        v.mix(&mut out, UNITY, || Some(i16::MAX));
        let jump = |o: &[i32]| o.windows(2).map(|w| (w[1] - w[0]).abs()).max().unwrap();
        // the first two outputs are on the way from silence to the first sample
        assert!(jump(&out[2..]) <= 32768 / RAMP + 2 && out[RAMP as usize + 1] == i32::from(i16::MAX));
        let mut down = vec![0; RAMP as usize];
        v.mix(&mut down, 0, || Some(i16::MAX));
        assert!(jump(&down) <= 32768 / RAMP + 2 && v.faded() && !v.silent());
    }

    #[test]
    fn a_dry_source_dies_away_to_exactly_nothing() {
        for (rate, level) in [(48_000, i16::MIN), (8_000, 32_000), (48_000, 1)] {
            let mut v = Voice::new(rate);
            assert!(!v.mix(&mut [0; 300], UNITY, || Some(level)));
            assert!(!v.silent());
            let mut out = vec![0; 1200];
            assert!(v.mix(&mut out, UNITY, || None));
            assert!(v.silent(), "{rate} {level}");
            assert_eq!(out[1199], 0);
            let jump = out.windows(2).map(|w| (w[1] - w[0]).abs()).max().unwrap();
            assert!(jump <= i32::from(level).abs() / 16 + 1, "{rate} {level}: a step of {jump}");
        }
    }

    #[test]
    fn volumes_go_from_nothing_to_unity() {
        assert_eq!((gain(0), gain(VOLUME_MAX), gain(255)), (0, UNITY, UNITY));
        assert_eq!(gain(50), UNITY / 4);
        assert!((0..VOLUME_MAX).all(|v| gain(v) < gain(v + 1)));
    }
}
