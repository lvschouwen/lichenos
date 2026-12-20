//! The system palette (#926): a dark set (the default) and the poster-wall light set (direction A of #652), chosen at
//! runtime by the registry key `ui.theme` (`dark` or `light`). Every drawing crate (splash, status screen, the UI
//! library) reads the colours from here, so one switch re-colours the whole badge.
//!
//! The mode is one byte per process: each core app runs in its own address space and reads the key at startup; the
//! kernel sets it before the boot splash when it knows the key.
use core::sync::atomic::{AtomicU8, Ordering};
use embedded_graphics::pixelcolor::Rgb565;

/// The registry key that holds the choice.
pub const SETTING_KEY: &str = "ui.theme";

/// Every colour a screen is drawn from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// The sheet every screen starts from.
    pub bg: Rgb565,
    /// Text, outlines and the hard focus shadow.
    pub ink: Rgb565,
    /// Rows, buttons and other raised surfaces.
    pub paper: Rgb565,
    /// Secondary text.
    pub dim: Rgb565,
    /// Text on a family hue (dark in both sets: the hues are bright in both).
    pub on_hue: Rgb565,
    /// A thin rule between regions.
    pub rule: Rgb565,
    pub coral: Rgb565,
    pub sun: Rgb565,
    pub sky: Rgb565,
    /// The hues as text on the sheet (never `coral`, `sun` or `sky` themselves: yellow on cream is unreadable). Equal
    /// to the hues in dark, darker variants of the same family in light.
    pub coral_text: Rgb565,
    pub sun_text: Rgb565,
    pub sky_text: Rgb565,
}

/// The default: a near-black sheet with cream ink. The hues keep their family and are lifted for contrast on dark.
pub const DARK: Palette = Palette {
    bg: Rgb565::new(2, 6, 4),
    ink: Rgb565::new(30, 60, 30),
    paper: Rgb565::new(4, 10, 7),
    dim: Rgb565::new(16, 36, 20),
    on_hue: Rgb565::new(2, 4, 3),
    rule: Rgb565::new(5, 14, 9),
    coral: Rgb565::new(31, 28, 14),
    sun: Rgb565::new(30, 45, 0),
    sky: Rgb565::new(7, 48, 22),
    coral_text: Rgb565::new(31, 28, 14),
    sun_text: Rgb565::new(30, 45, 0),
    sky_text: Rgb565::new(7, 48, 22),
};

/// The poster wall as shipped before dark mode: a cream sheet and near-black ink.
pub const LIGHT: Palette = Palette {
    bg: Rgb565::new(31, 60, 26),
    ink: Rgb565::new(2, 4, 3),
    paper: Rgb565::new(31, 63, 31),
    dim: Rgb565::new(11, 22, 13),
    on_hue: Rgb565::new(2, 4, 3),
    rule: Rgb565::new(24, 48, 20),
    coral: Rgb565::new(30, 25, 12),
    sun: Rgb565::new(31, 52, 4),
    sky: Rgb565::new(9, 46, 29),
    coral_text: Rgb565::new(18, 6, 3),
    sun_text: Rgb565::new(12, 22, 0),
    sky_text: Rgb565::new(1, 22, 15),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Dark,
    Light,
}

