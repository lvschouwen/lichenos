//! The immediate-mode frame: `Ui::begin`, widgets in order, `Ui::end`.
//!
//! Widgets are matched with the last frame's by position in the call order. A widget whose signature (kind, id, box,
//! focus, content) is unchanged is skipped; a changed one is redrawn over a cleared box and its box joins the frame's
//! damage. After a layout or screen change call `State::invalidate` so the whole surface is repainted.
use crate::focus::{navigate, Key, NONE};
use crate::geom::Rect;
use crate::sprite::Sprite;
use crate::surface::Surface;
use crate::theme::{Hue, TextSize, BG, DIM, INK, PAPER, SHADOW};
use embedded_graphics::pixelcolor::Rgb565;

/// Widgets tracked per screen; more are still drawn (every frame, unfocusable) but are not diffed.
pub const MAX_WIDGETS: usize = 48;
const BORDER: i32 = 2;
const PAD: i32 = 12;

#[derive(Clone, Copy)]
struct Slot {
    id: u16,
    rect: Rect,
    sig: u32,
}

const NO_SLOT: Slot = Slot { id: NONE, rect: Rect::EMPTY, sig: 0 };

/// What survives between frames: last frame's widgets (for diffing and key navigation) and the focused id.
pub struct State {
    slots: [Slot; MAX_WIDGETS],
    n: usize,
    pub(crate) focus: u16,
    fresh: bool,
    /// The scrolling list of the last frame, `(first id, count)`: its Up and Down are the list's, not spatial.
    pub(crate) list: (u16, u16),
}

impl State {
    pub const fn new() -> Self {
        State { slots: [NO_SLOT; MAX_WIDGETS], n: 0, focus: NONE, fresh: true, list: (0, 0) }
    }

    /// The focused widget's id, NONE before the first frame.
    pub const fn focus(&self) -> u16 {
        self.focus
    }

    /// Move focus to `id` (a screen opening on a remembered item).
    pub fn set_focus(&mut self, id: u16) {
        self.focus = id;
    }

    /// Repaint the whole surface next frame.
    pub fn invalidate(&mut self) {
        self.fresh = true;
    }
}

impl Default for State {
    fn default() -> Self {
        State::new()
    }
}

/// What a frame produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output {
    /// The widget Enter hit.
    pub activated: Option<u16>,
    /// Back was pressed.
    pub back: bool,
    /// The union of everything repainted, None when nothing changed.
    pub damage: Option<Rect>,
}

/// One frame in progress.
pub struct Ui<'a, 'b> {
    pub(crate) st: &'a mut State,
    s: &'a mut Surface<'b>,
    idx: usize,
    damage: Rect,
    activated: Option<u16>,
    back: bool,
    pub(crate) key: Option<Key>,
    focus_seen: bool,
}

impl<'a, 'b> Ui<'a, 'b> {
    /// Start a frame. `key` is applied first, against the widgets of the previous frame.
    pub fn begin(s: &'a mut Surface<'b>, st: &'a mut State, key: Option<Key>) -> Self {
        let mut activated = None;
        let mut back = false;
        if let Some(k) = key {
            match k {
                Key::Enter => activated = (st.focus != NONE).then_some(st.focus),
                Key::Back => back = true,
                Key::Up | Key::Down if in_list(st.focus, st.list) => {}
                _ => {
                    let mut items = [(NONE, Rect::EMPTY); MAX_WIDGETS];
                    let mut m = 0;
                    for sl in st.slots[..st.n].iter().filter(|sl| sl.id != NONE) {
                        items[m] = (sl.id, sl.rect);
                        m += 1;
                    }
                    st.focus = navigate(&items[..m], st.focus, k);
                }
            }
        }
        // Set again by `list` each frame it is on screen.
        st.list = (0, 0);
        let mut damage = Rect::EMPTY;
        if st.fresh {
            let b = s.bounds();
            s.clear_clip();
            s.fill_rect(b, BG);
            damage = b;
            st.n = 0;
            st.fresh = false;
        }
        Ui { s, st, idx: 0, damage, activated, back, key, focus_seen: false }
    }

