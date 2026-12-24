//! The audio system service's core (#874): `mixer` turns streams of any rate into the one output rate, `service` keeps the
//! clients and their streams and answers the protocol (`lichen_abi::svc::audio`), `player` feeds the kernel's sound output
//! (`lichen_abi::svc::sndout`). Everything here runs on the host; the U-mode process around it (`apps/audio-svc`) is the IPC
//! loop, the shared-memory calls and the calls to the kernel.
#![no_std]
#[cfg(test)]
extern crate std;

pub mod mixer;
pub mod player;
pub mod service;
pub mod tone;

pub use service::{Caller, Mem, Service, MAPPED, PART};
