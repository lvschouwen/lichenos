//! Effects and loops for an app that does not want to think about streams.
use super::synth::{Sound, Source};
use super::{no_output, Audio, Stream, RING_FRAMES, STREAMS, VOLUME_MAX};
use crate::os::{Error, Os, Sys};

/// How long the output may take nothing before `tick` asks to be called less often: the app is not in front.
const HELD_US: u64 = 200_000;
const HELD_TICK_US: u32 = 500_000;

/// A sound that was started. Of one that is over, or that never sounded, everything is a no-op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Playing(u32);

/// One of the app's streams, kept open for the next sound.
#[derive(Debug)]
struct Voice {
    stream: Stream,
    rate: u32,
    volume: u8,
    /// The `Playing` it plays; 0: free.
    id: u32,
    looped: bool,
    started: bool,
    /// What is still to be queued.
    src: Option<Source>,
}

impl Voice {
    /// Queues what fits; returns whether the service is to be told to start.
    fn feed(&mut self, ring: &crate::abi::svc::audio::Ring<'_>, moved: &mut bool) -> bool {
        let playing = ring.playing();
        if !self.looped && self.started && !playing {
            // it ended, or the app was not in front
            (self.id, self.src) = (0, None);
            return false;
        }
        let mut part = [0i16; 64];
        while let (Some(src), room @ 1..) = (&mut self.src, ring.room()) {
            let want = room.min(part.len());
            let mut n = 0;
            for (p, s) in part[..want].iter_mut().zip(&mut *src) {
                *p = s;
                n += 1;
            }
            ring.push(&part[..n]);
            *moved |= n > 0;
            if n < want {
                // the end of the sound; one without any samples is not looped for ever
                src.rewind();
                if !self.looped || src.next().is_none() {
                    self.src = None;
                } else {
                    src.rewind();
                }
            }
        }
        let start = !playing && ring.room() < RING_FRAMES;
        if !start && !playing {
            self.id = 0;
        }
        start
    }
}

/// Short effects and loops, up to seven at once. It never fails: without sound on this badge everything is silent.
///
/// ```ignore
/// const JUMP: Sound = Sound::Tones(&[Tone::new(Wave::Square, 300, 90).slide(900)]);
/// let mut sounds = Sounds::new(Sys);
/// sounds.play(&JUMP, 60);              // and forget it
/// let engine = sounds.play_loop(&ENGINE, 30);
/// loop {
///     let bits = hub.wait(sounds.tick().unwrap_or(TIMEOUT_FOREVER))?;
///     // ...
///     sounds.set_volume(engine, speed);
/// }
/// ```
///
/// An effect of up to a quarter of a second plays without `tick`. A longer one and a loop are queued piece by piece: call
/// `tick` as often as it asks.
#[derive(Debug)]
pub struct Sounds<O: Os = Sys> {
    os: O,
    audio: Option<Audio<O>>,
    voices: [Option<Voice>; STREAMS],
    last_id: u32,
    /// There is no sound here: not asked again.
    absent: bool,
    error: Option<Error>,
    /// When the output last took samples, monotonic microseconds.
    moved_us: u64,
}

impl<O: Os> Sounds<O> {
    /// Connects with the first sound, so an app that is never heard costs nothing.
    pub fn new(os: O) -> Self {
        let voices = [const { None }; STREAMS];
        Sounds { os, audio: None, voices, last_id: 0, absent: false, error: None, moved_us: 0 }
    }

    /// Why the last sound that failed did, for a log line. `Error::PERM`: the manifest does not name the audio service.
    pub fn last_error(&self) -> Option<Error> {
        self.error
    }

    /// Plays `sound` once at `volume` (0..=`VOLUME_MAX`). With all streams in use the oldest effect makes room.
    pub fn play(&mut self, sound: &Sound, volume: u8) -> Playing {
        self.begin(sound, volume, false)
    }

    /// Plays `sound` over and over until `stop`.
    pub fn play_loop(&mut self, sound: &Sound, volume: u8) -> Playing {
        self.begin(sound, volume, true)
    }

    fn begin(&mut self, sound: &Sound, volume: u8, looped: bool) -> Playing {
        if self.absent {
            return Playing(0);
        }
        match self.try_begin(sound, volume.min(VOLUME_MAX), looped) {
            Ok(p) => p,
            Err(e) => {
                self.failed(e);
                Playing(0)
            }
        }
    }

    fn try_begin(&mut self, sound: &Sound, volume: u8, looped: bool) -> Result<Playing, Error> {
        if self.audio.is_none() {
            self.audio = Some(Audio::connect(self.os)?);
        }
        self.feed()?; // which ones are over
        let i = self.voice_for(sound.rate(), volume)?;
        let (Some(v), Some(audio)) = (&mut self.voices[i], &mut self.audio) else { return Err(Error::BADF) };
        if v.volume != volume {
            audio.set_volume(&v.stream, volume)?;
            v.volume = volume;
        }
        self.last_id = self.last_id.wrapping_add(1).max(1);
        (v.id, v.looped, v.started) = (self.last_id, looped, false);
        v.src = Some(Source::new(*sound));
        self.feed()?;
        Ok(Playing(self.last_id))
    }

