//! The tone of a notice (`svc::audio` NOTE): one short, soft beep that the service makes itself, so nobody has to have a stream
//! for it. A sine of `HZ` that comes up in 5 ms and dies away to nothing, at the output rate. All integer.
use crate::mixer::{RAMP, UNITY};
use lichen_abi::svc::audio::RATE_OUT;

/// Its pitch: the A above the middle one, where small speakers are still good.
pub const HZ: u32 = 880;
/// How long it lasts, output samples: 180 ms.
pub const LEN: u32 = RATE_OUT / 1000 * 180;
/// Its loudest, of a full scale of 1 << 15. Half: it is beside the app's sound, not over it.
const PEAK: i32 = 1 << 14;
/// The phase is a whole turn at 2^32.
const STEP: u32 = ((HZ as u64) << 32).div_ceil(RATE_OUT as u64) as u32;

#[derive(Clone, Copy, Debug, Default)]
pub struct Tone {
    /// Samples still to come; 0: silence.
    left: u32,
    phase: u32,
    /// The gain it is played at: the one of its first sample to the end, it is over before anybody could miss a change.
    gain: i32,
}

impl Tone {
    pub const SILENT: Tone = Tone { left: 0, phase: 0, gain: 0 };

    pub fn begin(&mut self) {
        *self = Tone { left: LEN, ..Tone::SILENT };
    }
    pub fn playing(&self) -> bool {
        self.left > 0
    }
    /// It has begun and can be heard.
    pub fn heard(&self) -> bool {
        self.playing() && self.gain > 0
    }

    /// Adds the next part to `out`; `gain` is the person's volume.
    pub fn mix(&mut self, out: &mut [i32], gain: i32) {
        if self.left == LEN {
            self.gain = gain;
        }
        for o in out {
            if self.left == 0 {
                return;
            }
            let up = ((LEN - self.left) as i32 * (UNITY / RAMP)).min(UNITY);
            let down = (self.left * UNITY as u32 / LEN) as i32;
            let level = (((down * down) >> 15) * up) >> 15;
            let level = (((level * PEAK) >> 15) * self.gain) >> 15;
            *o += (sine(self.phase) * level) >> 15;
            self.phase = self.phase.wrapping_add(STEP);
            self.left -= 1;
        }
    }
}

/// The sine of `phase` as a parabola per half turn: its overtones are 30 dB down, enough for a beep.
fn sine(phase: u32) -> i32 {
    let x = i32::from((phase >> 16) as i16);
    ((x * (UNITY - x.abs())) >> 13).clamp(-UNITY, UNITY - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    #[test]
    fn it_comes_up_and_dies_away_without_a_click_and_ends() {
        let mut t = Tone::SILENT;
        let mut out = vec![0i32; LEN as usize + 100];
        t.mix(&mut out, UNITY);
        assert!(out.iter().all(|s| *s == 0) && !t.playing(), "nothing before it is asked for");
        t.begin();
        assert!(t.playing() && !t.heard());
        t.mix(&mut out[..1], UNITY);
        assert!(t.heard());
        t.mix(&mut out[1..], UNITY);
        assert!(!t.playing() && !t.heard());
        assert_eq!(out[0], 0);
        assert!(out[LEN as usize - 1..].iter().all(|s| s.abs() <= 1), "it ends in silence");
        let loudest = out.iter().map(|s| s.abs()).max().unwrap();
        assert!((PEAK * 8 / 10..=PEAK).contains(&loudest), "{loudest}");
        // the steepest a sine of this pitch and level is: 2 pi f A / rate, and a little for the parabola
        let steep = out.windows(2).map(|w| (w[1] - w[0]).abs()).max().unwrap();
        assert!(steep <= PEAK * 15 / 100, "a step of {steep}");
        let ups = out.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count() as u32;
        assert!(ups.abs_diff(HZ * 180 / 1000) <= 3, "{ups} turns");
    }

    #[test]
    fn it_follows_the_persons_volume_as_it_was_at_its_first_sample() {
        let play = |gain: i32| {
            let mut t = Tone::SILENT;
            t.begin();
            let mut out = vec![0i32; LEN as usize];
            t.mix(&mut out[..120], gain);
            t.mix(&mut out[120..], UNITY);
            out.iter().map(|s| s.abs()).max().unwrap()
        };
        assert_eq!(play(0), 0);
        let (full, quarter) = (play(UNITY), play(UNITY / 4));
        assert!((full / 4 - quarter).abs() <= 2, "{full} {quarter}");
    }
}
