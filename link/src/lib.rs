//! Lichen P4 <-> C6 link protocol (#721). Shared by the P4 host and the C6 device; `no_std`, no alloc, no unsafe.
//!
//! The crate never touches hardware: frames live in buffers the transport owns. This is the trust boundary between
//! the two chips, so every decoder step refuses with a typed [`Refusal`] and counts it; nothing here panics (the
//! lints below forbid indexing, unchecked arithmetic, `unwrap`, `expect` and `panic!` outside tests).
//!
//! Layers: [`frame`] (wire header, CRC-32), [`msg`] (control-channel messages), [`link`] (handshake, sequence,
//! credits, window, heartbeat), [`sched`] (transmit priority), [`timesync`] (P4 <-> C6 clock correlation, #779), [`wifi`] (the Wi-Fi channel's bodies, #770), [`net`] (the Ethernet channel, #870). The wire format is documented in `v3/link/vectors/README.md`, next to the golden vectors
//! the tests compare byte for byte.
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

pub mod airtime;
pub mod frame;
pub mod hci;
pub mod link;
pub mod lora;
pub mod msg;
pub mod net;
pub mod sched;
pub mod timesync;
pub mod wifi;

pub use frame::{
    decode, encode, Channel, EncodeError, Frame, Header, Refusal, CAP_BT, CHANNELS, HEADER_LEN, MAX_FRAME, MAX_PAYLOAD,
    MINOR_LORA, MINOR_NET, MINOR_TIME, RADIO_CAPS, VERSION_MAJOR, VERSION_MINOR,
};
pub use link::{
    Block, Config, Counters, Established, Event, GrantError, Link, Role, Rx, SendError, State, CONTROL_RESERVE,
    MIN_FRAME,
};
pub use msg::{BtState, Control, Hello, Ident, QuiesceReason, RefuseReason};
pub use sched::{Scheduler, PRIORITY};
pub use timesync::{estimate, Reject, Sample, TimeSync};
