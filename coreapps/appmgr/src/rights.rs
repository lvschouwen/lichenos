//! The page that asks before a trusted publisher's app is installed or gets more (#968). Like the trust question it has
//! no widget and no key handling: the kernel answers from its own key scan. Drawn as the poster wall (ui-standard 7, 8):
//! who, one row for each right with a sun mark and what it means, and the two keys as key caps.
use crate::text::{self, RIGHTS};
use crate::view::MARGIN;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::pkginstall::{PkgStatus, Question};
use lichen_ui::{Hue, Rect, Rgb565, Surface, TextSize};

/// Every right of a card app and two memory rows: what an update can at most be new in.
pub const ROWS_MAX: usize = RIGHTS.len() + 2;
/// The nine rows of `ROWS_MAX` end above the key caps.
const ROW_H: i32 = 38;
const TOP: i32 = 262;
/// Where a row's meaning starts.
const WHAT_X: i32 = 372;

/// One thing the app gets: its name and what that means, or for memory its size in bytes (else 0).
pub type Row = (&'static str, &'static str, u32);

/// The rows of a question, and how many there are.
pub fn rows(st: &PkgStatus) -> ([Row; ROWS_MAX], usize) {
    let none = st.question == Question::NewApp && st.caps == 0;
    let extra = [
        ("nothing extra", "its screen and own files", 0, none),
        ("memory", "", st.heap, st.heap != 0),
        ("graphics", "", st.shm, st.shm != 0),
    ];
    let rights = RIGHTS.iter().map(|&(bit, name, what)| (name, what, 0, st.caps & bit != 0));
    let mut o: [Row; ROWS_MAX] = [("", "", 0); ROWS_MAX];
    let mut n = 0;
    // "nothing extra" only when no right is there, so the rows never outgrow the array
    for (name, what, bytes, _) in rights.chain(extra).filter(|r| r.3) {
        if let Some(slot) = o.get_mut(n) {
            *slot = (name, what, bytes);
            n += 1;
        }
    }
    (o, n)
}

/// A key cap: `key` on `fill`, then what it does.
fn cap(s: &mut Surface, y: i32, (fill, on): (Rgb565, Rgb565), key: &str, does: &str) {
    let r = Rect::new(MARGIN, y, 140, 36);
    s.fill_rect(r, fill);
    s.stroke_rect(r, 2, lichen_ui::ink());
    let w = Surface::text_width(key, TextSize::Body);
    s.text(r.x + (r.w - w) / 2, y + 8, key, TextSize::Body, on);
    s.text(r.right() + 16, y + 8, does, TextSize::Body, lichen_ui::ink());
}

pub fn draw(s: &mut Surface, st: &PkgStatus) -> Rect {
    let b = s.bounds();
    let w = b.w - 2 * MARGIN;
    let new = st.question == Question::NewApp;
    s.fill_rect(b, lichen_ui::bg());
    s.text(MARGIN, MARGIN, "Apps", TextSize::Body, lichen_ui::dim());
    let subject = if new { "Allow this app?" } else { "This update wants more" };
    s.text(MARGIN, MARGIN + 20, subject, TextSize::Heading, lichen_ui::ink());
    // the app, on a band of its own: a title is at most 32 characters, which fit the width at this size
    s.fill_rect(Rect::new(MARGIN, 112, w, 3), lichen_ui::ink());
    s.text(MARGIN, 128, st.title.as_str(), TextSize::Heading, lichen_ui::ink());
    let mut by = Line::new();
    let _ = write!(by, "version {}, publisher {}", st.version.as_str(), text::publisher_id(&st.publisher).as_str());
    s.text(MARGIN, 176, by.as_str(), TextSize::Body, lichen_ui::dim());
    s.fill_rect(Rect::new(MARGIN, 210, w, 3), lichen_ui::ink());
    let head = if new { "It may use:" } else { "New, and not allowed until now:" };
    s.text(MARGIN, 232, head, TextSize::Body, lichen_ui::dim());
    let (rows, n) = rows(st);
    for (i, &(name, what, bytes)) in rows[..n].iter().enumerate() {
        let y = TOP + i as i32 * ROW_H;
        s.fill_rect(Rect::new(MARGIN, y + 10, 16, 16), Hue::Sun.colour());
        s.text(MARGIN + 32, y, name, TextSize::Heading, lichen_ui::ink());
        let mut size = Line::new();
        if bytes != 0 {
            let _ = write!(size, "{} KiB", bytes / 1024);
        }
        let what = if bytes != 0 { size.as_str() } else { what };
        s.text(WHAT_X, y + 12, what, TextSize::Body, lichen_ui::dim());
    }
    // only Enter is coloured: it is the one key that changes something
    let enter = (Hue::Sky.colour(), lichen_ui::on_hue());
    cap(s, b.h - 100, enter, "Enter", if new { "allow and install" } else { "allow and update" });
    let other = if new { "do not install" } else { "keep the installed version" };
    cap(s, b.h - 54, (lichen_ui::paper(), lichen_ui::ink()), "Other key", other);
    b
}