    /// Finish: clear what last frame had beyond this one's widgets, drop a focus that no longer exists.
    pub fn end(mut self) -> Output {
        for i in self.idx..self.st.n {
            let r = reach(self.st.slots[i].id, self.st.slots[i].rect);
            self.clear(r);
        }
        self.st.n = self.idx.min(MAX_WIDGETS);
        if !self.focus_seen {
            self.st.focus = NONE;
        }
        Output { activated: self.activated, back: self.back, damage: (!self.damage.is_empty()).then_some(self.damage) }
    }

    /// A big coloured app card, title bottom-left. Focusable.
    pub fn card(&mut self, id: u16, r: Rect, title: &str, hue: Hue) {
        let sig = sig(1, id, &[hue as u32], title);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, hue.colour(), focus);
            s.set_clip(r.inset(PAD));
            let t = TextSize::Card;
            s.text(r.x + PAD, r.bottom() - PAD - t.height(), title, t, INK);
        });
    }

    /// A list row: label left, current value right and dim (ui-standard 3). Focusable.
    pub fn row(&mut self, id: u16, r: Rect, label: &str, value: &str) {
        let sig = sig(2, id, &[], label) ^ sig(3, id, &[], value);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, PAPER, focus);
            let t = TextSize::Body;
            let y = r.y + (r.h - t.height()) / 2;
            let vw = Surface::text_width(value, t);
            // The value keeps its place; the label is clipped before it (ui-standard 3: value always visible).
            s.set_clip(Rect::new(r.x + PAD, r.y, (r.w - 3 * PAD - vw).max(0), r.h));
            s.text(r.x + PAD, y, label, t, INK);
            s.set_clip(r.inset(BORDER));
            s.text(r.right() - PAD - vw, y, value, t, DIM);
        });
    }

    /// A button, label centred. Focusable.
    pub fn button(&mut self, id: u16, r: Rect, label: &str, hue: Hue) {
        let sig = sig(4, id, &[hue as u32], label);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, hue.colour(), focus);
            s.set_clip(r.inset(BORDER));
            let t = TextSize::Body;
            let w = Surface::text_width(label, t);
            s.text(r.x + (r.w - w).max(0) / 2, r.y + (r.h - t.height()) / 2, label, t, INK);
        });
    }

    /// A labelled on/off switch; the app flips `on` when the widget is activated. Focusable.
    pub fn toggle(&mut self, id: u16, r: Rect, label: &str, on: bool) {
        let sig = sig(5, id, &[on as u32], label);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, PAPER, focus);
            let t = TextSize::Body;
            let (tw, th) = (2 * t.height(), t.height());
            let track = Rect::new(r.right() - PAD - tw, r.y + (r.h - th) / 2, tw, th);
            s.set_clip(Rect::new(r.x + PAD, r.y, (track.x - r.x - 2 * PAD).max(0), r.h));
            s.text(r.x + PAD, r.y + (r.h - t.height()) / 2, label, t, INK);
            s.clear_clip();
            s.fill_rect(track, if on { Hue::Sky.colour() } else { BG });
            s.stroke_rect(track, BORDER, INK);
            let knob = Rect::new(if on { track.right() - th + 4 } else { track.x + 4 }, track.y + 4, th - 8, th - 8);
            s.fill_rect(knob, INK);
        });
    }

    /// Plain text at the top-left of `r`, clipped to it. Not focusable.
    pub fn label(&mut self, r: Rect, text: &str, size: TextSize, dim: bool) {
        let sig = sig(6, NONE, &[size as u32, dim as u32], text);
        self.widget(NONE, r, sig, |s, r, _| {
            s.set_clip(r);
            s.text(r.x, r.y, text, size, if dim { DIM } else { INK });
        });
    }

    /// An icon with its top-left at `(x, y)`. Not focusable. `tag` says which picture it is: change it when the sprite
    /// changes, or the unchanged-widget skip keeps the old pixels.
    pub fn icon(&mut self, x: i32, y: i32, sp: &Sprite, tag: u32) {
        let sig = sig(7, NONE, &[tag], "");
        self.widget(NONE, Rect::new(x, y, sp.width(), sp.height()), sig, |s, r, _| s.blit(r.x, r.y, sp));
    }

    /// A heading in the two-line form of ui-standard 1: a small dim kind line, the subject large below it.
    pub fn heading(&mut self, r: Rect, kind: &str, subject: &str) {
        let k = Rect::new(r.x, r.y, r.w, TextSize::Body.height());
        let s = Rect::new(r.x, k.bottom(), r.w, TextSize::Heading.height());
        self.label(k, kind, TextSize::Body, true);
        self.label(s, subject, TextSize::Heading, false);
    }

    fn clear(&mut self, r: Rect) {
        self.s.clear_clip();
        self.s.fill_rect(r, BG);
        self.damage = self.damage.union(r);
    }

    /// The shared frame logic: diff against last frame, claim focus, then clear and draw when changed.
    pub(crate) fn widget(&mut self, id: u16, r: Rect, sig: u32, draw: impl FnOnce(&mut Surface<'b>, Rect, bool)) {
        let i = self.idx;
        self.idx += 1;
        let tracked = i < MAX_WIDGETS;
        // Past the table nothing is diffed and nothing is focusable.
        let id = if tracked { id } else { NONE };
        if id != NONE {
            if self.st.focus == NONE {
                self.st.focus = id;
            }
            self.focus_seen |= self.st.focus == id;
        }
        let focus = id != NONE && self.st.focus == id;
        let sig = sig ^ (focus as u32).wrapping_mul(0x9E37_79B9) ^ rect_sig(r);
        let old = (tracked && i < self.st.n).then(|| self.st.slots[i]);
        if tracked {
            self.st.slots[i] = Slot { id, rect: r, sig };
        }
        if old.is_some_and(|o| o.sig == sig && o.id == id) {
            return;
        }
        if let Some(o) = old {
            // It moved, shrank or lost focus: what it covered before is repainted too.
            self.clear(reach(o.id, o.rect));
        }
        self.clear(reach(id, r));
        draw(self.s, r, focus);
        self.s.clear_clip();
    }
}

