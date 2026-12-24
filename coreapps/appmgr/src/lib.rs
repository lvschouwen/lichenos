//! The Apps core app's pages (#863, #864): install from the card with the trust question, the installed apps (what each
//! may use, Remove) and the trusted publishers (Revoke). A library, host-tested over platform seams; `apps-app` hosts it. Logic is `no_std` and host-tested over a `Platform` seam.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod browse;
mod elfask;
pub mod install;
pub mod packages;
pub mod platform;
pub mod publishers;
pub mod rights;
pub mod root;
pub mod screen;
pub mod text;
pub mod view;

pub use install::InstallScreen;
pub use platform::{App, Installer, Make, Platform, SdkMake, SdkPlatform, Trust};
pub use publishers::PublishersScreen;
pub use root::Root;
pub use screen::{AppsScreen, Frame};
