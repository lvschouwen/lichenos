//! The C6 dev commands' pure logic (#720, C0 of the C6 design): the `c6 ...` console grammar, the refusals, and
//! whether a ROM session ends with the C6 released or held. The kernel's `c6` module (feature `c6-dev`, a flashed dev
//! image, never prod; check.sh keeps its symbols and texts out of every other image) glues it to UART0, UART1, the
//! C6's strap and EN lines, the P4's `c6img` partition and the SDIO host; the ROM protocol itself is `c6rom` (#719).
//!
//! Nothing here is referenced by prod: the `c6` verbs are not `console::Command`s, so prod's console grammar, its
//! `help` text and its image do not change.
//!
//! # Console grammar (local UART only, c6-dev image only)
//! A line starting with `c6 ` is a c6 command; its reply follows the #660 reply format (records `tag key=value ...`,
//! then exactly one `ok` or `err reason=<token>`). A ROM job prints `c6prog` records while it runs, the C6's boot log
//! as `c6log` lines after it, and its record and terminator last.
//!
//! ```text
//! c6 info          c6info chip=<n> flags=0x.. crypt=<n> secure_boot=<0|1> flash_crypt=<0|1> secure_download=<0|1>
//!                         api=<n> magic=0x.. dark_ms=<n>
//!                  c6read head=<hex> rom_md5_4k=<hex> p4_md5_4k=<hex> match=<0|1>
//! c6 write c6img   c6write parts=<n> baud=<n> label=<s> dark_ms=<n>   (or c6fail op=write ... held=rom)
//!                  a try that leaves the C6 dirty prints c6retry op=write try=<n> reason=<s> phase=<s> and writes
//!                  again, at most WRITE_TRIES times in all
//! c6 status        c6status busy=<0|1> job=<s> phase=<s> c6=<running|rom|dirty> dark_ms=<n> log_dropped=<n>
//! c6 sdio          c6sdio init=<ok|token> manfid=<0x....|-> card=<0x....|-> width=<1|4|-> hs=<0|1> hz=<n>
//!                         rca=<n> cccr=<n> pll_cal_end=<0|1>
//! ```
mod cmd;
mod policy;

pub use cmd::{is_c6, parse, C6Cmd, ParseError, LOG_MAX_S};
pub use policy::{
    after_rom, check, end_rom, retry_write, write_baud, C6State, EndAction, State, WRITE_BAUD, WRITE_TRIES,
};

#[cfg(test)]
mod tests;
