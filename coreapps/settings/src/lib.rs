//! Settings, the core app that changes the badge's settings (#822): a typed model (`model`), a store trait with an
//! in-memory store for tests and the system service's flash-backed store for the badge (`store`), and the screen
//! (`screen`). All logic is `no_std` and host-tested; a store that does not answer shows defaults and says why, never
//! blocks and never crashes.
#![cfg_attr(not(test), no_std)]

pub mod analyser;
pub mod analyserscreen;
pub mod model;
pub mod port;
pub mod screen;
pub mod storage;
pub mod storagescreen;
pub mod store;
pub mod timepage;
pub mod wifi;
pub mod wifiscreen;

pub use model::{Settings, DEFS};
pub use screen::SettingsScreen;
pub use store::{MemStore, Store, StoreError, SystemStore};
