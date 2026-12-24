//! The question before another app is opened over one that has to end for it (#880; docs/ui-standard.md R2 names are
//! never cut, R3 what is hard to undo asks first, R6 Back changes nothing). A full page, so one glance is enough: who
//! runs, what opens, what is lost, and the two keys in words.
use lichen_ui::{Hue, Rect, Rgb565, Surface, TextSize};

const MARGIN: i32 = 36;

/// What the page says: the app that would end, the one that would open, and the one that waits behind either way.
pub struct Question<'a> {
    pub running: &'a str,
    pub next: &'a str,
    pub waiting: Option<&'a str>,
}

fn rule(s: &mut Surface, y: i32) {
    s.fill_rect(Rect::new(MARGIN, y, s.bounds().w - 2 * MARGIN, 3), lichen_ui::ink());
}

fn cap(s: &mut Surface, y: i32, (fill, on): (Rgb565, Rgb565), key: &str, does: &str) {
    let r = Rect::new(MARGIN, y, 110, 36);
    s.fill_rect(r, fill);
    s.stroke_rect(r, 2, lichen_ui::ink());
    let w = Surface::text_width(key, TextSize::Body);
    s.text(r.x + (r.w - w) / 2, y + 8, key, TextSize::Body, on);
    s.text(r.right() + 16, y + 8, does, TextSize::Body, lichen_ui::ink());
}

/// A small word over an app's name; the name has a line of its own, which the longest one fits.
fn named(s: &mut Surface, y: i32, what: &str, name: &str) {
    s.text(MARGIN, y, what, TextSize::Body, lichen_ui::dim());
    s.text(MARGIN, y + 28, name, TextSize::Heading, lichen_ui::ink());
}

/// The whole page.
pub fn draw(s: &mut Surface, q: &Question) -> Rect {
    let b = s.bounds();
    s.fill_rect(b, lichen_ui::bg());
    s.text(MARGIN, MARGIN, "Home", TextSize::Body, lichen_ui::dim());
    s.text(MARGIN, MARGIN + 20, "Stop one app to open another?", TextSize::Heading, lichen_ui::ink());
    rule(s, 108);
    named(s, 144, "Running now, and stops:", q.running);
    s.fill_rect(Rect::new(MARGIN, 236, 16, 16), Hue::Coral.colour());
    s.text(MARGIN + 32, 236, "What it has not saved is gone.", TextSize::Body, lichen_ui::ink());
    named(s, 300, "Opens:", q.next);
    rule(s, 388);
    if let Some(name) = q.waiting {
        s.text(MARGIN, 410, name, TextSize::Body, lichen_ui::dim());
        s.text(MARGIN, 434, "keeps waiting behind Home.", TextSize::Body, lichen_ui::dim());
    }
    // only Enter is coloured: it is the one key that changes something
    cap(s, b.h - 100, (Hue::Sky.colour(), lichen_ui::on_hue()), "Enter", "stop it and open the other");
    cap(s, b.h - 54, (lichen_ui::paper(), lichen_ui::ink()), "Esc", "change nothing");
    b
}
