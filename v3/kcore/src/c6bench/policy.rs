//! What the c6 commands may do in which state, and whether the C6 is released after a ROM session.
//!
//! - One job at a time (a ROM job, the bundle check before a write, the SDIO bring-up); while one runs only `c6 status`
//!   is answered.
//! - A C6 whose write did not verify (`Dirty`) is never released, by any command: only a write that verifies
//!   releases it (#642: a write window ends in the ROM, re-written, never released half-written). `c6 sdio` resets
//!   the C6 into its own flash, so it is refused on a dirty C6.
use super::cmd::C6Cmd;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum C6State {
    /// Running its own flash (released).
    Running,
    /// Held in the ROM loader with a flash that is whole (nothing written, or a write that verified).
    Rom,
    /// A write started and did not verify: held in the ROM, never released onto that flash.
    Dirty,
}
impl C6State {
    pub const fn name(self) -> &'static str {
        match self {
            C6State::Running => "running",
            C6State::Rom => "rom",
            C6State::Dirty => "dirty",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub busy: bool,
    pub c6: C6State,
}

impl State {
    pub const fn new() -> State {
        State { busy: false, c6: C6State::Running }
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// May `cmd` run now? The reason token if not.
pub fn check(cmd: &C6Cmd, s: &State) -> Result<(), &'static str> {
    match cmd {
        C6Cmd::Status => Ok(()),
        _ if s.busy => Err("busy"),
        C6Cmd::Sdio if s.c6 == C6State::Dirty => Err("c6_dirty"),
        _ => Ok(()),
    }
}

/// How many times one `c6 write c6img` writes the bundle while the C6 stays dirty (owner decision 2026-12-07).
pub const WRITE_TRIES: u8 = 3;

/// After write try `tries` (counting from 1) failed and left the C6 `after`: write again? Only a dirty C6 is written
/// again (one whose flash is whole, a write refused before its first erase, needs no retry), and at most `WRITE_TRIES`
/// times; after the last one the C6 stays held in its ROM loader and the command fails.
pub fn retry_write(after: C6State, tries: u8) -> bool {
    after == C6State::Dirty && tries < WRITE_TRIES
}

/// The C6 after a ROM job: `Running` means release it (reset into its own flash), `Dirty` hold it in the ROM loader.
/// Its flash is whole again only after a write job (`writes`) that succeeded; a job that wrote (`job_dirty`: a
/// FLASH_BEGIN went out and did not verify) leaves it dirty; any other job, including a write that failed before its
/// first FLASH_BEGIN, leaves it as it was. So a dirty C6 is never released by `c6 info`, a failed sync or a refused
/// part.
pub fn after_rom(prev: C6State, writes: bool, ok: bool, job_dirty: bool) -> C6State {
    let whole = if job_dirty {
        false
    } else if writes && ok {
        true
    } else {
        prev != C6State::Dirty
    };
    if whole {
        C6State::Running
    } else {
        C6State::Dirty
    }
}
