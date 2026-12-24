//! Bluetooth on the P4 (#873): the C6 runs the controller, a host stack runs here in a process of its own, and HCI packets
//! go between them over the link's channel 5, one packet per payload in the H4 framing (`lichen_link::hci`).
//!
//! - [`transport`]: bt-hci's `Transport` over a [`Pipe`] (the link channel behind whatever the caller has), so
//!   `ExternalController` and a host on top of it work unchanged.
//! - [`session`]: the start-up (reset, version, buffer sizes) and advertising on and off, for a caller without a host stack.
//!
//! Off by default: nothing here sends by itself. The C6's policy (#638) decides whether the channel exists at all, and only
//! [`Session::advertise`] asks for a transmission.
//!
//! For the P4 the C6 is an outsider. A bad packet from it is an error, never a panic, and is not skipped or guessed at;
//! every wait of a session ends with a limit the caller sets. This library brings no clock, executor or critical section: the process
//! that hosts it does.
#![no_std]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic
    )
)]

#[cfg(test)]
extern crate std;

use core::convert::Infallible;
use embedded_io::ErrorKind;
use lichen_link::hci::HciError;

pub mod session;
pub mod transport;

pub use bt_hci;
pub use session::{Advert, Info, Session};
pub use transport::{HciTransport, Pipe, PipeError, PACKET_MAX};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Pipe(PipeError),
    /// A payload that is not one whole HCI packet, or a packet this link does not carry (SCO, ISO).
    Packet(HciError),
    /// The controller sent a command: only a host does.
    Direction,
    /// The packet is framed right and its content makes no sense, or not here.
    Content,
    /// A command that is not on the list of [`transport`] (its opcode).
    Command(u16),
    /// An answer to a command nobody here sends, or of another kind or size than that command's answer (its opcode).
    Answer(u16),
    /// The controller refused a command.
    Refused(bt_hci::param::Error),
    /// Buffer sizes no LE controller may have.
    Buffers,
    /// The controller reports a hardware error (its code).
    Hardware(u8),
    /// The caller's limit came before the controller's answer.
    Timeout,
    /// Advertising data or an interval outside the limits of [`Advert`].
    Advert,
}

impl Error {
    /// What went wrong and the byte or opcode that goes with it (0: none), for an image that has no room for `Debug`.
    pub fn reason(&self) -> (&'static str, u16) {
        match self {
            Error::Pipe(PipeError::Down) => ("no channel", 0),
            Error::Pipe(PipeError::Oversize) => ("packet too long", 0),
            Error::Packet(_) => ("bad packet", 0),
            Error::Direction => ("command from the controller", 0),
            Error::Content => ("bad content", 0),
            Error::Command(op) => ("command not known here", *op),
            Error::Answer(op) => ("bad answer", *op),
            Error::Refused(e) => ("refused", u16::from(e.to_status().into_inner())),
            Error::Buffers => ("bad buffer sizes", 0),
            Error::Hardware(code) => ("hardware error", u16::from(*code)),
            Error::Timeout => ("timeout", 0),
            Error::Advert => ("bad advertisement", 0),
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl core::error::Error for Error {}

impl embedded_io::Error for Error {
    fn kind(&self) -> ErrorKind {
        match self {
            Error::Pipe(PipeError::Down) => ErrorKind::NotConnected,
            Error::Pipe(PipeError::Oversize) => ErrorKind::OutOfMemory,
            Error::Command(_) | Error::Advert => ErrorKind::InvalidInput,
            Error::Timeout => ErrorKind::TimedOut,
            Error::Refused(_) | Error::Hardware(_) => ErrorKind::Other,
            Error::Packet(_) | Error::Direction | Error::Content | Error::Answer(_) | Error::Buffers => {
                ErrorKind::InvalidData
            }
        }
    }
}

impl From<PipeError> for Error {
    fn from(e: PipeError) -> Self {
        Error::Pipe(e)
    }
}

impl From<HciError> for Error {
    fn from(e: HciError) -> Self {
        Error::Packet(e)
    }
}

type ReadHciError = bt_hci::ReadHciError<Infallible>;

/// `ExternalController` asks for this: it parses the events it answers itself.
impl From<ReadHciError> for Error {
    fn from(_: ReadHciError) -> Self {
        Error::Content
    }
}

impl From<bt_hci::cmd::Error<Error>> for Error {
    fn from(e: bt_hci::cmd::Error<Error>) -> Self {
        match e {
            bt_hci::cmd::Error::Hci(e) => Error::Refused(e),
            bt_hci::cmd::Error::Io(e) => e,
        }
    }
}

#[cfg(test)]
mod tests;
