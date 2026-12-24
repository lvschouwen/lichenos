//! Samples without sound files: a `Sound` is a few tones in a row, or the app's own samples. Integer arithmetic only.
use super::VOLUME_MAX;

/// The rate tones are made at, Hz.
pub const SYNTH_RATE: u32 = 16_000;
/// Samples a tone takes to come up and to go down (2 ms): no click at either end.
const EDGE: u32 = 32;
/// Full scale of the arithmetic here.
const ONE: i32 = 1 << 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wave {
    /// Hollow and loud: the classic beep.
    Square,
    /// A square that is up a quarter of the time: thinner.
    Pulse,
    /// Soft, a little like a flute.
    Triangle,
    /// Sharp, like a buzzer.
    Saw,
    /// Pure and quiet.
    Sine,
    /// Hiss; the frequency is how often it changes (low: a rumble).
    Noise,
}

/// One tone: from one frequency to another in `ms` milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tone {
    pub wave: Wave,
    /// Hz, up to 8000. The two differ: it slides.
    pub from_hz: u16,
    pub to_hz: u16,
    pub ms: u16,
    /// 0..=`VOLUME_MAX`, on top of the volume it is played at.
    pub volume: u8,
    /// Dies away like something that was struck, instead of holding its level.
    pub decay: bool,
}

impl Tone {
    /// A steady tone at full volume.
    pub const fn new(wave: Wave, hz: u16, ms: u16) -> Self {
        Tone { wave, from_hz: hz, to_hz: hz, ms, volume: VOLUME_MAX, decay: false }
    }
    /// Silence between two tones.
    pub const fn rest(ms: u16) -> Self {
        Tone::new(Wave::Square, 0, ms).volume(0)
    }
    /// Ends at `hz`.
    pub const fn slide(mut self, hz: u16) -> Self {
        self.to_hz = hz;
        self
    }
    pub const fn volume(mut self, volume: u8) -> Self {
        self.volume = volume;
        self
    }
    pub const fn decay(mut self) -> Self {
        self.decay = true;
        self
    }
}

