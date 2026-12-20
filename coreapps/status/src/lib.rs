//! Status, the read-only system screen (#822): build, uptime, memory, processes, battery, the C6 link, the network,
//! the radio, updates and the SD card, one scrolling list. Logic is `no_std` and host-tested over a `Platform` seam;
//! a service that is absent or answers nothing shows "unavailable", never an error screen and never a wait.
#![cfg_attr(not(test), no_std)]

pub mod info;
pub mod platform;
pub mod power;
pub mod rows;
pub mod screen;

pub use platform::{Platform, SdkPlatform, Snapshot, Storage};
pub use power::{PowerScreen, SystemPower};
pub use screen::{Page, Status};
