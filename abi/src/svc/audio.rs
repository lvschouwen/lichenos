//! The audio service (#874, `id::AUDIO`): sound for the app in front, from the audio system process (`lichen-audio`). An app
//! opens streams of 16-bit mono samples at its own rate (`RATE_MIN..=RATE_MAX`); the service resamples, applies the volumes
//! and mixes them to the one rate the hardware runs at (`RATE_OUT`).
//!
//! **Samples never travel in a message.** The first OPEN of a connection answers with a shared-memory handle (READ, WRITE,
//! MAP): one `Block` of `BLOCK_BYTES` with a ring for each of the connection's `STREAMS`. An app writes into a stream's ring
//! and calls START; the service takes the samples out at the stream's rate. How much room there is and whether the stream
//! still plays stand in the block, so feeding a playing stream takes no call.
//!
//! **Signal, then pull** (decision 9): the service raises the connection's bit (EP_SIGNAL) when something of `Events`
//! changed, and one EVENTS call tells and clears all of it.
//!
//! **A stream plays until it ends.** After `START { last: true }` it ends with the last sample queued. Without it a dry ring
//! is silence and a `dry` event, and after `STARVED_MS` of that the stream ends too, so an app that hangs does not keep the
//! hardware running. A stream that ended is still open: write and START again.
//!
//! **Only the app in front is heard.** When it loses the focus its streams fade out within a few milliseconds and are held:
//! nothing is taken from their rings until it is back, and then they go on. A stream started with `last` (a short effect)
//! is dropped instead, or all of them would sound at once on the return.
//!
//! **NOTE is the system's own sound**, one short tone for a notice (`svc::notice`): the service makes it itself, beside the
//! streams and whoever is in front, at the person's volume and at most once a second. It needs `cap::NOTICES` (EPERM), which
//! no app from the card can hold, and no stream or shared memory. Its answer does not say whether it was heard.
//!
//! Errors are errnos on the call: `ENODEV` (OPEN: this badge or this image has no sound output), `ENOSPC` (all streams of
//! the connection, or of the service, are taken), `EPROTO` (a rate or volume out of range, which no
//! payload may carry), `EBADF` (not an open stream of this connection). Sound is optional for an app: with `ENODEV`, or `ENOENT` on the connect, it goes on in silence.
use super::{id, notice::Level, payload};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};
use core::sync::atomic::{AtomicI16, AtomicU32, Ordering};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// The sample rates a stream may have, Hz.
pub const RATE_MIN: u32 = 8_000;
pub const RATE_MAX: u32 = 48_000;
/// The rate of the mixed output, Hz: a stream at this rate is not resampled.
pub const RATE_OUT: u32 = 48_000;
/// Streams of one connection, numbered from 0.
pub const STREAMS: usize = 7;
/// Samples a stream's ring holds: 85 ms at 48 kHz, 256 ms at 16 kHz.
pub const RING_FRAMES: usize = 4096;
/// The connection's shared memory: the heads of the rings in the first 8 KiB, then the rings.
pub const BLOCK_BYTES: usize = 64 * 1024;
/// The loudest volume; 0 is silence. The steps are even to the ear (the level goes with the square).
pub const VOLUME_MAX: u8 = 100;
/// How long a stream may be dry before it ends, milliseconds.
pub const STARVED_MS: u32 = 200;

const RING_BYTES: usize = RING_FRAMES * 2;
/// Words of a ring's head: written, read, state, and one that is 0.
const HEAD_WORDS: usize = 4;
const SAMPLES: usize = STREAMS * RING_FRAMES;
const _: () = assert!(RING_FRAMES.is_power_of_two() && RING_BYTES * (STREAMS + 1) == BLOCK_BYTES);
const _: () = assert!(STREAMS * HEAD_WORDS * 4 <= RING_BYTES && STREAMS < 8);

/// The streams a mask may name.
const MASK: u8 = (1 << STREAMS) - 1;

