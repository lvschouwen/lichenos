//! The Battery and About pages (#863; docs/ui-standard.md R1 heading, R3 a missing reading says why and what to look at
//! instead, R6 one pinned hint, R11): a few lines of plain text from the same snapshot as the list. This badge has no
//! battery gauge (the IP5306 charger has no data line, and the optional fuel gauge is not fitted), so the Battery page
//! says so and where the four red lights are, unless a reading exists.
use crate::platform::Snapshot;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::system::NO_SLOT;
use lichen_ui::{Key, Rect, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const LINE_H: i32 = 34;
const LINES: usize = 8;
pub const HINT: &str = "Back: close.";
/// The version every core app carries (one workspace version).
pub const APPS_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Battery,
    About,
}

impl Kind {
    pub const fn title(self) -> &'static str {
        match self {
            Kind::Battery => "Battery",
            Kind::About => "About",
        }
    }
}

/// The page's lines, empty ones unused.
pub fn lines(kind: Kind, s: &Snapshot) -> [Line; LINES] {
    let mut o = [Line::new(); LINES];
    let mut put = |i: usize, f: &dyn Fn(&mut Line) -> core::fmt::Result| {
        let _ = f(&mut o[i]);
    };
    match kind {
        Kind::Battery => match s.health.filter(|h| h.battery_mv != 0) {
            Some(h) => {
                let pct = lichen_home::platform::battery_percent(h.battery_mv).unwrap_or(0);
                put(0, &|l| write!(l, "Level {pct}% ({} mV)", h.battery_mv));
                put(1, &|l| l.write_str("An estimate from the voltage, rough while the badge is busy."));
            }
            None => {
                put(0, &|l| l.write_str("This badge has no battery gauge, so no level is shown."));
                put(2, &|l| l.write_str("The four red lights by the bottom USB-C show it:"));
                put(3, &|l| l.write_str("four steady is full; the next one blinks while it charges."));
            }
        },
        Kind::About => {
            put(0, &|l| l.write_str("Lichen OS, a native Rust operating system for this badge."));
            put(1, &|l| match s.info {
                Some(i) => write!(l, "Build {}", i.build.as_str()),
                None => l.write_str("Build: unavailable"),
            });
            put(2, &|l| match s.info {
                Some(i) if i.slot == NO_SLOT => write!(l, "Kernel: ABI {}, loaded into RAM", i.abi),
                Some(i) => write!(l, "Kernel: ABI {}, slot {}", i.abi, if i.slot == 0 { "A" } else { "B" }),
                None => l.write_str("Kernel: unavailable"),
            });
            put(3, &|l| match s.c6 {
                Some(c) if !c.fw.as_str().is_empty() => write!(l, "Radio chip firmware: {}", c.fw.as_str()),
                Some(_) => l.write_str("Radio chip firmware: not reported yet"),
                None => l.write_str("Radio chip firmware: unavailable"),
            });
            put(4, &|l| write!(l, "Core apps: version {APPS_VERSION}"));
            put(5, &|l| l.write_str("Licence: Apache-2.0"));
        }
    }
    o
}

pub struct InfoScreen {
    kind: Kind,
    ui: State,
}

impl InfoScreen {
    pub fn new(kind: Kind) -> Self {
        InfoScreen { kind, ui: State::new() }
    }
    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    /// One frame; the damage and whether Back left the page.
    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>, snap: &Snapshot) -> (Option<Rect>, bool) {
        let b = s.bounds();
        let text = lines(self.kind, snap);
        let kind = self.kind;
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", kind.title());
            for (i, l) in text.iter().enumerate().filter(|(_, l)| !l.as_str().is_empty()) {
                ui.label(
                    Rect::new(MARGIN, 130 + i as i32 * LINE_H, b.w - 2 * MARGIN, 20),
                    l.as_str(),
                    TextSize::Body,
                    false,
                );
            }
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), HINT, TextSize::Body, true);
        });
        (out.damage, out.back)
    }
}
