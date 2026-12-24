//! Files, the core app that browses the SD card (#863): folders and files with their sizes, a text viewer, and deleting a
//! user's file after a confirmation. `model` is the pure logic over a `FilePort` and `listing` its folder; `screen` draws it
//! and says when there is more to do; `port` is the real port over the fs service. The card's system trees (`/sys`, `/apps`, `/data`) can be looked at but never changed: the
//! fs service refuses it (`cap::FILES`), and the screen says so before asking.
#![cfg_attr(not(test), no_std)]

pub mod check;
pub mod listing;
pub mod model;
pub mod port;
pub mod screen;

pub use model::{press_of, FilePort, Files, Press, Room};
pub use screen::{FilesScreen, Next, Turn};
