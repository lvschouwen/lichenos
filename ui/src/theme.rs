//! The poster-wall look (direction A of #652): a sheet, ink, three family hues, in a dark and a light palette.
use embedded_graphics::{mono_font::ascii::FONT_10X20, mono_font::MonoFont, pixelcolor::Rgb565};

// The colours are runtime (#926): dark by default, the poster-wall cream sheet in light (`lichen_gfx::palette`).
pub use lichen_gfx::{mode, palette, set_from_setting, set_mode, Mode, Palette, DARK, LIGHT, SETTING_KEY};

/// The sheet every screen starts from.
pub fn bg() -> Rgb565 {
    palette().bg
}
/// Text, outlines and the hard focus shadow.
pub fn ink() -> Rgb565 {
    palette().ink
}
/// Rows and buttons.
pub fn paper() -> Rgb565 {
    palette().paper
}
/// Secondary text.
pub fn dim() -> Rgb565 {
    palette().dim
}
/// Text on a family hue.
pub fn on_hue() -> Rgb565 {
    palette().on_hue
}
/// The focus shadow's offset in pixels (ui-standard: 6 px, hard, no blur). Widgets that can take focus need that much
/// free space right and below them (a grid gap of at least this), because a focus change redraws the widget's box
/// plus the shadow reach over the sheet colour.
pub const SHADOW: i32 = 6;

/// The three family hues. One meaning each (ui-standard 8) is for the apps to assign; the library only paints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hue {
    Coral,
    Sun,
    Sky,
}

impl Hue {
    pub fn colour(self) -> Rgb565 {
        let p = palette();
        match self {
            Hue::Coral => p.coral,
            Hue::Sun => p.sun,
            Hue::Sky => p.sky,
        }
    }
}

/// Text sizes: the one shipped font (10x20, embedded-graphics) at integer scales.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextSize {
    /// 20 px: body and rows.
    Body,
    /// 40 px: headings.
    Heading,
    /// 60 px: card titles.
    Card,
}

impl TextSize {
    pub const fn scale(self) -> u32 {
        match self {
            TextSize::Body => 1,
            TextSize::Heading => 2,
            TextSize::Card => 3,
        }
    }
    pub fn font(self) -> &'static MonoFont<'static> {
        &FONT_10X20
    }
    /// Line height in pixels.
    pub const fn height(self) -> i32 {
        20 * self.scale() as i32
    }
}
