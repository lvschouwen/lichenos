//! Sound (audio, service 12, #874): streams of 16-bit mono samples at the app's own rate, mixed by the audio service.
//!
//! `Sounds` is for a game or a tool that wants a beep: it plays short effects and loops, makes simple tones itself, and is
//! silent instead of failing when there is no sound. `Audio` is the layer below, for an app that makes its own samples:
//! `open` a stream, `write` samples whenever there is room, `finish` or `stop`.
//!
//! **Sound is optional.** A badge or an image without it answers `Error::NOENT` (no service) or `Error::NODEV` (no output),
//! and an app goes on without. Name `id::AUDIO` in the manifest's services.
//!
//! **Only the app in front is heard.** A stream fades out and is held while the app is not in front, and goes on where it
//! was; one that was `finish`ed (an effect) is dropped instead.
use crate::abi::calls::prot;
use crate::abi::err;
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::audio::{self as wire, Block, Reply, Request, Ring, BLOCK_BYTES, STREAMS};
use crate::abi::svc::id;
use crate::client::Client;
use crate::events::{fired, Hub};
use crate::handle::{Handle, Shm};
use crate::os::{Error, Os, Result, Sys};

mod sounds;
mod synth;

#[cfg(any(test, feature = "mock"))]
pub mod mock;
#[cfg(test)]
mod tests;

pub use crate::abi::svc::audio::{RATE_MAX, RATE_MIN, RATE_OUT, RING_FRAMES, VOLUME_MAX};
pub use sounds::{Playing, Sounds};
pub use synth::{Sound, Tone, Wave, SYNTH_RATE};

/// What the service says about the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// There is a sound output; without it `open` answers `Error::NODEV`.
    pub present: bool,
    /// This app is the one that is heard.
    pub audible: bool,
    /// Streams this app can still open.
    pub free: u8,
}

/// An open stream of an `Audio`. It belongs to the connection that opened it: when the service was started again, every
/// call with it answers `Error::BADF`, and the app opens a new one.
#[derive(Debug, PartialEq, Eq)]
pub struct Stream {
    slot: u8,
    epoch: u32,
}

/// What changed since the last `Audio::events`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Events {
    wire: wire::Events,
    epoch: u32,
}

impl Events {
    /// Whether this app is heard now.
    pub fn audible(&self) -> bool {
        self.wire.audible
    }
    fn has(&self, mask: u8, s: &Stream) -> bool {
        s.epoch == self.epoch && mask >> s.slot & 1 != 0
    }
    /// Half of the stream's ring or more came free: write.
    pub fn room(&self, s: &Stream) -> bool {
        self.has(self.wire.room, s)
    }
    /// The stream ran dry: there was a gap in the sound.
    pub fn dry(&self, s: &Stream) -> bool {
        self.has(self.wire.dry, s)
    }
    /// The stream ended. It is still open: `write` starts it again.
    pub fn ended(&self, s: &Stream) -> bool {
        self.has(self.wire.ended, s)
    }
}

#[derive(Debug)]
pub struct Audio<O: Os = Sys> {
    c: Client<O>,
    bit: Option<u32>,
    /// The rings, from the first `open` on.
    block: Option<Shm<O>>,
    /// Counts the blocks, so a stream of an old one is known.
    epoch: u32,
}

impl<O: Os> Audio<O> {
    /// A connection without events: the app looks at `room` itself.
    pub fn connect(os: O) -> Result<Self> {
        Ok(Audio { c: Client::connect(os, id::AUDIO, None)?, bit: None, block: None, epoch: 0 })
    }
    /// A connection that raises a bit of `hub` when `events` has something to tell (`ready`).
    pub fn connect_with(os: O, hub: &mut Hub<O>) -> Result<Self> {
        let (c, bit) = Client::connect_with(os, id::AUDIO, hub)?;
        Ok(Audio { c, bit: Some(bit), block: None, epoch: 0 })
    }
    /// Whether `bits` (from `Hub::wait`) say that there are events.
    pub fn ready(&self, bits: u32) -> bool {
        self.bit.is_some_and(|b| fired(bits, b))
    }

    #[inline(always)]
    fn call(&mut self, req: &Request) -> Result<Reply> {
        let r = self.c.call_plain::<_, Reply>(req, &mut [0; MSG_MAX]);
        self.keep_up();
        r
    }

    /// The connection was lost: the block of the service that ended is given back now, not at the next `open`, and its
    /// streams are no longer known.
    #[inline(never)]
    fn keep_up(&mut self) {
        if !self.c.is_connected() && self.block.take().is_some() {
            self.epoch = self.epoch.wrapping_add(1);
        }
    }

    pub fn info(&mut self) -> Result<Info> {
        match self.call(&Request::Info)? {
            Reply::Info { present, audible, free } => Ok(Info { present, audible, free }),
            _ => Err(Error::PROTO),
        }
    }

