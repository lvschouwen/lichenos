//! Logs, the core app that shows what the kernel printed (#863): the history ring the system service serves (`LOG_READ`,
//! `cap::LOGS`), newest at the bottom, scrolled with the arrows, with a jump to the last crash record the kernel prints at
//! boot. Read-only. `model` is the pure logic over a `LogPort`, `screen` draws it, `port` is the real port.
#![cfg_attr(not(test), no_std)]

pub mod model;
pub mod port;
pub mod screen;

pub use model::{press_of, LogPort, Logs};
pub use screen::LogsScreen;
