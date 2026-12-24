//! The Lichen v3 app SDK (#627): a no_std runtime (entry, exit, panic, heap), safe wrappers over the syscalls of
//! `lichen-abi` and typed clients of the fs, gfx, input and system services.
//!
//! Layers, bottom up:
//! - `os`: the `Os` trait, the seam between the SDK and the kernel. `Sys` is the real `ecall` path; `mock::MockOs`
//!   (feature `mock`, always in the SDK's own tests) is a scripted kernel for host tests.
//! - `handle`: owned, typed capability handles (notification, timer, shared memory, endpoint) that close on drop.
//! - `events`, `time`: notification bits, timers, sleeping.
//! - `utc`: the wall clock's userspace half: validity for a purpose, calendar dates, time zones.
//! - `client`, `audio`, `fs`, `gfx`, `input`, `net`, `proc`, `random`, `secret`, `system`, `log`: the service protocols of `lichen_abi::svc`.
//! - `rt`, `heap`: `entry!`, the panic handler and the SBRK-backed global allocator (target only).
//!
//! Everything that crosses the kernel boundary goes through `Os`, so the descriptor building is unit-tested as pure
//! code and the real `ecall` glue (`os::Sys`) is the only part with compile coverage alone.
#![no_std]
#[cfg(any(test, feature = "mock"))]
extern crate std;

pub use lichen_abi as abi;

pub mod apps;
pub mod audio;
pub mod client;
pub mod events;
pub mod fs;
pub mod gfx;
pub mod handle;
#[cfg(feature = "heap")]
pub mod heap;
pub mod input;
pub mod log;
pub mod lora;
pub mod manifest;
#[cfg(any(test, feature = "mock"))]
pub mod mock;
pub mod net;
pub mod notices;
pub mod os;
pub mod pkginstall;
pub mod proc;
pub mod random;
pub mod rt;
pub mod secret;
pub mod sensor;
pub mod sntp;
pub mod system;
pub mod time;
pub mod updater;
pub mod utc;

pub use os::{Error, Os, Result, Sys};