    /// The place of a stream of `rate` that plays nothing: a free one, a new one, or the oldest effect's.
    fn voice_for(&mut self, rate: u32, volume: u8) -> Result<usize, Error> {
        let find = |f: &dyn Fn(&Voice) -> bool| self.voices.iter().position(|v| v.as_ref().is_some_and(f));
        if let Some(i) = find(&|v| v.id == 0 && v.rate == rate) {
            return Ok(i);
        }
        let empty = self.voices.iter().position(Option::is_none);
        let i = match empty.or_else(|| find(&|v| v.id == 0)) {
            Some(i) => i,
            None => {
                let effects = self.voices.iter().enumerate().filter_map(|(i, v)| Some((i, v.as_ref()?)));
                let oldest = effects.filter(|(_, v)| !v.looped).min_by_key(|(_, v)| v.id);
                oldest.ok_or(Error::NOSPC)?.0
            }
        };
        let audio = self.audio.as_mut().ok_or(Error::BADF)?;
        if let Some(old) = self.voices[i].take() {
            // closed and not only stopped: its last level dies away while the new sound starts
            audio.close(old.stream)?;
        }
        let stream = audio.open(rate, volume)?;
        self.voices[i] = Some(Voice { stream, rate, volume, id: 0, looped: false, started: false, src: None });
        Ok(i)
    }

    /// Queues what every sound that plays has room for, with one look at the shared memory.
    fn feed(&mut self) -> Result<(), Error> {
        let Some(audio) = &mut self.audio else { return Ok(()) };
        if self.voices.iter().flatten().all(|v| v.id == 0) {
            return Ok(());
        }
        let voices = &mut self.voices;
        let mut moved = false;
        let start = audio.rings(|b| {
            let mut start = 0u8;
            for (i, v) in voices.iter_mut().enumerate() {
                let Some(v) = v.as_mut().filter(|v| v.id != 0) else { continue };
                if let Some(ring) = b.ring(v.stream.slot)
                    && v.feed(&ring, &mut moved)
                {
                    start |= 1 << i;
                }
            }
            start
        })?;
        for (i, v) in self.voices.iter_mut().enumerate() {
            let Some(v) = v.as_mut().filter(|_| start >> i & 1 != 0) else { continue };
            audio.start(&v.stream, !v.looped)?;
            v.started = true;
        }
        if moved {
            self.moved_us = self.os.time_mono()?;
        }
        Ok(())
    }

    /// Queues more of the sounds that play and says within how many microseconds to call it again; None: nothing needs it,
    /// wait as long as you like. Calling it more often is harmless.
    pub fn tick(&mut self) -> Option<u32> {
        if let Err(e) = self.feed() {
            self.failed(e);
        }
        let hungry = self.voices.iter().flatten().filter(|v| v.src.is_some());
        let rate = hungry.map(|v| v.rate).max()?;
        let now = self.os.time_mono().unwrap_or(self.moved_us);
        if now.saturating_sub(self.moved_us) > HELD_US {
            return Some(HELD_TICK_US);
        }
        Some(RING_FRAMES as u32 / 2 * 1_000_000 / rate.max(1))
    }

    fn find(&mut self, p: Playing) -> Option<(&mut Voice, &mut Audio<O>)> {
        let v = self.voices.iter_mut().flatten().find(|v| v.id == p.0 && p.0 != 0)?;
        Some((v, self.audio.as_mut()?))
    }

    /// Whether it still plays (held while the app is not in front counts). A loop ends by itself only when the audio service
    /// was started again.
    pub fn is_playing(&mut self, p: Playing) -> bool {
        self.tick();
        self.find(p).is_some()
    }

    /// Changes its volume, without a click.
    pub fn set_volume(&mut self, p: Playing, volume: u8) {
        let volume = volume.min(VOLUME_MAX);
        let Some((v, audio)) = self.find(p) else { return };
        if v.volume == volume {
            return;
        }
        let r = audio.set_volume(&v.stream, volume);
        v.volume = volume;
        self.note(r);
    }

    pub fn stop(&mut self, p: Playing) {
        let Some((v, audio)) = self.find(p) else { return };
        let r = audio.stop(&v.stream);
        (v.id, v.src) = (0, None);
        self.note(r);
    }

    pub fn stop_all(&mut self) {
        let mut ids = [0; STREAMS];
        ids.iter_mut().zip(self.voices.iter().flatten()).for_each(|(i, v)| *i = v.id);
        ids.into_iter().for_each(|id| self.stop(Playing(id)));
    }

    fn note(&mut self, r: Result<(), Error>) {
        if let Err(e) = r {
            self.failed(e);
        }
    }

    /// A full table or a rate out of range is that one sound's. After anything else the connection is given up, with all that
    /// plays: the next sound makes a new one.
    fn failed(&mut self, e: Error) {
        self.error = Some(e);
        self.absent = no_output(e);
        if !matches!(e, Error::NOSPC | Error::INVAL) {
            self.audio = None;
            self.voices = [const { None }; STREAMS];
        }
    }
}
