//! The Wi-Fi analyser page's screen (#705, docs/ui-standard.md): R1 a fixed page with one heading, R3/R4 one row per
//! channel with the access points on it, those sharing its air and the strongest signal in dBm, R5 a scan shows that it
//! runs and ends in a notice, R6 one pinned hint and Back returns to the network list, R8 the bar's colour is never alone
//! (the value says it in words), R11 an empty scan says what to do. The page opens from the list page with C
//! (`opens`); it never joins, forgets or changes anything.
use crate::analyser::{bar_permille, Analyser, Channel, CHANNELS};
use crate::wifi::WifiPort;
use crate::wifiscreen::{Frame, Press};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Hue, Key, Rect, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const TOP: i32 = 140;
const ROW_H: i32 = 34;
/// The label and bar columns of a channel row (the value takes the rest).
pub const COLS: (i32, i32) = (150, 200);
pub const HINT: &str = "Enter: scan again. Back: networks.";

/// Whether a press on the network list opens this page: C (channels), typed or with Shift. The list page takes no
/// characters, so the key means nothing else there.
pub fn opens(p: Press) -> bool {
    matches!(p, Press::Char('c' | 'C'))
}

/// A channel row's label: "Channel 6".
pub fn channel_label(c: u8) -> Line {
    let mut l = Line::new();
    let _ = write!(l, "Channel {c}");
    l
}

/// A channel row's value (R4): "2 here, 3 near, -48 dBm", "1 here, -74 dBm", "none here, 3 near", or "free".
pub fn channel_value(ch: &Channel) -> Line {
    let mut l = Line::new();
    // `Channel::near` counts the ones on this channel too; side by side, two numbers read as two different groups
    let near = ch.near.saturating_sub(ch.aps);
    let _ = match (ch.aps, near) {
        (0, 0) => l.write_str("free"),
        (0, _) => write!(l, "none here, {near} near"),
        (n, 0) => write!(l, "{n} here"),
        (n, _) => write!(l, "{n} here, {near} near"),
    };
    if let Some(dbm) = ch.strongest {
        let _ = write!(l, ", {dbm} dBm");
    }
    l
}

pub struct AnalyserScreen {
    an: Analyser,
    ui: State,
}

impl Default for AnalyserScreen {
    fn default() -> Self {
        AnalyserScreen::new()
    }
}

impl AnalyserScreen {
    pub const fn new() -> Self {
        AnalyserScreen { an: Analyser::new(), ui: State::new() }
    }

    pub fn analyser(&self) -> &Analyser {
        &self.an
    }

    /// The page opens (from the list page): repaint all and take the radio's scan, or ask for one.
    pub fn open<P: WifiPort>(&mut self, port: &mut P, now: u32) {
        self.ui.invalidate();
        self.an.open(port, now);
    }

    pub fn refocus(&mut self) {
        self.ui.invalidate();
    }

    pub fn poll<P: WifiPort>(&mut self, port: &mut P, now: u32) {
        self.an.poll(port, now);
    }

    /// One frame. `exit` means Back: the caller shows the network list again.
    pub fn frame<P: WifiPort>(&mut self, s: &mut Surface, press: Option<Press>, port: &mut P, now: u32) -> Frame {
        let key = match press {
            Some(Press::Key(Key::Enter)) => {
                self.an.rescan(port, now);
                None
            }
            Some(Press::Key(k)) => Some(k),
            _ => None,
        };
        let b = s.bounds();
        let a = *self.an.analysis();
        let shown = usize::from(a.shown()).min(CHANNELS);
        let mut labels = [Line::new(); CHANNELS];
        let mut values = [Line::new(); CHANNELS];
        for (i, (l, v)) in labels.iter_mut().zip(values.iter_mut()).enumerate().take(shown) {
            *l = channel_label(i as u8 + 1);
            *v = channel_value(&a.channels[i]);
        }
        let summary = summary_text(&self.an);
        let notice = self.an.notice();
        let w = b.w - 2 * MARGIN;
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Wi-Fi", "Channels");
            ui.label(Rect::new(MARGIN, 104, w, 20), summary.as_str(), TextSize::Body, false);
            for i in 0..shown {
                let r = Rect::new(MARGIN, TOP + i as i32 * ROW_H, w, ROW_H);
                let fill = bar_permille(a.channels[i].strongest);
                ui.meter(r, COLS, labels[i].as_str(), fill, Hue::Sky, values[i].as_str());
            }
            ui.label(Rect::new(MARGIN, b.h - 90, w, 20), notice, TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), HINT, TextSize::Body, true);
        });
        Frame { damage: out.damage, exit: out.back }
    }
}

/// The line under the heading: the scan's state, how much was heard and where to go.
fn summary_text(an: &Analyser) -> Line {
    let mut l = Line::new();
    let a = an.analysis();
    let _ = if an.scanning() {
        l.write_str("Scanning...")
    } else if a.total == 0 {
        l.write_str("No access points yet: press Enter to scan.")
    } else {
        let s = if a.total == 1 { "" } else { "s" };
        match a.quietest() {
            Some(q) => write!(l, "{} access point{s}. Quietest of 1, 6 and 11: channel {q}.", a.total),
            None => write!(l, "{} access point{s}.", a.total),
        }
    };
    l
}

#[cfg(test)]
mod tests;
