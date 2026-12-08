//! The poster-wall palette (direction A of #652): a cream sheet, near-black ink, three family hues.
use embedded_graphics::{mono_font::ascii::FONT_10X20, mono_font::MonoFont, pixelcolor::Rgb565};

/// The sheet every screen starts from.
pub const BG: Rgb565 = Rgb565::new(31, 60, 26);
/// Text, outlines and the hard focus shadow.
pub const INK: Rgb565 = Rgb565::new(2, 4, 3);
/// Rows and buttons.
pub const PAPER: Rgb565 = Rgb565::new(31, 63, 31);
/// Secondary text.
pub const DIM: Rgb565 = Rgb565::new(11, 22, 13);
/// The focus shadow's offset in pixels (legacy/v2 ui-standard: 6 px, hard, no blur). Widgets that can take focus need that much
/// free space right and below them (a grid gap of at least this), because a focus change redraws the widget's box
/// plus the shadow reach over the sheet colour.
pub const SHADOW: i32 = 6;

/// The three family hues. One meaning each (legacy/v2 ui-standard 8) is for the apps to assign; the library only paints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hue {
    Coral,
    Sun,
    Sky,
}

impl Hue {
    pub const fn colour(self) -> Rgb565 {
        match self {
            Hue::Coral => Rgb565::new(30, 25, 12),
            Hue::Sun => Rgb565::new(31, 52, 4),
            Hue::Sky => Rgb565::new(9, 46, 29),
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
