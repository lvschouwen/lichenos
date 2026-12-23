//! The immediate-mode frame: `Ui::begin`, widgets in order, `Ui::end`.
//!
//! Widgets are matched with the last frame's by position in the call order. A widget whose signature (kind, id, box,
//! focus, content) is unchanged is skipped; a changed one is redrawn over a cleared box and its box joins the frame's
//! damage. After a layout or screen change call `State::invalidate` so the whole surface is repainted.
use crate::focus::{navigate, Key, NONE};
use crate::geom::Rect;
use crate::sprite::Sprite;
use crate::surface::Surface;
use crate::theme::{bg, dim, ink, mode, on_hue, paper, Hue, Mode, TextSize, SHADOW};
use embedded_graphics::pixelcolor::Rgb565;

/// Widgets tracked per screen; more are still drawn (every frame, unfocusable) but are not diffed.
pub const MAX_WIDGETS: usize = 48;
const BORDER: i32 = 2;
const PAD: i32 = 12;
/// The coloured stripe of a `note` and the height it needs.
const STRIPE: i32 = 16;
pub const NOTE_H: i32 = 122;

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
    /// The palette mode the surface was last painted in: a change repaints everything (#926).
    seen: Mode,
    /// The scrolling list of the last frame, `(first id, count)`: its Up and Down are the list's, not spatial.
    pub(crate) list: (u16, u16),
}

impl State {
    pub const fn new() -> Self {
        State { slots: [NO_SLOT; MAX_WIDGETS], n: 0, focus: NONE, fresh: true, seen: Mode::Dark, list: (0, 0) }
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
        // The new screen may reuse the old list's ids: its Up and Down are spatial until a list says otherwise.
        self.list = (0, 0);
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
    /// More than `MAX_WIDGETS` widgets were described: the extra ones are drawn but not tracked or focusable, and the
    /// next frame repaints everything. A screen that sets this is a bug in the app.
    pub overflow: bool,
}

/// One frame in progress. Describe the widgets inside `Ui::frame`; the closure runs more than once (see `frame`).
pub struct Ui<'a, 'b> {
    pub(crate) st: &'a mut State,
    s: &'a mut Surface<'b>,
    idx: usize,
    activated: Option<u16>,
    back: bool,
    pub(crate) key: Option<Key>,
    focus_seen: bool,
    /// Last frame's widgets (the table in `st` is overwritten while this frame is described) and where the focus was.
    old: [Slot; MAX_WIDGETS],
    old_n: usize,
    focus_rect: Rect,
    /// Widgets to repaint (bit per slot) and the boxes to clear first.
    marked: u64,
    dirty: [Rect; 2 * MAX_WIDGETS],
    nd: usize,
    all: bool,
    paint: bool,
}

impl<'a, 'b> Ui<'a, 'b> {
    /// One frame: `key` is applied against the previous frame's widgets, then `f` describes the widgets in order.
    ///
    /// `f` is called two or three times with the same description (a plan pass finds what changed, a paint pass draws),
    /// so it must not have side effects beyond describing widgets: act on `Output::activated` and `back` afterwards.
    /// Planning first lets the library clear every changed box and then repaint each widget that touches one, in call
    /// order, so overlapping widgets (an icon on a card), boxes closer than `SHADOW` and sub-row scrolling stay right.
    pub fn frame(
        s: &'a mut Surface<'b>,
        st: &'a mut State,
        key: Option<Key>,
        mut f: impl FnMut(&mut Ui<'a, 'b>),
    ) -> Output {
        Ui::frame_dyn(s, st, key, &mut f)
    }

    /// `frame` without the generic closure: the frame machinery (plan, refocus, paint) is compiled once per app instead of
    /// once per screen, which is several KB of a core app's 64 KiB text.
    fn frame_dyn(
        s: &'a mut Surface<'b>,
        st: &'a mut State,
        key: Option<Key>,
        f: &mut dyn FnMut(&mut Ui<'a, 'b>),
    ) -> Output {
        let mut ui = Ui::begin(s, st, key);
        ui.plan(f);
        // The keys were applied by `begin` and the lists in the first pass only.
        ui.key = None;
        if ui.refocus() {
            ui.plan(f);
        }
        ui.close_marks();
        ui.clear_dirty();
        ui.paint = true;
        ui.idx = 0;
        f(&mut ui);
        ui.finish()
    }