pub mod op {
    pub const INFO: u16 = 1;
    pub const OPEN: u16 = 2;
    pub const START: u16 = 3;
    pub const STOP: u16 = 4;
    pub const VOLUME: u16 = 5;
    pub const EVENTS: u16 = 6;
    pub const CLOSE: u16 = 7;
    pub const NOTE: u16 = 8;
}

/// The shared memory of one connection, seen from either side. Every word is an atomic: the other process may write at any
/// moment, and whatever it writes is some value, never a fault.
#[derive(Clone, Copy)]
pub struct Block<'a> {
    heads: &'a [AtomicU32],
    samples: &'a [AtomicI16],
}

impl<'a> Block<'a> {
    /// # Safety
    /// `base` is the start of `BLOCK_BYTES` bytes of readable and writable memory, 4-aligned, that stay mapped for `'a` and
    /// that this process reaches only through `Block`s meanwhile.
    pub unsafe fn from_raw(base: *mut u8) -> Self {
        // SAFETY: both ranges lie in the block (the asserts above), do not overlap, are aligned (the caller's 4 and an even
        // offset) and any bits are a valid value of the atomics; the caller keeps the memory mapped for 'a.
        unsafe {
            Block {
                heads: core::slice::from_raw_parts(base.cast(), STREAMS * HEAD_WORDS),
                samples: core::slice::from_raw_parts(base.add(RING_BYTES).cast(), SAMPLES),
            }
        }
    }

    /// The ring of `stream`; None for a number past the last.
    pub fn ring(&self, stream: u8) -> Option<Ring<'a>> {
        let at = usize::from(stream);
        let samples = self.samples.get(at * RING_FRAMES..(at + 1) * RING_FRAMES)?;
        let [written, read, state, _] = self.heads.get(at * HEAD_WORDS..(at + 1) * HEAD_WORDS)? else { return None };
        Some(Ring { written, read, state, samples })
    }
}

/// One stream's ring. The app writes the samples and `written`, the service `read` and `state`. The two counts run on and
/// wrap at 2^32; their difference is what is queued.
#[derive(Clone, Copy)]
pub struct Ring<'a> {
    written: &'a AtomicU32,
    read: &'a AtomicU32,
    state: &'a AtomicU32,
    samples: &'a [AtomicI16],
}

impl Ring<'_> {
    /// Samples between the count `read` and what the app wrote. Never more than the ring holds, whatever the app put there.
    pub fn queued(&self, read: u32) -> usize {
        (self.written.load(Ordering::Acquire).wrapping_sub(read) as usize).min(RING_FRAMES)
    }
    /// The app's side: samples that may be written now.
    pub fn room(&self) -> usize {
        RING_FRAMES - self.queued(self.read.load(Ordering::Acquire))
    }
    /// The app's side: queues as much of `s` as fits and returns how many.
    pub fn push(&self, s: &[i16]) -> usize {
        let n = s.len().min(self.room());
        let at = self.written.load(Ordering::Relaxed);
        for (i, v) in s[..n].iter().enumerate() {
            self.samples[(at as usize + i) % RING_FRAMES].store(*v, Ordering::Relaxed);
        }
        // Release: the samples are there before the count says so
        self.written.store(at.wrapping_add(n as u32), Ordering::Release);
        n
    }
    /// The app's side: whether the service still plays the stream (held in the background counts). False after it ended.
    pub fn playing(&self) -> bool {
        self.state.load(Ordering::Acquire) != 0
    }
    /// The service's side: the sample at count `at`.
    pub fn sample(&self, at: u32) -> i16 {
        self.samples[at as usize % RING_FRAMES].load(Ordering::Relaxed)
    }
    /// The service's side: the count the app wrote up to.
    pub fn written(&self) -> u32 {
        self.written.load(Ordering::Acquire)
    }
    /// The service's side: everything before `read` may be overwritten, and whether the stream plays.
    pub fn publish(&self, read: u32, playing: bool) {
        self.read.store(read, Ordering::Release);
        self.state.store(u32::from(playing), Ordering::Release);
    }
    /// The service's side: an empty ring for a stream that was opened.
    pub fn reset(&self) {
        self.written.store(0, Ordering::Relaxed);
        self.publish(0, false);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Info,
    /// A stream of `rate` samples a second at `volume`.
    Open {
        rate: u32,
        volume: u8,
    },
    /// Plays what is queued and what will be; with `last` it ends when the ring is empty. Again on a playing stream it only
    /// sets `last`.
    Start {
        stream: u8,
        last: bool,
    },
    /// Ends the stream now and drops what is queued.
    Stop {
        stream: u8,
    },
    Volume {
        stream: u8,
        volume: u8,
    },
    /// What changed since the last EVENTS.
    Events,
    Close {
        stream: u8,
    },
    /// The tone of a notice of `level`.
    Note {
        level: Level,
    },
}

