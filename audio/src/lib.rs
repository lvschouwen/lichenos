//! The audio system service's core (#874): `mixer` turns streams of any rate into the one output rate, `service` keeps the
//! clients and their streams and answers the protocol (`lichen_abi::svc::audio`). Everything here runs on the host; the
//! U-mode process around it is the IPC loop, the shared-memory calls and the calls to the kernel's sound output.
#![no_std]
#[cfg(test)]
extern crate std;

pub mod mixer;
pub mod service;

pub use service::{Caller, Mem, Service, MAPPED, PART};
