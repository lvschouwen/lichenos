//! Lichen network service core (#770): smoltcp behind an Ethernet-frame [`Link`].
//!
//! Dual-stack from the first release: DHCPv4 or a static address, IPv6 link-local with duplicate address
//! detection, SLAAC from router advertisements, DNS servers from DHCP, static configuration or RDNSS, A and AAAA
//! lookups, and a TCP/UDP socket table with per-owner capabilities and quotas. `no_std`, no alloc, no unsafe;
//! the caller provides the socket storage (a `static` in PSRAM in the service) and the clock.
//!
//! Scope of this crate: the logic that runs on the host. The U-mode service wiring, the SDK socket ABI and the
//! Ethernet channel of the P4 <-> C6 link are separate increments.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod dev;
mod dnsq;
mod ra;
mod socks;
mod stack;
mod types;

#[cfg(test)]
mod tests;

pub use dev::{Link, FRAME_MAX};
pub use stack::{
    empty_slots, Config, NetStack, Slots, Storage, V4Mode, DNS_SLOTS, OWNERS, SOCKET_SLOTS, TCP_BUF, TCP_SLOTS,
    UDP_BUF, UDP_SLOTS,
};
pub use types::*;

/// Scope id of IPv6 link-local destinations: the stack has exactly one interface.
pub const LINK_SCOPE: u32 = 1;
