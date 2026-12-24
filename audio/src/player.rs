//! Between the mixer and the kernel's sound output (#874, `lichen_abi::svc::sndout`): when the output is started, which block
//! goes to it next, and when it is stopped again. The process calls `pass` after every wake and then waits as long as that says.
//!
//! - **Silence costs nothing:** with nothing to play the output is stopped and the process sleeps until somebody asks for
//!   something.
//! - **One block at a time.** The block in this process's memory is the kernel's from its number on until the kernel says
//!   that it is taken; only then the next one is mixed into it.
//! - **A sound goes on without an output.** When the kernel refuses to play (the output failed), the blocks are mixed at
//!   their own pace and dropped, so an app that waits for the end of its sound still gets there.
use crate::service::{Mem, Service, PART};
use lichen_abi::svc::sndout::{next_seq, Block, Status, RATE, SAMPLES};

/// How long the kernel is waited for before it is asked again without its signal, microseconds. A block is taken within
/// 10 ms; the longest known pause of core 0 is about 0.8 s, and asking in between does no harm.
const ASK_AGAIN_US: u32 = 100_000;
/// How long one block sounds.
const BLOCK_US: u32 = SAMPLES as u32 * 1000 / (RATE / 1000);
/// Blocks of a sound long enough to say something about in the log: five seconds.
const LONG: u32 = 5_000_000 / BLOCK_US;
const _: () = assert!(SAMPLES.is_multiple_of(PART));

/// The kernel's sound output, and the block it copies from.
pub trait Output {
    fn status(&mut self) -> Result<Status, isize>;
    /// START with the address of `block`.
    fn start(&mut self) -> Result<(), isize>;
    fn stop(&mut self) -> Result<(), isize>;
    fn block(&mut self) -> &mut Block;
}

/// What woke the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Woke {
    /// The kernel's signal, or the time `pass` gave is over.
    Output,
    /// Something else: a client.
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
    /// There is something to play and the kernel does not play it.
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
}

impl Default for Player {
    fn default() -> Self {
        Player::new()
    }
}

impl Player {
    pub const fn new() -> Player {
        Player { state: State::Off, blind: true, blocks: 0, late_before: 0, late: 0, played: None }
    }

    /// One pass: hear what the kernel has to say, then give it the next block if it is time for one.
    pub fn pass<M: Mem>(&mut self, svc: &mut Service<M>, out: &mut impl Output, woke: Woke) -> Wait {
        if self.blind || woke == Woke::Output {
            self.ask(svc, out);
        }
        match self.state {
            State::On { ours: false, .. } => return Wait::Micros(ASK_AGAIN_US),
            // paced by the time alone: a client that asks something does not make the sound go faster
            State::Unheard if woke == Woke::Other => return Wait::Micros(BLOCK_US),
            _ => {}
        }
        if !svc.active() {
            self.end(out);
            return if self.blind { Wait::Micros(ASK_AGAIN_US) } else { Wait::Forever };
        }
        if !matches!(self.state, State::On { .. }) {
            self.begin(out);
        }
        for part in out.block().begin().as_chunks_mut::<PART>().0 {
            svc.render(part);
        }
        let State::On { seq, .. } = self.state else { return Wait::Micros(BLOCK_US) };
        let seq = next_seq(seq);
        out.block().publish(seq);
        self.state = State::On { seq, ours: false };
        self.blocks = self.blocks.saturating_add(1);
        Wait::Micros(ASK_AGAIN_US)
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