    /// A stream of `rate` samples a second (`RATE_MIN..=RATE_MAX`) at `volume` (0..=`VOLUME_MAX`). It is silent until the
    /// first `write`. `Error::NODEV`: no sound here. `Error::NOSPC`: too many streams.
    pub fn open(&mut self, rate: u32, volume: u8) -> Result<Stream> {
        if !(RATE_MIN..=RATE_MAX).contains(&rate) || volume > VOLUME_MAX {
            return Err(Error::INVAL);
        }
        let mut buf = [0; MSG_MAX];
        let r = self.c.call::<_, Reply>(&Request::Open { rate, volume }, &mut buf);
        self.keep_up();
        let (rep, r) = r?;
        let handle = Handle::from_received(self.c.os(), &r)?;
        let Reply::Opened { stream: slot, block } = rep else { return Err(Error::PROTO) };
        if block {
            // SAFETY: the service made the object with this size (`BLOCK_BYTES`), and `Shm::map` checks it again.
            self.block = Some(unsafe { Shm::from_handle(handle.ok_or(Error::PROTO)?, BLOCK_BYTES) });
            self.epoch = self.epoch.wrapping_add(1);
        } else if self.block.is_none() {
            return Err(Error::PROTO);
        }
        Ok(Stream { slot, epoch: self.epoch })
    }

    /// Runs `f` on the rings, mapped for that long.
    fn rings<R>(&mut self, f: impl FnOnce(Block<'_>) -> R) -> Result<R> {
        let mut map = self.block.as_mut().ok_or(Error::BADF)?.map(prot::ALL)?;
        let base = map.as_mut_slice().as_mut_ptr();
        // SAFETY: `map` is a writable view of BLOCK_BYTES bytes at a page boundary (`Shm::map` refuses less), the only one in
        // this process, and it outlives `f`; the slice it came from is not used again.
        Ok(f(unsafe { Block::from_raw(base) }))
    }

    fn ring<R>(&mut self, s: &Stream, f: impl FnOnce(&Ring<'_>) -> R) -> Result<R> {
        if s.epoch != self.epoch {
            return Err(Error::BADF);
        }
        self.rings(|b| b.ring(s.slot).map(|r| f(&r)))?.ok_or(Error::BADF)
    }

    /// Samples `write` would take now.
    pub fn room(&mut self, s: &Stream) -> Result<usize> {
        self.ring(s, |r| r.room())
    }

    /// Queues as many of `samples` as fit and returns how many; starts the stream when it does not play. No call to the
    /// service while it plays. Keep it fed: the ring holds `RING_FRAMES` samples, and `Events::room` tells when half is free.
    pub fn write(&mut self, s: &Stream, samples: &[i16]) -> Result<usize> {
        let (n, start) = self.ring(s, |r| (r.push(samples), !r.playing() && r.room() < RING_FRAMES))?;
        if start {
            self.start(s, false)?;
        }
        Ok(n)
    }

    /// No more comes: the stream ends with the last sample written.
    pub fn finish(&mut self, s: &Stream) -> Result<()> {
        self.start(s, true)
    }

    fn start(&mut self, s: &Stream, last: bool) -> Result<()> {
        match self.call(&Request::Start { stream: self.slot(s)?, last })? {
            Reply::Started => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    fn slot(&self, s: &Stream) -> Result<u8> {
        if s.epoch == self.epoch {
            Ok(s.slot)
        } else {
            Err(Error::BADF)
        }
    }

    /// Ends the stream now and drops what is queued.
    pub fn stop(&mut self, s: &Stream) -> Result<()> {
        match self.call(&Request::Stop { stream: self.slot(s)? })? {
            Reply::Stopped => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// Changes the stream's volume (0..=`VOLUME_MAX`), without a click.
    pub fn set_volume(&mut self, s: &Stream, volume: u8) -> Result<()> {
        if volume > VOLUME_MAX {
            return Err(Error::INVAL);
        }
        match self.call(&Request::Volume { stream: self.slot(s)?, volume })? {
            Reply::VolumeSet => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// What changed since the last call: after `ready`, one call tells all of it.
    pub fn events(&mut self) -> Result<Events> {
        match self.call(&Request::Events)? {
            Reply::Events(wire) => Ok(Events { wire, epoch: self.epoch }),
            _ => Err(Error::PROTO),
        }
    }

    /// Gives the stream back. What still sounds dies away.
    pub fn close(&mut self, s: Stream) -> Result<()> {
        match self.call(&Request::Close { stream: self.slot(&s)? })? {
            Reply::Closed => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

/// Whether `e` says that this badge has no sound at all, so asking again is no use.
const fn no_output(e: Error) -> bool {
    matches!(e.0, err::ENODEV | err::EPERM | err::ENOTSUP)
}

const _: () = assert!(STREAMS <= 8);
