//! The C6's SDIO slave logic (#736): everything about the P4 <-> C6 link that needs no register. `no_std`, no unsafe,
//! host-tested; the kernel's `sdio.rs` owns the registers, the DMA descriptors and the interrupt, and moves buffers
//! between the hardware and [`engine::Engine`].
//!
//! - [`pool`]: buffer ownership (free / software / DMA) with checked moves.
//! - [`psave`]: when the Wi-Fi radio sleeps between beacons (#991).
//! - [`rx`], [`tx`]: the two directions' queues and the slave's token and packet-length counters.
//! - [`engine`]: `lichen_link::Link` as the device end, the channels served (control, diag, backlight), credits as
//!   backpressure, priority, host-loss handling.
//! - [`attempt`]: when the radio thread gives up a join or a scan that runs (#638).
//! - [`scanlist`]: which networks of a scan the host gets, strongest first (#871).
//! - `ble` (feature `ble`): when the Bluetooth controller runs, and what of the host's HCI reaches it (#873).
//! - [`station`]: the Wi-Fi station's policy (#770): join, leave, backoff, what to report.
//! - [`txpower`]: the Wi-Fi TX power ladder (#770).
//! - [`stats`]: the counters directive §7 asks for.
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

pub mod attempt;
pub mod backlight;
#[cfg(feature = "ble")]
pub mod ble;
pub mod country;
pub mod engine;
pub mod fifo;
pub mod lora;
pub mod pace;
pub mod pool;
pub mod psave;
pub mod rx;
pub mod scanlist;
pub mod station;
pub mod stats;
pub mod sx1262;
pub mod tx;
pub mod txpower;
pub mod wish;

#[cfg(test)]
mod tests;
