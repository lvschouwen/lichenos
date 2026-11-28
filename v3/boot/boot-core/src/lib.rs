//! Chip-independent core of the Lichen v3 boot stage (#615). `no_std`, no heap, no `core::fmt` (the stage has to fit
//! the 24 KB the ROM reads from flash), host-tested with proptest. The chip crate supplies the three things that touch
//! hardware: a `FlashRead`, a `Console` and a watchdog tick.
//!
//! Feature `loader` (default) is the stage's image path: ESP image verify, the partition table, staging and the jump.
//! Without it (the kernel's view) the crate is the shared contract only: the flash layout, bootstate and BootInfo.
//!
//! Invariants: nothing in here writes flash or touches the eFuse controller; a flash read is the only I/O.
#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "loader")]
pub mod boot;
pub mod bootinfo;
pub mod bootstate;
pub mod console;
pub mod crc;
pub mod flash;
#[cfg(feature = "loader")]
pub mod handoff;
#[cfg(feature = "loader")]
pub mod image;
pub mod layout;
pub mod mem;
#[cfg(feature = "loader")]
pub mod otadata;
#[cfg(feature = "loader")]
pub mod partition;
#[cfg(feature = "loader")]
pub mod proof;
pub mod select;

#[cfg(test)]
extern crate std;
#[cfg(all(test, feature = "loader"))]
mod testutil;