/// Whether widget id `f` is one of the list's `(first id, count)` rows.
pub(crate) fn in_list(f: u16, (base, count): (u16, u16)) -> bool {
    f != NONE && f >= base && (f - base) < count
}

/// The pixels a widget can touch: its box, plus the shadow when it can take focus.
fn reach(id: u16, r: Rect) -> Rect {
    if id == NONE {
        r
    } else {
        r.grow_br(SHADOW)
    }
}

/// Fill, and when focused the hard shadow behind it and an ink outline (ui-standard 6: focus always visible).
fn frame(s: &mut Surface, r: Rect, fill: Rgb565, focus: bool) {
    if focus {
        s.fill_rect(Rect::new(r.x + SHADOW, r.y + SHADOW, r.w, r.h), INK);
    }
    s.fill_rect(r, fill);
    if focus {
        s.stroke_rect(r, BORDER, INK);
    }
}

fn rect_sig(r: Rect) -> u32 {
    [r.x, r.y, r.w, r.h].iter().fold(0x811C_9DC5u32, |h, v| (h ^ *v as u32).wrapping_mul(0x0100_0193))
}

/// FNV-1a over the kind, id, extras and text.
pub(crate) fn sig(kind: u32, id: u16, extra: &[u32], text: &str) -> u32 {
    let mut h = 0x811C_9DC5u32;
    let mut put = |b: u8| h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    for w in [kind, id as u32].iter().chain(extra) {
        w.to_le_bytes().iter().for_each(|b| put(*b));
    }
    text.bytes().for_each(put);
    h
}
