//! The installed apps page (#863, #864): what is installed, what each may use, and Remove. A library so that whichever
//! core app has room hosts it (the Updater does). Logic is `no_std` and host-tested over a `Platform` seam.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod platform;
pub mod screen;
pub mod text;

pub use platform::{App, Platform, SdkPlatform};
pub use screen::{AppsScreen, Frame};
