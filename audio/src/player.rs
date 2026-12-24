//! Between the mixer and the kernel's sound output (#874, `lichen_abi::svc::sndout`): when the output is started, which block
//! goes to it next, and when it is stopped again. The process calls `pass` after every wake and then waits as long as that says.
//!
//! - **Silence costs nothing:** with nothing to play the output is stopped and the process sleeps until somebody asks for
//!   something.
//! - **One block at a time.** The block in this process's memory is the kernel's from its number on until the kernel says
//!   that it is taken; only then the next one is mixed into it.
//! - **A sound goes on without an output.** When the kernel refuses to play (the output failed), the blocks are mixed at
//!   their own pace and dropped, so an app that waits for the end of its sound still gets there. The same at volume 0.
//! - **The volume is the person's** (`audio.volume`): read when a sound starts and about once a second while one plays, so
//!   turning it in Settings is heard at once and nothing asks while it is silent. Until it was read once, nothing is heard.
use crate::service::{Mem, Service, PART};
use lichen_abi::svc::audio::VOLUME_MAX;
use lichen_abi::svc::sndout::{next_seq, Block, Status, RATE, SAMPLES};

/// How long the kernel is waited for before it is asked again without its signal, microseconds. A block is taken within
/// 10 ms; the longest known pause of core 0 is about 0.8 s, and asking in between does no harm.
const ASK_AGAIN_US: u32 = 100_000;
/// How long one block sounds.
const BLOCK_US: u32 = SAMPLES as u32 * 1000 / (RATE / 1000);
/// Blocks of a sound long enough to say something about in the log: five seconds.
const LONG: u32 = 5_000_000 / BLOCK_US;
const _: () = assert!(SAMPLES.is_multiple_of(PART));
/// Blocks from one look at the volume to the next: a second, and a tenth of one when there was no answer.
const VOLUME_EVERY: u32 = 1_000_000 / BLOCK_US;
const VOLUME_AGAIN: u32 = VOLUME_EVERY / 10;
/// The setting that holds the volume, and what it is when nobody has set it: half, which is a quarter of the level (-12 dB).
pub const KEY_VOLUME: &str = "audio.volume";
pub const VOLUME_DEFAULT: u8 = 50;

/// The volume the setting's value means; None: never set. Anything but a percentage counts as never set.
pub fn volume(stored: Option<&[u8]>) -> u8 {
    let number = |v: &[u8]| core::str::from_utf8(v.trim_ascii()).ok()?.parse::<u8>().ok();
    stored.and_then(number).filter(|v| *v <= VOLUME_MAX).unwrap_or(VOLUME_DEFAULT)
}

/// The kernel's sound output, the block it copies from, and the person's volume for it.
pub trait Output {
    /// What the setting holds now (`volume`); None when the kernel did not say.
    fn volume(&mut self) -> Option<u8>;
    fn status(&mut self) -> Result<Status, isize>;
    /// START with the address of `block`.
    fn start(&mut self) -> Result<(), isize>;
    fn stop(&mut self) -> Result<(), isize>;
    fn block(&mut self) -> &mut Block;
    /// Microseconds since boot.
    fn now(&mut self) -> u64;
}

/// What woke the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Woke {
    /// The kernel's signal.
    Output,
    /// Something else: a client, or time that is over (`pass` looks at the clock itself).
    Other,
}

/// How long the process may sleep now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// Until something happens.
    Forever,
    Micros(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Off,
    /// START is in force. Block `seq` is the last one published (0: none yet); `ours`: the kernel is done with it.
    On {
        seq: u32,
        ours: bool,
    },
    /// There is something to play and the kernel does not play it, or the volume is 0.
    Unheard,
}

/// A sound that has ended, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Played {
    pub ms: u32,
    /// How often the output ran out of blocks meanwhile.
    pub late: u32,
}

pub struct Player {
    state: State,
    /// The kernel did not answer the last STATUS: there is something it may have said that we do not know.
    blind: bool,
    /// Blocks since START, and the kernel's count of late ones then and now.
    blocks: u32,
    late_before: u32,
    late: u32,
    played: Option<Played>,
    /// Blocks until the volume is read again.
    volume_in: u32,
    /// When the time that `pass` gave last is over. It holds across the wakes in between: clients that ask often must not
    /// put off the next block.
    due: Option<u64>,
}

impl Default for Player {
    fn default() -> Self {
        Player::new()
    }
}

