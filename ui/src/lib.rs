//! The Lichen UI library (#652): the poster-wall look for Home, Settings, Status and the Updater.
//!
//! An immediate-mode toolkit over a caller-given upright RGB565 `Surface` (a `&mut [u16]` plus width, height and
//! stride): each frame the app calls `Ui::begin`, describes its widgets in order, and `Ui::end` returns what the user
//! did (`Output::activated`, `Output::back`) and the one rectangle that changed (`Output::damage`) so the compositor
//! (#632) presents only dirty pixels. A widget whose description is unchanged since the last frame is not redrawn.
//! No allocation, no globals, no hardware, no dependency on the compositor or IPC.
#![cfg_attr(not(test), no_std)]

mod focus;
mod geom;
mod layout;
mod list;
mod sprite;
mod surface;
mod theme;
mod ui;

/// The palette's colour type, for a screen that draws on a `Surface` itself.
pub use embedded_graphics::pixelcolor::Rgb565;
pub use focus::{navigate, Key, NONE};
pub use geom::Rect;
pub use layout::{Grid, VStack};
pub use list::{scroll_into_view, visible_rows, Scroll};
pub use sprite::{Mask, Sprite};
pub use surface::{panel_index, Surface};
pub use theme::{
    bg, dim, ink, mode, on_hue, palette, paper, set_from_setting, set_mode, Hue, Mode, Palette, TextSize, DARK, LIGHT,
    SETTING_KEY, SHADOW,
};
pub use ui::{Output, State, Ui, MAX_WIDGETS, NOTE_H};
