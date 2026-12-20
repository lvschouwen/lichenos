//! The Wi-Fi page's screen (docs/ui-standard.md: R1 heading names the subject, R2 the network name is never cut before its
//! value, R3 each row has its value right and a notice says why and what to do, R5 scans and joins show what they wait for and
//! end in a notice, R6 one pinned hint and Back goes up one level (clearing a typed password first), R8 no colour-only
//! state, R9 one word per thing, R10 every key changes the screen, R11 an empty list says what to do). The list page uses the
//! library's keys; the entry page takes characters too.
use crate::wifi::{address_line, net_value, ssid_text, state_line, In, Mode, Row, Wifi, WifiPort};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Key, Rect, Scroll, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
pub const LIST_HINT: &str = "Up and Down: choose. Enter: select. C: channels. Back: settings.";
pub const SAVED_HINT: &str = "Enter: join. Delete: forget. Back: settings.";
pub const ENTRY_HINT: &str = "Type it. Enter: join. Up/Down: show. Back: clear, then cancel.";
/// The password row shows this many of the last characters typed.
const SHOWN: usize = 30;

/// One key press as the app gets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Key(Key),
    Char(char),
    Backspace,
}

/// A key event as a press: the UI's keys first (arrows, Enter, Esc), then Backspace and Delete, then a typed printable
/// ASCII character (`text`, the character under the current layout). Anything else is no press.
pub fn press_of(code: u16, text: u32) -> Option<Press> {
    if let Some(k) = lichen_home::keys::ui_key(code) {
        return Some(Press::Key(k));
    }
    match code {
        0x2A | 0x4C => Some(Press::Backspace),
        _ => char::from_u32(text).filter(|c| (' '..='~').contains(c)).map(Press::Char),
    }
}

/// What a frame did: the repainted box and whether the page was left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub damage: Option<Rect>,
    pub exit: bool,
}

pub struct WifiScreen<P: WifiPort> {
    wifi: Wifi<P>,
    ui: State,
    scroll: Scroll,
    /// The action rows of the last frame (`Wifi::shape`).
    shape: (bool, usize),
}

impl<P: WifiPort> WifiScreen<P> {
    pub fn new(port: P, now: u32) -> Self {
        WifiScreen { wifi: Wifi::new(port, now), ui: State::new(), scroll: Scroll::default(), shape: (false, 0) }
    }

    pub fn wifi(&mut self) -> &mut Wifi<P> {
        &mut self.wifi
    }

    /// The focus came back: repaint everything.
    pub fn refocus(&mut self) {
        self.ui.invalidate();
    }

    pub fn poll(&mut self, now: u32) {
        self.wifi.poll(now);
    }

    /// One frame. `press` is the key of this wake, if any.
    pub fn frame(&mut self, s: &mut Surface, press: Option<Press>, now: u32) -> Frame {
        let mut exit = false;
        let mut ui_key = None;
        let before = self.wifi.mode();
        // Delete keeps the notice it may have asked for (a second press answers it); any other key ends it (R5)
        let delete = before == Mode::List && press == Some(Press::Backspace);
        if press.is_some() && !delete {
            self.wifi.clear_notice();
        }
        match (before, press) {
            (Mode::List, Some(Press::Backspace)) => self.wifi.delete_key(usize::from(self.ui.focus())),
            (Mode::List, Some(Press::Key(k))) => ui_key = Some(k),
            (Mode::Entry, Some(p)) => self.entry(p),
            _ => {}
        }
        self.switched(before);
        let shown = self.wifi.mode();
        let mut damage = self.render(s, ui_key, now, &mut exit);
        // An activation can open the other page: paint it now, not at the next key (R10)
        if self.wifi.mode() != shown && !exit {
            self.switched(shown);
            damage = self.render(s, None, now, &mut exit).or(damage);
        }
        Frame { damage, exit }
    }

