//! Chip-independent core of the Lichen v3 boot stage (#615). `no_std`, no heap, no `core::fmt` (the stage has to fit
//! the 24 KB the ROM reads from flash), host-tested with proptest. The chip crate supplies the three things that touch
//! hardware: a `FlashRead`, a `Console` and a watchdog tick.
//!
//! Feature `loader` (default) is the stage's image path: ESP image verify, the partition table, staging and the jump.
//! Without it (the kernel's view) the crate is the shared contract only: the flash layout, bootstate and BootInfo.
//!
//! Feature `writer` (the kernel only, never the stage) adds `bootstate_write`: the bootstate writer over a `FlashWrite`.
//!
//! Feature `c6img` (the kernel and the bench, #719) adds the C6 bundle format; it brings no hash crate (the caller
//! passes its SHA-256), so the kernel's view stays hash-free.
//!
//! Invariants: without `writer` nothing in here writes flash; nothing touches the eFuse controller.
#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "loader")]
pub mod boot;
pub mod bootinfo;
pub mod bootstate;
#[cfg(feature = "writer")]
pub mod bootstate_write;
#[cfg(feature = "c6img")]
pub mod c6img;
// The ESP32-C6 stage and kernel contract (#735): pure, no feature, no dependency.
pub mod c6;
pub mod c6clock;
pub mod c6flash;
// The C6 slot selector (#734): which kernel slot the stage boots.
pub mod c6sel;
// The C6 manifest a P4 kernel slot carries (#734): what its paired C6 slot must hold.
pub mod c6man;
pub mod c6xip;
pub mod console;
pub mod crashloop;
pub mod crc;
#[cfg(feature = "loader")]
pub mod esp32p4;
pub mod flash;
// The public release keys in the P4 stage (#886): the record, its place, and the owner's file it is built from.
pub mod fwkeys;
#[cfg(feature = "loader")]
pub mod handoff;
#[cfg(feature = "loader")]
pub mod image;
pub mod layout;
pub mod logstamp;
// MD5 is boot-core's own (no dependency): the stage's table check, and the kernel's check of the c6img parts (#720).
#[cfg(any(feature = "loader", feature = "c6img"))]
pub mod md5;
pub mod mem;
#[cfg(feature = "loader")]
pub mod partition;
// The PSRAM ECC registers' reset state the P4 stage writes before a jump (#917).
pub mod psramecc;
pub mod select;
// When the kernel may rewrite the other kernel slot (#640): the kernel only, like the bootstate writer.
#[cfg(feature = "writer")]
pub mod slotwrite;
pub mod stackmark;

#[cfg(test)]
extern crate std;
#[cfg(all(test, feature = "loader"))]
mod testutil;