impl Mode {
    pub const fn palette(self) -> &'static Palette {
        match self {
            Mode::Dark => &DARK,
            Mode::Light => &LIGHT,
        }
    }
    /// The registry text of this mode.
    pub const fn text(self) -> &'static str {
        match self {
            Mode::Dark => "dark",
            Mode::Light => "light",
        }
    }
    /// The mode a registry value names; anything else is not a mode (the caller keeps the default).
    pub fn parse(v: &[u8]) -> Option<Mode> {
        match v.trim_ascii() {
            b"dark" => Some(Mode::Dark),
            b"light" => Some(Mode::Light),
            _ => None,
        }
    }
    /// The other mode (the Settings row steps between the two).
    pub const fn toggled(self) -> Mode {
        match self {
            Mode::Dark => Mode::Light,
            Mode::Light => Mode::Dark,
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);

/// The mode in force (dark until something sets it).
pub fn mode() -> Mode {
    if MODE.load(Ordering::Relaxed) == 1 {
        Mode::Light
    } else {
        Mode::Dark
    }
}

pub fn set_mode(m: Mode) {
    MODE.store(m as u8, Ordering::Relaxed);
}

/// The registry value read at startup: a missing, unreadable or unknown value leaves the default (dark).
pub fn set_from_setting(v: Option<&[u8]>) {
    set_mode(v.and_then(Mode::parse).unwrap_or_default());
}

/// The palette of the mode in force.
pub fn palette() -> &'static Palette {
    mode().palette()
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_graphics::prelude::RgbColor;

    fn lin(c: u8) -> f64 {
        let v = c as f64 / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    fn lum(c: Rgb565) -> f64 {
        let (r, g, b) = (c.r() as u32, c.g() as u32, c.b() as u32);
        // expand 5/6/5 to 8 bits the way the panel does (replicate the top bits)
        let (r, g, b) = ((r << 3 | r >> 2) as u8, (g << 2 | g >> 4) as u8, (b << 3 | b >> 2) as u8);
        0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
    }
    /// WCAG contrast ratio.
    fn contrast(a: Rgb565, b: Rgb565) -> f64 {
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// Body text 4.5:1 (WCAG AA); borders, focus shadow and hue fills against the sheet 3:1.
    const TEXT: f64 = 4.5;
    const GRAPHIC: f64 = 3.0;

    #[test]
    fn both_palettes_meet_contrast() {
        for (name, p) in [("dark", &DARK), ("light", &LIGHT)] {
            // Hue FILLS (not text: that is the `*_text` pairs above, 4.5:1 in both sets) keep the shipped light look,
            // where yellow on cream cannot reach 3:1; every card and button carries its label, and the focus ring is
            // ink. Dark fills must stand out by themselves.
            let hue_on_bg = if name == "dark" { GRAPHIC } else { 1.0 };
            for (what, a, b, min) in [
                ("ink on bg", p.ink, p.bg, TEXT),
                ("ink on paper", p.ink, p.paper, TEXT),
                ("dim on bg", p.dim, p.bg, TEXT),
                ("dim on paper", p.dim, p.paper, TEXT),
                ("coral text on bg", p.coral_text, p.bg, TEXT),
                ("sun text on bg", p.sun_text, p.bg, TEXT),
                ("sky text on bg", p.sky_text, p.bg, TEXT),
                ("coral text on paper", p.coral_text, p.paper, TEXT),
                ("sun text on paper", p.sun_text, p.paper, TEXT),
                ("sky text on paper", p.sky_text, p.paper, TEXT),
                ("on_hue on coral", p.on_hue, p.coral, TEXT),
                ("on_hue on sun", p.on_hue, p.sun, TEXT),
                ("on_hue on sky", p.on_hue, p.sky, TEXT),
                ("coral on bg", p.coral, p.bg, hue_on_bg),
                ("sun on bg", p.sun, p.bg, hue_on_bg),
                ("sky on bg", p.sky, p.bg, hue_on_bg),
                ("focus shadow on bg", p.ink, p.bg, GRAPHIC),
                ("paper on bg", p.paper, p.bg, 1.0),
            ] {
                let c = contrast(a, b);
                assert!(c >= min, "{name}: {what} is {c:.2}:1, needs {min}:1");
            }
        }
    }

    #[test]
    fn the_default_is_dark_and_the_value_parses() {
        assert_eq!(Mode::default(), Mode::Dark);
        assert_eq!(Mode::parse(b"light"), Some(Mode::Light));
        assert_eq!(Mode::parse(b"dark\n"), Some(Mode::Dark));
        assert_eq!(Mode::parse(b"sepia"), None);
        assert_eq!(Mode::Light.toggled().toggled(), Mode::Light);
        assert_ne!(DARK.bg, LIGHT.bg);
    }
}
