//! The P4 host end of the P4 <-> C6 link over SDIO (#794). `no_std`, no alloc, no unsafe, host-tested against the C6's
//! engine crate (`lichen-c6-sdio`), so the whole path runs as on the badge except the registers.
//!
//! - [`counters`]: the slave's 12-bit token and 20-bit packet-length counters as the host keeps them.
//! - [`session`]: the resync procedure of `docs/c6-boot.md` (before EVERY HELLO), then the one `lichen_link::Link`
//!   session (`Role::Host`) over the [`Wire`] the kernel glue implements: credits from the slave's buffer ring, the
//!   diag kinds, backlight requests, heartbeat and loss, and a restart from step 1 whenever anything goes wrong.
//!
//! Nothing here waits (invariant 12): the kernel calls [`session::Session::poll`] every pass of core 0's serve loop
//! with the time, and every bus operation inside is one bounded CMD52 or CMD53 sequence.
#![no_std]
// The one exception: `Session::init_in_place` (and its two helpers), which write a multi-KB session straight into a
// static so the kernel's cold link entry needs no stack for a by-value one (stack-depth check). Everything else is safe.
#![deny(unsafe_code)]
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

pub mod counters;
pub mod session;

#[cfg(test)]
mod tests;

pub use counters::Counters;
#[cfg(feature = "bt")]
pub use session::{BtCounts, BtSlots, HCI_MAX};
#[cfg(feature = "lora")]
pub use session::{Heard, Slots};
pub use session::{HostEvent, Phase, ReqError, Session, Stats};

/// Diag channel body kinds (docs/c6-boot.md): the device sends 1 and 3, the host only 2; any other kind is refused by
/// the device and counted in its `sd_badkind`.
pub const DIAG_LINE: u8 = 1;
pub const DIAG_ECHO: u8 = 2;
pub const DIAG_ECHO_REPLY: u8 = 3;
/// Backlight bodies: request `[BL_SET, display %, keyboard %]` or `[BL_GET]`; reply `[op | BL_REPLY, status, display %,
/// keyboard %]`.
pub const BL_SET: u8 = 1;
pub const BL_GET: u8 = 2;
pub const BL_REPLY: u8 = 0x80;

/// The slave's shared registers the resync reads: register 0 is the resync counter, 4..=7 the boot generation (a u32,
/// little-endian, never 0).
pub const REG_RESYNC: u32 = 0;
pub const REG_GEN: u32 = 4;
/// Slave interrupt 0 asks for the counter resync (CONF_W7 bit 0).
pub const INTR_RESYNC: u8 = 1;

/// The bus, as the session needs it. The kernel implements it over `sdio::essl` and the SDMMC host; the tests over the
/// device engine. Every call is one bounded bus operation; an error is any failure to complete it.
pub trait Wire {
    type Err: Copy;
    /// CCCR I/O Ready (register 0x03, bit 1 = function 1), by CMD52.
    fn io_ready(&mut self) -> Result<bool, Self::Err>;
    /// Shared register `pos` (0..60), one byte by CMD52.
    fn read_conf(&mut self, pos: u32) -> Result<u8, Self::Err>;
    /// Raise slave interrupts (CONF_W7, one byte).
    fn send_slave_intr(&mut self, mask: u8) -> Result<(), Self::Err>;
    /// TOKEN_RDATA's 12-bit buffer counter: the receive buffers the slave has armed since its last reset.
    fn read_token(&mut self) -> Result<u32, Self::Err>;
    /// PKT_LEN's 20-bit byte counter: the bytes the slave has queued for the host since its last reset.
    fn read_pkt_len(&mut self) -> Result<u32, Self::Err>;
    /// One frame to the slave (one packet, one buffer).
    fn write_packet(&mut self, frame: &[u8]) -> Result<(), Self::Err>;
    /// `buf.len()` bytes of the packet the slave has queued.
    fn read_packet(&mut self, buf: &mut [u8]) -> Result<(), Self::Err>;
}