impl Player {
    pub const fn new() -> Player {
        Player {
            state: State::Off,
            blind: true,
            blocks: 0,
            late_before: 0,
            late: 0,
            played: None,
            volume_in: 0,
            due: None,
        }
    }

    /// One pass: hear what the kernel has to say, then give it the next block if it is time for one.
    pub fn pass<M: Mem>(&mut self, svc: &mut Service<M>, out: &mut impl Output, woke: Woke) -> Wait {
        let now = out.now();
        // what is left of the time given last; None: it is over
        let left = self.due.and_then(|due| due.checked_sub(now)).filter(|us| *us > 0).map(|us| Wait::Micros(us as u32));
        if self.blind || woke == Woke::Output || (self.due.is_some() && left.is_none()) {
            self.ask(svc, out);
        }
        match self.state {
            State::On { ours: false, .. } => return left.unwrap_or_else(|| self.sleep(now, ASK_AGAIN_US)),
            // paced by the time alone: a client that asks something makes the sound go neither faster nor slower
            State::Unheard => {
                if let Some(left) = left {
                    return left;
                }
            }
            _ => {}
        }
        if !svc.active() {
            self.end(out);
            self.volume_in = 0;
            if self.blind {
                return self.sleep(now, ASK_AGAIN_US);
            }
            self.due = None;
            return Wait::Forever;
        }
        let playing = matches!(self.state, State::On { .. });
        if !playing {
            self.look_at_volume(svc, out);
        }
        if svc.muted() {
            self.end(out);
            self.state = State::Unheard;
        } else if !playing {
            self.begin(out);
        }
        for part in out.block().begin().as_chunks_mut::<PART>().0 {
            svc.render(part);
        }
        let State::On { seq, .. } = self.state else { return self.sleep(now, BLOCK_US) };
        let seq = next_seq(seq);
        out.block().publish(seq);
        self.state = State::On { seq, ours: false };
        self.blocks = self.blocks.saturating_add(1);
        // after the block is out: the answer may take a moment, and the next one has a time to keep
        if playing {
            self.look_at_volume(svc, out);
        }
        self.sleep(now, ASK_AGAIN_US)
    }

    fn sleep(&mut self, now: u64, us: u32) -> Wait {
        self.due = Some(now + us as u64);
        Wait::Micros(us)
    }

    /// Once per block: reads the volume when it is time to. Without an answer the last one holds.
    fn look_at_volume<M: Mem>(&mut self, svc: &mut Service<M>, out: &mut impl Output) {
        if self.volume_in > 0 {
            self.volume_in -= 1;
            return;
        }
        self.volume_in = match out.volume() {
            Some(v) => {
                svc.set_master(v);
                VOLUME_EVERY
            }
            None => VOLUME_AGAIN,
        };
    }

    /// The sound that ended since the last call, if it was a long one or not all of it was heard.
    pub fn take_played(&mut self) -> Option<Played> {
        self.played.take()
    }

    fn ask<M: Mem>(&mut self, svc: &mut Service<M>, out: &mut impl Output) {
        let Ok(s) = out.status() else {
            self.blind = true;
            return;
        };
        self.blind = false;
        svc.set_present(s.present);
        svc.set_focus(s.focus);
        self.late = s.late;
        if let State::On { seq, ours } = &mut self.state {
            *ours = *ours || s.taken == *seq;
            if !s.present {
                // the block will never be taken
                self.end(out);
            }
        }
    }

    fn begin(&mut self, out: &mut impl Output) {
        // Before START: from then on the kernel takes the block that carries number 1, and after a sound of one block the
        // memory still does. Core 0 may look before this process goes on.
        out.block().begin();
        self.state = match out.start() {
            Ok(()) => {
                (self.blocks, self.late_before) = (0, self.late);
                State::On { seq: 0, ours: true }
            }
            Err(_) => {
                // a START of ours that is still in force would refuse every other one
                let _ = out.stop();
                State::Unheard
            }
        };
    }

    fn end(&mut self, out: &mut impl Output) {
        if matches!(self.state, State::On { .. }) {
            // nothing to do about a refusal: the next START says so again
            let _ = out.stop();
            let late = self.late.wrapping_sub(self.late_before);
            if late != 0 || self.blocks >= LONG {
                self.played = Some(Played { ms: self.blocks.saturating_mul(BLOCK_US / 1000), late });
            }
        }
        self.state = State::Off;
    }
}

#[cfg(test)]
mod tests;
