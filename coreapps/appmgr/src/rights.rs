//! The questions before an app is installed or gets more (#864, #968): an unknown publisher, a new app, an update that
//! wants more. No widget and no key handling: the kernel answers from its own key scan. Drawn as the poster wall
//! (ui-standard 7, 8): who, one row for each thing it gets with a sun mark and what it means, and the two keys as caps.
use crate::text::{self, gets, RIGHTS};
use crate::view::MARGIN;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::pkginstall::{PkgStatus, Question};
use lichen_ui::{Hue, Rect, Rgb565, Surface, TextSize};

/// Every entry of `RIGHTS` and two memory rows.
pub const ROWS_MAX: usize = RIGHTS.len() + 2;
const TOP: i32 = 262;
/// The rows share what is between `TOP` and the key caps.
const ROWS_H: i32 = 354;
const ROW_H: i32 = 38;
/// Where a row's meaning starts.
const WHAT_X: i32 = 372;

/// One thing the app gets: its name and what that means, or for memory its size in bytes (else 0).
pub type Row = (&'static str, &'static str, u32);

/// The rows of a question, and how many there are.
pub fn rows(st: &PkgStatus) -> ([Row; ROWS_MAX], usize) {
    let got = gets(st.caps, st.services);
    let none = st.question != Question::MoreRights && got == 0 && st.heap | st.shm == 0;
    let extra = [
        ("nothing extra", "its screen and own files", 0, none),
        ("memory", "", st.heap, st.heap != 0),
        ("graphics", "", st.shm, st.shm != 0),
    ];
    let rights = RIGHTS.iter().map(|&(bit, name, what)| (name, what, 0, got & bit != 0));
    let mut o: [Row; ROWS_MAX] = [("", "", 0); ROWS_MAX];
    let mut n = 0;
    // "nothing extra" only when nothing else is there, so the rows never outgrow the array
    for (name, what, bytes, _) in rights.chain(extra).filter(|r| r.3) {
        if let Some(slot) = o.get_mut(n) {
            *slot = (name, what, bytes);
            n += 1;
        }
    }
    (o, n)
}

/// What a question says: its subject, the line over the rows, what Enter does and what any other key does.
pub fn words(q: Question) -> [&'static str; 4] {
    match q {
        Question::Publisher => {
            ["Trust this publisher?", "Not trusted before. Its app may use:", "trust it and install", "do not install"]
        }
        Question::NewApp => ["Allow this app?", "It may use:", "allow and install", "do not install"],
        Question::MoreRights => [
            "This update wants more",
            "New, and not allowed until now:",
            "allow and update",
            "keep the installed version",
        ],
    }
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

/// The line under the app's name: the longest version and an id fit the width together, the longest name does not fit
/// beside them.
pub fn byline(st: &PkgStatus) -> Line {
    let mut l = Line::new();
    let id = text::publisher_id(&st.publisher);
    let _ = write!(l, "version {}, publisher {}", st.version.as_str(), id.as_str());
    l
}

/// Who asks: the publisher's own title, then the app's name (empty when the page did not start the install), the
/// version and the publisher's id.
fn who(s: &mut Surface, st: &PkgStatus, id: &str) {
    let w = s.bounds().w - 2 * MARGIN;
    s.fill_rect(Rect::new(MARGIN, 108, w, 3), lichen_ui::ink());
    // a stranger's app may call itself after a system app: the title of an unknown publisher is marked as its own word
    let top = if st.question == Question::Publisher {
        s.text(MARGIN, 115, "calls itself", TextSize::Body, lichen_ui::dim());
        132
    } else {
        122
    };
    let title = match st.title.as_str() {
        "" => "(no title)",
        t => t,
    };
    // a title is at most 32 characters, which fit the width at this size
    s.text(MARGIN, top, title, TextSize::Heading, lichen_ui::ink());
    s.text(MARGIN, 170, id, TextSize::Body, lichen_ui::dim());
    s.text(MARGIN, 190, byline(st).as_str(), TextSize::Body, lichen_ui::dim());
    s.fill_rect(Rect::new(MARGIN, 216, w, 3), lichen_ui::ink());
}

/// The whole page for the question `st` about app `id`.
pub fn draw(s: &mut Surface, st: &PkgStatus, id: &str) -> Rect {
    let b = s.bounds();
    let [subject, head, enter, other] = words(st.question);
    s.fill_rect(b, lichen_ui::bg());
    s.text(MARGIN, MARGIN, "Apps", TextSize::Body, lichen_ui::dim());
    s.text(MARGIN, MARGIN + 20, subject, TextSize::Heading, lichen_ui::ink());
    who(s, st, id);
    s.text(MARGIN, 234, head, TextSize::Body, lichen_ui::dim());
    let (rows, n) = rows(st);
    let row_h = ROW_H.min(ROWS_H / n.max(1) as i32);
    // only an app that asks for nearly everything has rows too close for the large names
    let (size_of_name, name_y, mark_y) = if row_h < 35 { (TextSize::Body, 10, 10) } else { (TextSize::Heading, 0, 8) };
    for (i, &(name, what, bytes)) in rows[..n].iter().enumerate() {
        let y = TOP + i as i32 * row_h;
        s.fill_rect(Rect::new(MARGIN, y + mark_y, 16, 16), Hue::Sun.colour());
        s.text(MARGIN + 32, y + name_y, name, size_of_name, lichen_ui::ink());
        let size = text::size(bytes);
        let what = if bytes != 0 { size.as_str() } else { what };
        s.text(WHAT_X, y + 10, what, TextSize::Body, lichen_ui::dim());
    }
    // only Enter is coloured: it is the one key that changes something
    cap(s, b.h - 100, (Hue::Sky.colour(), lichen_ui::on_hue()), "Enter", enter);
    cap(s, b.h - 54, (lichen_ui::paper(), lichen_ui::ink()), "Other key", other);
    b
}