/// Something to play. It is made while it plays, so a long one takes no memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    /// One after the other, without a gap.
    Tones(&'static [Tone]),
    /// The app's own samples, `rate` a second.
    Pcm { rate: u32, samples: &'static [i16] },
}

impl Sound {
    pub const fn rate(&self) -> u32 {
        match self {
            Sound::Tones(_) => SYNTH_RATE,
            Sound::Pcm { rate, .. } => *rate,
        }
    }
}

/// The samples of a `Sound`, one by one.
#[derive(Clone, Copy, Debug)]
pub(super) struct Source {
    sound: Sound,
    /// The tone or the sample that comes next.
    at: usize,
    voice: Option<Voice>,
}

impl Source {
    pub fn new(sound: Sound) -> Self {
        Source { sound, at: 0, voice: None }
    }
    /// From the start again.
    pub fn rewind(&mut self) {
        *self = Source::new(self.sound);
    }
}

impl Iterator for Source {
    type Item = i16;
    fn next(&mut self) -> Option<i16> {
        match self.sound {
            Sound::Pcm { samples, .. } => {
                let s = samples.get(self.at).copied();
                self.at += usize::from(s.is_some());
                s
            }
            Sound::Tones(tones) => loop {
                if let Some(s) = self.voice.as_mut().and_then(Voice::next) {
                    return Some(s);
                }
                self.voice = Some(Voice::new(tones.get(self.at)?));
                self.at += 1;
            },
        }
    }
}

/// One tone on its way.
#[derive(Clone, Copy, Debug)]
struct Voice {
    wave: Wave,
    /// A whole turn is 2^32.
    phase: u32,
    /// Per sample, and how much that changes per sample.
    inc: i64,
    slide: i64,
    len: u32,
    at: u32,
    level: i32,
    /// 2^30 over the length, when it dies away.
    fall: Option<u32>,
    noise: u32,
}

impl Voice {
    fn new(t: &Tone) -> Self {
        let inc = |hz: u16| (i64::from(u32::from(hz).min(SYNTH_RATE / 2)) << 32) / i64::from(SYNTH_RATE);
        let len = u32::from(t.ms) * (SYNTH_RATE / 1000);
        let (from, to) = (inc(t.from_hz), inc(t.to_hz));
        let v = i32::from(t.volume.min(VOLUME_MAX));
        let max = i32::from(VOLUME_MAX);
        Voice {
            wave: t.wave,
            phase: 0,
            inc: from,
            slide: (to - from) / i64::from(len.max(1)),
            len,
            at: 0,
            level: v * v * ONE / (max * max),
            fall: t.decay.then(|| (1 << 30) / len.max(1)),
            noise: 0x7FFF,
        }
    }

    /// The level now, 0..=ONE: the tone's own, its edges and its decay.
    fn envelope(&self) -> i32 {
        let left = self.len - self.at;
        let edge = (self.at.min(left).min(EDGE) as i32) * (ONE / EDGE as i32);
        let level = (self.level * edge) >> 15;
        match self.fall {
            // squared: fast at first and slow at the end, as a struck thing sounds
            Some(fall) => {
                let e = ((left * fall) >> 15) as i32;
                (level * ((e * e) >> 15)) >> 15
            }
            None => level,
        }
    }

    fn next(&mut self) -> Option<i16> {
        if self.at >= self.len {
            return None;
        }
        // -ONE..ONE, a turn long
        let x = i32::from((self.phase >> 16) as i16);
        let s = match self.wave {
            // at half the height a square is as loud as the others
            Wave::Square => (if x >= 0 { ONE } else { -ONE }) / 2,
            Wave::Pulse => (if (0..ONE / 2).contains(&x) { ONE } else { -ONE }) / 2,
            Wave::Saw => x,
            Wave::Triangle => {
                let y = i32::from((self.phase.wrapping_sub(1 << 30) >> 16) as i16);
                ONE - 2 * y.abs()
            }
            // a parabola per half turn: within 6 % of a sine
            Wave::Sine => (x * (ONE - x.abs())) >> 13,
            Wave::Noise => i32::from(self.noise as u16 as i16),
        };
        let out = (s.clamp(-ONE, ONE - 1) * self.envelope()) >> 15;
        let (phase, turned) = self.phase.overflowing_add(self.inc as u32);
        self.phase = phase;
        if turned {
            // xorshift: every value but 0 comes by
            self.noise ^= self.noise << 13;
            self.noise ^= self.noise >> 17;
            self.noise ^= self.noise << 5;
        }
        self.inc += self.slide;
        self.at += 1;
        Some(out as i16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const WAVES: [Wave; 6] = [Wave::Square, Wave::Pulse, Wave::Triangle, Wave::Saw, Wave::Sine, Wave::Noise];

    fn samples(tones: &'static [Tone]) -> Vec<i16> {
        Source::new(Sound::Tones(tones)).collect()
    }
    fn one(t: Tone) -> Vec<i16> {
        let mut v = Voice::new(&t);
        core::iter::from_fn(|| v.next()).collect()
    }
    /// Times the sound comes up through 0.
    fn turns(s: &[i16]) -> usize {
        s.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count()
    }

    #[test]
    fn a_tone_has_its_length_and_its_pitch() {
        for w in [Wave::Square, Wave::Pulse, Wave::Triangle, Wave::Saw, Wave::Sine] {
            let s = one(Tone::new(w, 440, 1000));
            assert_eq!(s.len(), SYNTH_RATE as usize);
            assert!(turns(&s).abs_diff(440) <= 1, "{w:?}: {}", turns(&s));
        }
    }

    #[test]
    fn every_wave_is_loud_starts_and_ends_at_nothing() {
        for w in WAVES {
            let s = one(Tone::new(w, 700, 100));
            let peak = s.iter().map(|s| i32::from(*s).abs()).max().unwrap();
            assert!(peak >= ONE / 2 - 1, "{w:?}: {peak}");
            assert!(s[0] == 0 && i32::from(*s.last().unwrap()).abs() <= ONE / EDGE as i32, "{w:?}");
        }
    }

    #[test]
    fn a_slide_goes_from_one_pitch_to_the_other() {
        let s = one(Tone::new(Wave::Square, 200, 1000).slide(2000));
        let (a, b) = (turns(&s[..1600]), turns(&s[14_400..]));
        assert!((26..=31).contains(&a) && (188..=196).contains(&b), "{a} {b}");
        let down = one(Tone::new(Wave::Square, 2000, 1000).slide(0));
        assert!(turns(&down[14_400..]) < 15);
    }

    #[test]
    fn volume_and_decay_make_it_quieter() {
        let peak = |s: &[i16]| s.iter().map(|s| i32::from(*s).abs()).max().unwrap();
        let t = Tone::new(Wave::Saw, 500, 200);
        assert!(peak(&one(t.volume(50))).abs_diff(peak(&one(t)) / 4) < 10);
        assert!(one(t.volume(0)).iter().all(|s| *s == 0));
        let s = one(t.decay());
        let at = |ms: usize| peak(&s[ms * 16..(ms + 10) * 16]);
        assert!(at(5) > at(60) && at(60) > at(120) && at(180) < at(5) / 16);
    }

    #[test]
    fn tones_follow_each_other_and_pcm_is_passed_on() {
        const T: &[Tone] = &[Tone::new(Wave::Sine, 440, 20), Tone::rest(10), Tone::new(Wave::Sine, 880, 5)];
        let s = samples(T);
        assert_eq!(s.len(), 35 * 16);
        assert!(s[320..480].iter().all(|s| *s == 0));
        let pcm = Sound::Pcm { rate: 8000, samples: &[1, -2, 3] };
        let mut src = Source::new(pcm);
        assert_eq!(src.by_ref().collect::<Vec<_>>(), [1, -2, 3]);
        src.rewind();
        assert_eq!((src.next(), pcm.rate()), (Some(1), 8000));
        assert!(samples(&[]).is_empty());
    }

    #[test]
    fn no_tone_makes_the_arithmetic_overflow() {
        for w in WAVES {
            for (from, to) in [(0, u16::MAX), (u16::MAX, 0), (8000, 8000)] {
                for ms in [0, 1, 3, u16::MAX] {
                    for decay in [false, true] {
                        let t = Tone { wave: w, from_hz: from, to_hz: to, ms, volume: 255, decay };
                        assert_eq!(one(t).len(), usize::from(ms) * 16);
                    }
                }
            }
        }
    }
}
