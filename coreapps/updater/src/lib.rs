//! Updater, the core app that shows where the badge stands and installs a signed update (#640, #861): the running
//! slot and version, whether this start is confirmed or on trial, the other slot, the next start, the C6 pair and the
//! state of an install, over the system service's updater ops. It installs the P4 image and its C6 pair from the SD
//! card: three files in `/update/` (the signed manifest, the P4 image, the C6 bundle). The kernel verifies and writes;
//! a refusal is shown with its reason and what to do next, never swallowed. Logic is `no_std` and host-tested over a
//! `Platform` seam; a service that does not answer reads "unavailable".
#![cfg_attr(not(test), no_std)]

pub mod platform;
pub mod screen;
pub mod text;

pub use platform::{Platform, SdkPlatform};
pub use screen::Updater;
