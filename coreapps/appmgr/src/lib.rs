//! The app management pages of Settings (#863, #864): install from the card with the trust question, the installed apps (what each
//! may use, Remove) and the trusted publishers (Revoke). A library, host-tested over platform seams; Settings hosts them. Logic is `no_std` and host-tested over a `Platform` seam.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod install;
pub mod platform;
pub mod publishers;
pub mod screen;
pub mod text;

pub use install::InstallScreen;
pub use platform::{App, Installer, Platform, SdkPlatform, SdkSystem, Trust};
pub use publishers::PublishersScreen;
pub use screen::{AppsScreen, Frame};