    fn begin(s: &'a mut Surface<'b>, st: &'a mut State, key: Option<Key>) -> Self {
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
        if st.seen != mode() {
            st.seen = mode();
            st.fresh = true;
        }
        let all = st.fresh;
        if all {
            st.n = 0;
            st.fresh = false;
        }
        let (old, old_n) = (st.slots, st.n);
        let focus_rect = old[..old_n].iter().find(|o| o.id != NONE && o.id == st.focus).map_or(Rect::EMPTY, |o| o.rect);
        Ui {
            s,
            st,
            idx: 0,
            activated,
            back,
            key,
            focus_seen: false,
            old,
            old_n,
            focus_rect,
            marked: 0,
            dirty: [Rect::EMPTY; 2 * MAX_WIDGETS],
            nd: 0,
            all,
            paint: false,
        }
    }

    /// Pass 1: run the description and note what changed, without drawing.
    fn plan(&mut self, f: &mut dyn FnMut(&mut Ui<'a, 'b>)) {
        (self.idx, self.nd, self.marked, self.focus_seen, self.paint) = (0, 0, 0, false, false);
        f(self);
        // What last frame had beyond this one's widgets goes too.
        for i in self.idx.min(MAX_WIDGETS)..self.old_n {
            self.mark_dirty(reach(self.old[i].id, self.old[i].rect));
        }
    }

    /// The focused widget is gone: move focus to the nearest one that is left, in this same frame. True when it moved.
    fn refocus(&mut self) -> bool {
        if self.focus_seen || self.st.focus == NONE {
            return false;
        }
        let (fx, fy) = self.focus_rect.centre();
        let near = self.st.slots[..self.idx.min(MAX_WIDGETS)]
            .iter()
            .filter(|sl| sl.id != NONE)
            .min_by_key(|sl| {
                let (x, y) = sl.rect.centre();
                (x as i64 - fx as i64).pow(2) + (y as i64 - fy as i64).pow(2)
            })
            .map(|sl| sl.id);
        self.st.focus = near.unwrap_or(NONE);
        near.is_some()
    }

    /// Repaint every widget that touches a box being cleared, and clear what those cover too, until nothing new
    /// touches: a repainted widget must not end up over a neighbour that was above it.
    fn close_marks(&mut self) {
        let n = self.idx.min(MAX_WIDGETS);
        loop {
            let mut grew = false;
            for i in 0..n {
                let r = reach(self.st.slots[i].id, self.st.slots[i].rect);
                if self.marked >> i & 1 == 0
                    && (self.all || self.dirty[..self.nd].iter().any(|d| !d.intersect(r).is_empty()))
                {
                    self.marked |= 1 << i;
                    self.mark_dirty(r);
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
    }

    fn mark_dirty(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        match self.dirty.get_mut(self.nd) {
            Some(d) => {
                *d = r;
                self.nd += 1;
            }
            None => self.all = true,
        }
    }

    fn clear_dirty(&mut self) {
        self.s.clear_clip();
        if self.all {
            self.s.fill_rect(self.s.bounds(), bg());
            self.nd = 0;
            return;
        }
        for d in &self.dirty[..self.nd] {
            self.s.fill_rect(*d, bg());
        }
    }

    fn finish(self) -> Output {
        let overflow = self.idx > MAX_WIDGETS;
        self.st.n = self.idx.min(MAX_WIDGETS);
        // Untracked widgets leave nothing to clear them with: repaint the lot next frame.
        self.st.fresh |= overflow;
        let damage = if self.all {
            Some(self.s.bounds())
        } else {
            self.dirty[..self.nd].iter().fold(None, |u: Option<Rect>, d| Some(u.map_or(*d, |u| u.union(*d))))
        };
        Output { activated: self.activated, back: self.back, damage, overflow }
    }

    /// A big coloured app card, title bottom-left. Focusable.
    pub fn card(&mut self, id: u16, r: Rect, title: &str, hue: Hue) {
        let sig = sig(1, id, &[hue as u32], title);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, hue.colour(), focus);
            s.set_clip(r.inset(PAD));
            let t = TextSize::Card;
            s.text(r.x.saturating_add(PAD), r.bottom().saturating_sub(PAD + t.height()), title, t, on_hue());
        });
    }