    /// Both pages in one `Ui::frame`: the library's per-frame machinery is generic over the description closure, and a
    /// second copy costs several KB of a core app's 64 KiB text.
    fn render(&mut self, s: &mut Surface, key: Option<Key>, now: u32, exit: &mut bool) -> Option<Rect> {
        let b = s.bounds();
        if self.shape != self.wifi.shape() {
            // Rows came or went: the focus index would now mean another row (an Enter must not land on Disconnect)
            self.shape = self.wifi.shape();
            self.ui.set_focus(0);
        }
        let w = &self.wifi;
        let entry = w.mode() == Mode::Entry;
        let on_saved = matches!(w.row(usize::from(self.ui.focus())), Some(Row::Saved(_)));
        let area = Rect::new(MARGIN, 165, b.w - 2 * MARGIN, (b.h - 165 - 105).max(ROW_H));
        let n = w.rows();
        let up = w.status().is_some_and(|st| st.sta == lichen_sdk::system::WifiSta::Up);
        let state = if entry { ssid_text(w.target().ssid()) } else { state_line(w.status(), w.name()) };
        let addrs = address_line(up && !entry, &w.addresses());
        let empty = w.nets().is_empty() && !w.scanning() && w.status().is_some() && !entry;
        let notice = notice_text(w, empty);
        let typed = w.typed();
        let mut label = Line::new();
        let _ = write!(label, "Password ({})", typed.len());
        let mut value = Line::new();
        for &c in &typed[typed.len().saturating_sub(SHOWN)..] {
            let _ = value.write_char(if w.reveal() { c as char } else { '*' });
        }
        let (st, sc) = (&mut self.ui, &mut self.scroll);
        let out = Ui::frame(s, st, if entry { None } else { key }, |ui| {
            let (kind, subject) = if entry { ("Join network", state.as_str()) } else { ("Lichen OS", "Wi-Fi") };
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), kind, subject);
            if entry {
                ui.row(0, Rect::new(MARGIN, 140, b.w - 2 * MARGIN - 8, ROW_H), label.as_str(), value.as_str());
                ui.label(
                    Rect::new(MARGIN, 210, b.w - 2 * MARGIN, 20),
                    "Up or Down shows or hides what you type.",
                    TextSize::Body,
                    true,
                );
            } else {
                ui.label(Rect::new(MARGIN, 104, b.w - 2 * MARGIN, 20), state.as_str(), TextSize::Body, false);
                ui.label(Rect::new(MARGIN, 130, b.w - 2 * MARGIN, 20), addrs.as_str(), TextSize::Body, true);
                ui.list(area, sc, 0, n, ROW_H, |ui, i, r| {
                    let (label, value) = w.row(i).map(|r| row_text(w, r)).unwrap_or_default();
                    ui.row(i as u16, r, label.as_str(), value.as_str());
                });
            }
            ui.label(Rect::new(MARGIN, b.h - 90, b.w - 2 * MARGIN, 20), notice.as_str(), TextSize::Body, false);
            ui.label(
                Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20),
                if entry {
                    ENTRY_HINT
                } else if on_saved {
                    SAVED_HINT
                } else {
                    LIST_HINT
                },
                TextSize::Body,
                true,
            );
        });
        if entry {
            return out.damage;
        }
        if out.back {
            *exit = true;
        } else if let Some(i) = out.activated {
            self.wifi.activate(usize::from(i), now);
        }
        out.damage
    }

    /// The other page's ids mean other widgets: repaint whole and start on its first.
    fn switched(&mut self, from: Mode) {
        if self.wifi.mode() != from {
            self.ui.invalidate();
            self.ui.set_focus(0);
        }
    }

    fn entry(&mut self, p: Press) {
        let k = match p {
            Press::Char(c) => In::Char(c),
            Press::Backspace => In::Backspace,
            Press::Key(Key::Enter) => In::Enter,
            Press::Key(Key::Back) => In::Back,
            Press::Key(Key::Up) | Press::Key(Key::Down) => {
                self.wifi.toggle_reveal();
                return;
            }
            Press::Key(_) => return,
        };
        self.wifi.entry_key(k);
    }
}

fn row_text<P: WifiPort>(w: &Wifi<P>, r: Row) -> (Line, Line) {
    let mut label = Line::new();
    let mut value = Line::new();
    match r {
        Row::Scan => {
            let _ = label.write_str("Scan for networks");
            if w.scanning() {
                let _ = value.write_str("Scanning...");
            } else if !w.nets().is_empty() {
                let _ = write!(value, "{} found", w.nets().len());
            }
        }
        Row::Disconnect => {
            let _ = label.write_str("Disconnect");
        }
        Row::Saved(k) => {
            if let Some(n) = w.saved().get(k) {
                label = ssid_text(n.ssid());
                let _ = value.write_str(if n.active { "Saved, joined at start" } else { "Saved" });
            }
        }
        Row::Net(k) => {
            if let Some(n) = w.nets().get(k) {
                label = ssid_text(n.ssid());
                value = net_value(n);
            }
        }
    }
    (label, value)
}

/// The notice, or what an empty list means and what to do (R11).
fn notice_text<P: WifiPort>(w: &Wifi<P>, empty: bool) -> Line {
    let mut l = Line::new();
    let _ = if !w.notice().is_empty() {
        l.write_str(w.notice())
    } else if empty {
        l.write_str("No networks yet: choose Scan for networks.")
    } else {
        Ok(())
    };
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_become_presses() {
        assert_eq!(press_of(0x28, 0x0A), Some(Press::Key(Key::Enter)), "Enter is a key, not a typed newline");
        assert_eq!(press_of(0x29, 0), Some(Press::Key(Key::Back)));
        assert_eq!(press_of(0x2A, 0), Some(Press::Backspace));
        assert_eq!(press_of(0x04, 'a' as u32), Some(Press::Char('a')));
        assert_eq!(press_of(0x2C, ' ' as u32), Some(Press::Char(' ')));
        assert_eq!(press_of(0xF001, 0), None);
        assert_eq!(press_of(0x05, 0xE9), None, "the font and the passphrase rules are ASCII");
    }
}