fn stream_ok(stream: u8) -> WireResult<u8> {
    if usize::from(stream) < STREAMS {
        Ok(stream)
    } else {
        Err(WireError::BadValue)
    }
}
fn volume_ok(volume: u8) -> WireResult<u8> {
    if volume <= VOLUME_MAX {
        Ok(volume)
    } else {
        Err(WireError::BadValue)
    }
}
fn rate_ok(rate: u32) -> WireResult<u32> {
    if (RATE_MIN..=RATE_MAX).contains(&rate) {
        Ok(rate)
    } else {
        Err(WireError::BadValue)
    }
}
fn mask_ok(mask: u8) -> WireResult<u8> {
    if mask & !MASK == 0 {
        Ok(mask)
    } else {
        Err(WireError::BadValue)
    }
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Info => op::INFO,
            Request::Open { .. } => op::OPEN,
            Request::Start { .. } => op::START,
            Request::Stop { .. } => op::STOP,
            Request::Volume { .. } => op::VOLUME,
            Request::Events => op::EVENTS,
            Request::Close { .. } => op::CLOSE,
            Request::Note { .. } => op::NOTE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info | Request::Events => Ok(()),
            Request::Open { rate, volume } => {
                w.u32(rate_ok(rate)?)?;
                w.u8(volume_ok(volume)?)
            }
            Request::Start { stream, last } => {
                w.u8(stream_ok(stream)?)?;
                w.bool(last)
            }
            Request::Volume { stream, volume } => {
                w.u8(stream_ok(stream)?)?;
                w.u8(volume_ok(volume)?)
            }
            Request::Stop { stream } | Request::Close { stream } => w.u8(stream_ok(stream)?),
            Request::Note { level } => w.u8(level.0),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => Request::Info,
            op::OPEN => Request::Open { rate: rate_ok(r.u32()?)?, volume: volume_ok(r.u8()?)? },
            op::START => Request::Start { stream: stream_ok(r.u8()?)?, last: r.bool()? },
            op::STOP => Request::Stop { stream: stream_ok(r.u8()?)? },
            op::VOLUME => Request::Volume { stream: stream_ok(r.u8()?)?, volume: volume_ok(r.u8()?)? },
            op::EVENTS => Request::Events,
            op::CLOSE => Request::Close { stream: stream_ok(r.u8()?)? },
            op::NOTE => Request::Note { level: Level(r.u8()?) },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request, id::AUDIO, VERSION_MIN, VERSION, Kind::Request);