    /// A list row: label left, current value right and dim (ui-standard 3). Focusable.
    pub fn row(&mut self, id: u16, r: Rect, label: &str, value: &str) {
        let sig = sig(2, id, &[], label) ^ sig(3, id, &[], value);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, paper(), focus);
            let t = TextSize::Body;
            let y = r.y.saturating_add(r.h.saturating_sub(t.height()) / 2);
            let vw = Surface::text_width(value, t);
            // The value keeps its place; the label is clipped before it (ui-standard 3: value always visible).
            s.set_clip(Rect::new(r.x.saturating_add(PAD), r.y, r.w.saturating_sub(3 * PAD + vw).max(0), r.h));
            s.text(r.x.saturating_add(PAD), y, label, t, ink());
            s.set_clip(r.inset(BORDER));
            s.text(r.right().saturating_sub(PAD + vw), y, value, t, dim());
        });
    }

    /// A message card (#953), `NOTE_H` high: `from` and `when` small and dim on the first line, the title large when it fits
    /// (else at body size, never cut), the text in up to two lines. The stripe at its left is `hue` for a new one. Focusable.
    pub fn note(&mut self, id: u16, r: Rect, hue: Option<Hue>, (from, when): (&str, &str), title: &str, text: &str) {
        let sig = sig(10, id, &[hue.map_or(9, |h| h as u32)], from)
            ^ sig(11, id, &[], when)
            ^ sig(12, id, &[], title)
            ^ sig(13, id, &[], text);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, paper(), focus);
            let inner = r.inset(BORDER);
            s.fill_rect(
                Rect::new(inner.x, inner.y, STRIPE, inner.h),
                hue.map_or(lichen_gfx::palette().rule, Hue::colour),
            );
            let t = TextSize::Body;
            let x = inner.x.saturating_add(STRIPE + PAD);
            let w = inner.right().saturating_sub(PAD).saturating_sub(x).max(0);
            let mut y = r.y.saturating_add(8);
            let ww = Surface::text_width(when, t);
            s.set_clip(Rect::new(x, r.y, w.saturating_sub(ww + PAD).max(0), r.h));
            s.text(x, y, from, t, dim());
            s.set_clip(Rect::new(x, r.y, w, r.h));
            s.text(inner.right().saturating_sub(PAD + ww), y, when, t, dim());
            y += t.height() + 2;
            let big = TextSize::Heading;
            if Surface::text_width(title, big) <= w {
                s.text(x, y, title, big, ink());
            } else {
                s.text(x, y + (big.height() - t.height()) / 2, title, t, ink());
            }
            y += big.height() + 2;
            let cols = (w / Surface::text_width("0", t).max(1)) as usize;
            let (one, two) = lichen_gfx::two_lines(text, cols);
            s.text(x, y, one, t, ink());
            s.text(x, y + t.height() + 2, two, t, ink());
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
            s.text(
                r.x.saturating_add((r.w - w).max(0) / 2),
                r.y.saturating_add(r.h.saturating_sub(t.height()) / 2),
                label,
                t,
                on_hue(),
            );
        });
    }

    /// A labelled on/off switch; the app flips `on` when the widget is activated. Focusable.
    pub fn toggle(&mut self, id: u16, r: Rect, label: &str, on: bool) {
        let sig = sig(5, id, &[on as u32], label);
        self.widget(id, r, sig, |s, r, focus| {
            frame(s, r, paper(), focus);
            let t = TextSize::Body;
            let (tw, th) = (2 * t.height(), t.height());
            let track =
                Rect::new(r.right().saturating_sub(PAD + tw), r.y.saturating_add(r.h.saturating_sub(th) / 2), tw, th);
            s.set_clip(Rect::new(
                r.x.saturating_add(PAD),
                r.y,
                track.x.saturating_sub(r.x).saturating_sub(2 * PAD).max(0),
                r.h,
            ));
            s.text(r.x.saturating_add(PAD), r.y.saturating_add(r.h.saturating_sub(t.height()) / 2), label, t, ink());
            s.set_clip(r.inset(BORDER));
            s.fill_rect(track, if on { Hue::Sky.colour() } else { bg() });
            s.stroke_rect(track, BORDER, ink());
            let kx = if on { track.right().saturating_sub(th).saturating_add(4) } else { track.x.saturating_add(4) };
            let knob = Rect::new(kx, track.y.saturating_add(4), th - 8, th - 8);
            s.fill_rect(knob, if on { on_hue() } else { ink() });
        });
    }

    /// Plain text at the top-left of `r`, clipped to it. Not focusable.
    pub fn label(&mut self, r: Rect, text: &str, size: TextSize, dim: bool) {
        let sig = sig(6, NONE, &[size as u32, dim as u32], text);
        self.widget(NONE, r, sig, |s, r, _| {
            s.set_clip(r);
            s.text(r.x, r.y, text, size, if dim { crate::theme::dim() } else { ink() });
        });
    }

    /// A meter row: `label` in the first `cols.0` px, then a bar `cols.1` px wide filled `permille`/1000 in `hue`, then
    /// `value` dim (ui-standard 8: the value says in words what the bar shows in colour). Not focusable.
    pub fn meter(&mut self, r: Rect, cols: (i32, i32), label: &str, permille: u16, hue: Hue, value: &str) {
        let p = permille.min(1000);
        let sig = sig(8, NONE, &[cols.0 as u32, cols.1 as u32, p as u32, hue as u32], label) ^ sig(9, NONE, &[], value);
        self.widget(NONE, r, sig, |s, r, _| {
            let t = TextSize::Body;
            let y = r.y.saturating_add(r.h.saturating_sub(t.height()) / 2);
            let (lw, bw) = (cols.0.clamp(0, r.w), cols.1.clamp(0, r.w.saturating_sub(cols.0.max(0))));
            s.set_clip(Rect::new(r.x, r.y, lw, r.h));
            s.text(r.x, y, label, t, ink());
            s.set_clip(r);
            let bar = Rect::new(r.x.saturating_add(lw), y, bw, t.height());
            s.stroke_rect(bar, BORDER, ink());
            let inner = bar.inset(BORDER);
            let fill = (inner.w as i64 * p as i64 / 1000) as i32;
            s.fill_rect(Rect::new(inner.x, inner.y, fill, inner.h), hue.colour());
            let vx = bar.right().saturating_add(PAD);
            s.set_clip(Rect::new(vx, r.y, r.right().saturating_sub(vx).max(0), r.h));
            s.text(vx, y, value, t, dim());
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

    /// The shared frame logic. In the plan pass: diff against last frame, claim focus, note the changed boxes. In the
    /// paint pass: draw what is marked.
    pub(crate) fn widget(&mut self, id: u16, r: Rect, sig: u32, draw: impl FnOnce(&mut Surface<'b>, Rect, bool)) {
        let i = self.idx;
        self.idx += 1;
        let tracked = i < MAX_WIDGETS;
        // Past the table nothing is diffed and nothing is focusable. A repeated id would make two widgets answer to
        // one focus: the second is not focusable (and a bug in debug builds).
        let dup = id != NONE && self.st.slots[..i.min(MAX_WIDGETS)].iter().any(|o| o.id == id);
        debug_assert!(!dup, "duplicate widget id {id}");
        let id = if tracked && !dup { id } else { NONE };
        if self.paint {
            if !tracked || self.marked >> i & 1 != 0 {
                draw(self.s, r, id != NONE && self.st.focus == id);
                self.s.clear_clip();
            }
            return;
        }
        if id != NONE {
            if self.st.focus == NONE {
                self.st.focus = id;
            }
            self.focus_seen |= self.st.focus == id;
        }
        let focus = id != NONE && self.st.focus == id;
        let sig = sig ^ (focus as u32).wrapping_mul(0x9E37_79B9) ^ rect_sig(r);
        if !tracked {
            self.mark_dirty(reach(id, r));
            return;
        }
        let old = (i < self.old_n).then(|| self.old[i]);
        self.st.slots[i] = Slot { id, rect: r, sig };
        if old.is_none_or(|o| o.sig != sig || o.id != id) {
            self.marked |= 1 << i;
            // It moved, shrank or lost focus: what it covered before is repainted too.
            if let Some(o) = old {
                self.mark_dirty(reach(o.id, o.rect));
            }
            self.mark_dirty(reach(id, r));
        }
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
        s.fill_rect(Rect::new(r.x.saturating_add(SHADOW), r.y.saturating_add(SHADOW), r.w, r.h), ink());
    }
    s.fill_rect(r, fill);
    if focus {
        s.stroke_rect(r, BORDER, ink());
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
