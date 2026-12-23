//! Notices, the core app that lists what the apps left for the person (#953): newest first, with the sender, how long ago, the
//! title and the text. Looking at them marks them read. `model` is the pure logic over a `NoticePort`, `screen` draws it,
//! `port` is the real port.
#![cfg_attr(not(test), no_std)]

pub mod model;
pub mod port;
pub mod screen;

pub use model::{press_of, NoticeError, NoticePort, Notices, Press};
pub use screen::NoticesScreen;