/// What changed since the last EVENTS; bit n of a mask is stream n.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Events {
    /// Whether this app is the one that is heard. Says how it is now, not whether it changed.
    pub audible: bool,
    /// Half of the ring or more came free.
    pub room: u8,
    /// The ring ran dry while more was expected: there was a gap in the sound.
    pub dry: u8,
    /// The stream ended: its last sample is out, it was dry for `STARVED_MS`, or it was an effect in the background.
    pub ended: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Info {
        /// There is a sound output; without it OPEN answers ENODEV.
        present: bool,
        audible: bool,
        /// Streams this connection can still open.
        free: u8,
    },
    /// `block`: the message carries the handle of the connection's shared memory (its first stream).
    Opened {
        stream: u8,
        block: bool,
    },
    Started,
    Stopped,
    VolumeSet,
    Events(Events),
    Closed,
    Noted,
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info { .. } => op::INFO,
            Reply::Opened { .. } => op::OPEN,
            Reply::Started => op::START,
            Reply::Stopped => op::STOP,
            Reply::VolumeSet => op::VOLUME,
            Reply::Events(_) => op::EVENTS,
            Reply::Closed => op::CLOSE,
            Reply::Noted => op::NOTE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info { present, audible, free } => {
                w.bool(present)?;
                w.bool(audible)?;
                if usize::from(free) > STREAMS {
                    return Err(WireError::BadValue);
                }
                w.u8(free)
            }
            Reply::Opened { stream, block } => {
                w.u8(stream_ok(stream)?)?;
                w.bool(block)
            }
            Reply::Events(e) => {
                w.bool(e.audible)?;
                w.u8(mask_ok(e.room)?)?;
                w.u8(mask_ok(e.dry)?)?;
                w.u8(mask_ok(e.ended)?)
            }
            Reply::Started | Reply::Stopped | Reply::VolumeSet | Reply::Closed | Reply::Noted => Ok(()),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match op {
            op::INFO => {
                let (present, audible, free) = (r.bool()?, r.bool()?, r.u8()?);
                if usize::from(free) > STREAMS {
                    return Err(WireError::BadValue);
                }
                Reply::Info { present, audible, free }
            }
            op::OPEN => Reply::Opened { stream: stream_ok(r.u8()?)?, block: r.bool()? },
            op::START => Reply::Started,
            op::STOP => Reply::Stopped,
            op::VOLUME => Reply::VolumeSet,
            op::EVENTS => Reply::Events(Events {
                audible: r.bool()?,
                room: mask_ok(r.u8()?)?,
                dry: mask_ok(r.u8()?)?,
                ended: mask_ok(r.u8()?)?,
            }),
            op::CLOSE => Reply::Closed,
            op::NOTE => Reply::Noted,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply, id::AUDIO, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Info,
                Request::Open { rate: RATE_MIN, volume: 0 },
                Request::Open { rate: 22_050, volume: 40 },
                Request::Open { rate: RATE_MAX, volume: VOLUME_MAX },
                Request::Start { stream: 0, last: false },
                Request::Start { stream: STREAMS as u8 - 1, last: true },
                Request::Stop { stream: 2 },
                Request::Volume { stream: 1, volume: 50 },
                Request::Events,
                Request::Close { stream: 3 },
                Request::Note { level: Level::NORMAL },
            ]
        );
        assert!((op::INFO..=op::NOTE).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[
                Reply::Info { present: true, audible: false, free: STREAMS as u8 },
                Reply::Opened { stream: 0, block: true },
                Reply::Opened { stream: 6, block: false },
                Reply::Started,
                Reply::Stopped,
                Reply::VolumeSet,
                Reply::Events(Events::default()),
                Reply::Events(Events { audible: true, room: MASK, dry: 1, ended: 4 }),
                Reply::Closed,
                Reply::Noted,
            ]
        );
        assert!((op::INFO..=op::NOTE).all(|o| ops[o as usize]));
    }

    #[test]
    fn only_the_system_asks_for_the_tone_of_a_notice() {
        use crate::manifest::{cap, op_needs, permits};
        assert_eq!(op_needs(id::AUDIO, op::NOTE), cap::NOTICES);
        assert!(permits(cap::SD_CEILING, id::AUDIO, op::NOTE, None).is_err());
        assert!((op::INFO..=op::CLOSE).all(|o| op_needs(id::AUDIO, o) == 0), "sound needs no capability");
    }

    #[test]
    fn values_out_of_range_are_refused_on_both_sides() {
        let mut buf = [0u8; 16];
        let bad = [
            Request::Open { rate: RATE_MIN - 1, volume: 1 },
            Request::Open { rate: RATE_MAX + 1, volume: 1 },
            Request::Open { rate: RATE_MIN, volume: VOLUME_MAX + 1 },
            Request::Volume { stream: 0, volume: 255 },
            Request::Start { stream: STREAMS as u8, last: false },
            Request::Stop { stream: 255 },
            Request::Close { stream: STREAMS as u8 },
        ];
        for r in bad {
            assert_eq!(r.put_body(&mut Writer::new(&mut buf)), Err(WireError::BadValue), "{r:?}");
        }
        assert_eq!(Request::get_body(op::STOP, &mut Reader::new(&[STREAMS as u8])), Err(WireError::BadValue));
        let mask = Reply::Events(Events { room: 1 << STREAMS, ..Events::default() });
        assert_eq!(mask.put_body(&mut Writer::new(&mut buf)), Err(WireError::BadValue));
    }

    fn memory() -> Vec<u32> {
        vec![0; BLOCK_BYTES / 4]
    }
    fn block(m: &mut Vec<u32>) -> Block<'_> {
        // SAFETY: the vector is a whole block, 4-aligned, and borrowed for as long as the view lives.
        unsafe { Block::from_raw(m.as_mut_ptr().cast()) }
    }

    #[test]
    fn a_ring_takes_what_fits_and_gives_it_back_in_order() {
        let mut m = memory();
        let r = block(&mut m).ring(2).unwrap();
        let s: Vec<i16> = (0..RING_FRAMES as i16 + 10).collect();
        assert_eq!((r.room(), r.push(&s)), (RING_FRAMES, RING_FRAMES));
        assert_eq!((r.room(), r.push(&s)), (0, 0));
        r.publish(100, true);
        assert!(r.playing());
        assert_eq!((r.room(), r.push(&[-7; 200])), (100, 100));
        // the counts go round the end of the ring
        assert_eq!((r.sample(100), r.sample(RING_FRAMES as u32 - 1)), (100, RING_FRAMES as i16 - 1));
        assert_eq!((r.sample(RING_FRAMES as u32), r.sample(RING_FRAMES as u32 + 99)), (-7, -7));
        assert_eq!(r.queued(RING_FRAMES as u32), 100);
    }

    #[test]
    fn the_counts_may_wrap() {
        let mut m = memory();
        let r = block(&mut m).ring(0).unwrap();
        r.written.store(u32::MAX - 1, Ordering::Relaxed);
        r.publish(u32::MAX - 1, false);
        assert_eq!(r.push(&[1, 2, 3, 4]), 4);
        assert_eq!((r.written(), r.queued(u32::MAX - 1), r.room()), (2, 4, RING_FRAMES - 4));
        assert_eq!([r.sample(u32::MAX - 1), r.sample(u32::MAX), r.sample(0), r.sample(1)], [1, 2, 3, 4]);
    }

    #[test]
    fn a_count_that_makes_no_sense_is_a_full_ring_at_most() {
        let mut m = memory();
        let r = block(&mut m).ring(0).unwrap();
        for w in [RING_FRAMES as u32 + 1, u32::MAX, 1 << 31] {
            r.written.store(w, Ordering::Relaxed);
            assert_eq!((r.queued(0), r.room()), (RING_FRAMES, 0));
        }
    }

    #[test]
    fn the_rings_lie_apart_and_there_is_none_past_the_last() {
        let mut m = memory();
        let b = block(&mut m);
        for i in 0..STREAMS as u8 {
            let r = b.ring(i).unwrap();
            assert_eq!(r.push(&[i16::from(i) + 1; RING_FRAMES]), RING_FRAMES);
            r.publish(0, i % 2 == 0);
        }
        for i in 0..STREAMS as u8 {
            let r = b.ring(i).unwrap();
            assert!((0..RING_FRAMES as u32).all(|k| r.sample(k) == i16::from(i) + 1), "ring {i}");
            assert_eq!((r.room(), r.playing()), (0, i % 2 == 0));
        }
        assert!(b.ring(STREAMS as u8).is_none() && b.ring(255).is_none());
    }
}
