//! The compositor's core (#632): surfaces, their stacking order, damage, the focus owner and the frame flip. Pure
//! logic, host-tested; the kernel's display service owns one `Compositor` and drives it from its serve loop.
//!
//! - A surface is an owner's RGB565 picture of `w x h` logical pixels, placed at `(x, y)` on the 720x720 logical
//!   screen. It is hidden until its first `present`. Surfaces are opaque; where none covers the screen the
//!   background shows.
//! - The stacking order is bottom to top; a new surface goes on top, `raise` moves an owner's own surface there.
//! - Focus (#633, rev-632 L7) is its own state, not "whoever is on top": creating, presenting or raising a surface
//!   never takes it from the focused one. It moves only on a shell or user action (owner decision 12-09): `focus_to`
//!   by a caller with `Caps::SHELL` (a capability of the caller's origin, never a pid), `user_focus` (the kernel acting
//!   on the user's key: the hold-Esc system raise), or, when nothing valid holds it, to the topmost shown surface the
//!   shell created (`create_shell`): never to an app's. So a background app that shows first, or is topmost when the
//!   holder ends, takes no input. Input routing asks `focus`; nothing here routes input.
//! - Damage: an owner marks what changed (`damage`, surface coordinates) and `present`s; presented damage, and every
//!   change of what covers the screen (show, move, raise, release), becomes screen damage. There are two buffers
//!   (double buffering): screen damage is booked to both, and `compose` repaints, into the buffer it is given, all
//!   damage that buffer has not seen yet. So a buffer that was shown while the other was drawn catches up by
//!   repainting, never by copying from a buffer that may be on the glass. It catches up when there is something new to
//!   show (`unshown`), not before: damage it only missed is on the glass already (#876). The price: the first change
//!   after a whole new screen, however small, paints that screen once more (about 23 ms at 44 ns a pixel); the ones after
//!   it cost their own size. The known next step, if that is ever felt: paint what is missing into the back buffer once
//!   nothing has changed for a while, without a flip.
//! - `Flip`: which buffer is shown and which may be drawn. A queued flip lands when the kernel sees the engine reading
//!   the new buffer; until then neither buffer may be drawn into.
//!
//! The service API mirrors `lichen-abi` `svc::gfx` (create, release, damage, present), with the caller's owner (the
//! kernel passes the process id) on every call; ids are the compositor's, unique across owners, and every call checks
//! the owner.
use crate::frame::{Frame, HEIGHT, WIDTH};

/// Surfaces the compositor holds at once.
pub const SURFACES: usize = 8;
/// Damage rectangles kept per list before they are merged into their bounding box.
pub const DAMAGE_RECTS: usize = 8;
/// `Damage::add`'s worklist of pieces still to place: four per held rectangle.
const WORK: usize = 4 * DAMAGE_RECTS;
/// The background colour where no surface covers the screen (RGB565 black).
pub const BACKGROUND: u16 = 0x0000;

/// A rectangle, `[x, x + w) x [y, y + h)`. Screen rectangles are logical (upright) panel pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }
    /// The whole logical screen.
    pub const SCREEN: Rect = Rect::new(0, 0, WIDTH, HEIGHT);
    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
    const fn x1(&self) -> i64 {
        self.x as i64 + self.w as i64
    }
    const fn y1(&self) -> i64 {
        self.y as i64 + self.h as i64
    }
    fn from_edges(x0: i64, y0: i64, x1: i64, y1: i64) -> Rect {
        if x1 <= x0 || y1 <= y0 {
            return Rect::new(0, 0, 0, 0);
        }
        Rect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32)
    }
    /// The overlap (empty when none).
    pub fn intersect(&self, o: &Rect) -> Rect {
        let (x0, y0) = ((self.x as i64).max(o.x as i64), (self.y as i64).max(o.y as i64));
        Rect::from_edges(x0, y0, self.x1().min(o.x1()), self.y1().min(o.y1()))
    }
    /// The bounding box of both (an empty one is ignored).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let (x0, y0) = ((self.x as i64).min(o.x as i64), (self.y as i64).min(o.y as i64));
        Rect::from_edges(x0, y0, self.x1().max(o.x1()), self.y1().max(o.y1()))
    }
    /// Whether `o` lies wholly inside.
    pub fn contains(&self, o: &Rect) -> bool {
        o.x as i64 >= self.x as i64 && o.y as i64 >= self.y as i64 && o.x1() <= self.x1() && o.y1() <= self.y1()
    }
    fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
    /// `self` less `o`, as at most four disjoint rectangles (above, below, left, right of `o`); empty ones are empty.
    pub fn minus(&self, o: &Rect) -> [Rect; 4] {
        let i = self.intersect(o);
        if i.is_empty() {
            return [*self, Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0)];
        }
        let (x0, x1, y0, y1) = (self.x as i64, self.x1(), self.y as i64, self.y1());
        let (ix0, ix1, iy0, iy1) = (i.x as i64, i.x1(), i.y as i64, i.y1());
        [
            Rect::from_edges(x0, y0, x1, iy0),
            Rect::from_edges(x0, iy1, x1, y1),
            Rect::from_edges(x0, iy0, ix0, iy1),
            Rect::from_edges(ix1, iy0, x1, iy1),
        ]
    }
    fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x.saturating_add(dx), self.y.saturating_add(dy), self.w, self.h)
    }
}

/// A set of disjoint damaged rectangles, at most `DAMAGE_RECTS`: the part of an added rectangle that is already held
/// is dropped (the rest is split into at most four pieces), and a full list collapses into its bounding box. It may
/// cover more than was damaged, never less, and no pixel twice: a compose writes each damaged pixel once (bench
/// da8390a0: merging two overlapping surfaces into their bounding box doubled a frame's pixel writes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damage {
    rects: [Rect; DAMAGE_RECTS],
    n: usize,
}

impl Damage {
    pub const EMPTY: Damage = Damage { rects: [Rect::new(0, 0, 0, 0); DAMAGE_RECTS], n: 0 };
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.n]
    }
    pub fn clear(&mut self) {
        self.n = 0;
    }
    /// Add `r` (empty ones are dropped). Iterative over a fixed worklist (rev-632 L1: no recursion, so the stack
    /// checker sees the whole cost): a piece that meets a held rectangle is replaced by what that rectangle leaves
    /// of it (at most four pieces). A full list, or a full worklist, collapses everything into one bounding box.
    pub fn add(&mut self, r: Rect) {
        let mut work = [Rect::new(0, 0, 0, 0); WORK];
        let (mut nw, mut first): (usize, _) = (0, Some(r));
        while let Some(p) = first.take().or_else(|| {
            nw = nw.checked_sub(1)?;
            Some(work[nw])
        }) {
            if p.is_empty() {
                continue;
            }
            let Some(o) = self.rects().iter().copied().find(|o| !o.intersect(&p).is_empty()) else {
                if self.n == DAMAGE_RECTS {
                    self.collapse(p, &work[..nw]);
                    return;
                }
                self.rects[self.n] = p;
                self.n += 1;
                continue;
            };
            let pieces = p.minus(&o);
            if nw + pieces.len() > WORK {
                self.collapse(p, &work[..nw]);
                return;
            }
            for q in pieces.into_iter().filter(|q| !q.is_empty()) {
                work[nw] = q;
                nw += 1;
            }
        }
    }
    /// Everything held, `p` and the pending `rest` as one bounding box.
    fn collapse(&mut self, p: Rect, rest: &[Rect]) {
        let all = self.rects().iter().chain(rest).fold(p, |a, o| a.union(o));
        (self.rects[0], self.n) = (all, 1);
    }
    /// The total area held (rectangles never overlap).
    pub fn area(&self) -> u64 {
        self.rects().iter().map(Rect::area).sum()
    }
}

/// Where the compositor draws: a logical-coordinate target that fills and copies rectangles. `Frame` (and through it
/// the kernel's `FrameMut`) implements it with the panel's rotation.
pub trait Canvas {
    /// Fill `r` (inside the screen) with `raw`.
    fn fill(&mut self, r: Rect, raw: u16);
    /// Copy `r` (inside the screen) from `src`, a picture of rows of `stride` pixels whose pixel `(sx, sy)` lands
    /// at `(r.x, r.y)`. The caller has checked that the picture holds every pixel read.
    fn blit(&mut self, r: Rect, src: &[u16], stride: usize, sx: u32, sy: u32);
    /// Copy `r` from a `sw x sh` picture in panel order (`Layout::Panel`, `Frame::blit_native_rect`): one contiguous
    /// run per logical column. `(sx, sy)` lands at `(r.x, r.y)`.
    fn blit_native(&mut self, r: Rect, src: &[u16], sw: u32, sh: u32, sx: u32, sy: u32);
}

/// Rectangles are clipped to the screen here too, so a caller's slip writes nothing outside the panel.
impl Canvas for Frame<'_> {
    fn fill(&mut self, r: Rect, raw: u16) {
        let c = r.intersect(&Rect::SCREEN);
        if !c.is_empty() {
            self.fill_rect(c.x as u32, c.y as u32, c.w, c.h, raw);
        }
    }
    fn blit(&mut self, r: Rect, src: &[u16], stride: usize, sx: u32, sy: u32) {
        let c = r.intersect(&Rect::SCREEN);
        if !c.is_empty() {
            let (dx, dy) = ((c.x - r.x) as u32, (c.y - r.y) as u32);
            self.blit_rect(c.x as u32, c.y as u32, c.w, c.h, src, stride, sx + dx, sy + dy);
        }
    }
    fn blit_native(&mut self, r: Rect, src: &[u16], sw: u32, sh: u32, sx: u32, sy: u32) {
        let c = r.intersect(&Rect::SCREEN);
        if !c.is_empty() {
            let (dx, dy) = ((c.x - r.x) as u32, (c.y - r.y) as u32);
            self.blit_native_rect(c.x as u32, c.y as u32, c.w, c.h, src, sw, sh, sx + dx, sy + dy);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `SURFACES` surfaces exist already.
    Full,
    /// No such surface, or not the caller's (the same answer: an owner learns nothing about others' ids).
    NoSurface,
    /// A size of 0 or past the screen.
    BadSize,
    /// The call needs `Caps::SHELL`.
    NotPermitted,
    /// The surface is hidden or wholly off the screen, so it cannot take focus.
    NotFocusable,
}

/// What a caller may do beyond its own surfaces. Derived by the kernel from the caller's origin (Home and system
/// images), carried per call; an app never holds `SHELL`, whatever its pid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Caps(u8);

impl Caps {
    pub const NONE: Caps = Caps(0);
    /// May move focus to any surface (`focus_to`).
    pub const SHELL: Caps = Caps(1);
    pub const fn has(self, c: Caps) -> bool {
        self.0 & c.0 == c.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Surface {
    id: u32,
    owner: u32,
    /// Where it sits on the screen and how big it is (logical pixels).
    at: Rect,
    shown: bool,
    /// Created by a caller with `Caps::SHELL`: where focus falls back to when nothing valid holds it.
    shell: bool,
    /// Damage since the last present, in surface coordinates.
    pending: Damage,
}

/// The surfaces, their order and the damage of both buffers.
#[derive(Debug)]
pub struct Compositor {
    slots: [Option<Surface>; SURFACES],
    /// Slot indices bottom to top; `order[..n]` are live.
    order: [u8; SURFACES],
    n: usize,
    next_id: u32,
    /// Screen damage per buffer not yet repainted into it.
    damage: [Damage; 2],
    /// Damage was booked since the last `finish`: neither buffer has it.
    unshown: bool,
    /// Presents so far: the frame number a present answers.
    presents: u32,
    /// How surface pictures are stored (`Layout`).
    layout: Layout,
    /// The surface that holds input focus; `settle_focus` keeps it valid.
    focused: Option<u32>,
}

/// The pixel order of a surface's picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Rows of the surface's width, top to bottom (as drawn upright).
    Upright,
    /// The panel's own order (the panel is mounted on its side, `to_phys`): logical column c of a `w x h` surface
    /// is the run of `h` pixels at `(w - 1 - c) * h`, top to bottom. A compose is then one contiguous copy per
    /// logical column instead of a rotation (#632, bench 8f687849).
    Panel,
}

impl Default for Compositor {
    fn default() -> Self {
        Compositor::new()
    }
}

impl Compositor {
    /// Double-buffered: both buffers start damaged whole (what is in them is not the compositor's).
    pub const fn new() -> Compositor {
        let mut whole = Damage::EMPTY;
        (whole.rects[0], whole.n) = (Rect::SCREEN, 1);
        let (slots, damage) = ([None; SURFACES], [whole; 2]);
        Compositor {
            slots,
            order: [0; SURFACES],
            n: 0,
            next_id: 1,
            damage,
            unshown: true,
            presents: 0,
            layout: Layout::Upright,
            focused: None,
        }
    }

    /// The same compositor with surface pictures stored in `layout`.
    pub const fn with_layout(mut self, layout: Layout) -> Compositor {
        self.layout = layout;
        self
    }

    fn find(&self, id: u32, owner: u32) -> Option<usize> {
        self.slots.iter().position(|s| s.is_some_and(|s| s.id == id && s.owner == owner))
    }

    fn book(&mut self, r: Rect) {
        let r = r.intersect(&Rect::SCREEN);
        if r.is_empty() {
            return;
        }
        self.damage.iter_mut().for_each(|d| d.add(r));
        self.unshown = true;
    }

    /// Repaint `r` of the screen in both buffers: what is drawn over the surfaces there (the banner, #953) came, changed
    /// or went.
    pub fn repaint(&mut self, r: Rect) {
        self.book(r);
    }

    /// A new surface of `w x h` for `owner` at the screen's top-left, on top of the others, hidden until presented.
    pub fn create(&mut self, owner: u32, w: u32, h: u32) -> Result<u32, Error> {
        self.create_as(owner, w, h, false)
    }

    /// As `create`, for a caller with `Caps::SHELL` (the kernel-attested capability of its origin): the surface is
    /// where focus falls back to, so a boot with only apps showing leaves nobody focused.
    pub fn create_shell(&mut self, owner: u32, w: u32, h: u32) -> Result<u32, Error> {
        self.create_as(owner, w, h, true)
    }

    fn create_as(&mut self, owner: u32, w: u32, h: u32, shell: bool) -> Result<u32, Error> {
        if !(1..=WIDTH).contains(&w) || !(1..=HEIGHT).contains(&h) {
            return Err(Error::BadSize);
        }
        let slot = self.slots.iter().position(Option::is_none).ok_or(Error::Full)?;
        let id = self.next_id;
        // Never 0, never reused within a boot short of 2^32 creates.
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        let at = Rect::new(0, 0, w, h);
        self.slots[slot] = Some(Surface { id, owner, at, shown: false, shell, pending: Damage::EMPTY });
        // Directly below the focused surface, so a new (background) surface never covers the one the user is in; on
        // top when nothing is focused.
        let at_pos = self.focused.and_then(|f| self.stack_pos(f)).unwrap_or(self.n);
        self.order.copy_within(at_pos..self.n, at_pos + 1);
        self.order[at_pos] = slot as u8;
        self.n += 1;
        Ok(id)
    }

    /// Whether surface `id` exists (any owner): the service frees a surface's memory once it is gone.
    pub fn holds(&self, id: u32) -> bool {
        self.slots.iter().any(|s| s.is_some_and(|s| s.id == id))
    }

    /// Remove a surface; what it covered is repainted.
    pub fn release(&mut self, id: u32, owner: u32) -> Result<(), Error> {
        let slot = self.find(id, owner).ok_or(Error::NoSurface)?;
        self.remove(slot);
        self.settle_focus();
        Ok(())
    }

    fn remove(&mut self, slot: usize) {
        if let Some(s) = self.slots[slot].take()
            && s.shown
        {
            self.book(s.at);
        }
        let pos = self.order[..self.n].iter().position(|&o| o as usize == slot);
        if let Some(p) = pos {
            self.order.copy_within(p + 1..self.n, p);
            self.n -= 1;
        }
    }

    fn focusable(s: &Surface) -> bool {
        s.shown && !s.at.intersect(&Rect::SCREEN).is_empty()
    }

    /// Keep `focused` valid without ever taking it from a valid holder: when the holder is gone, hidden or off the
    /// screen (or nothing held it), the topmost shown shell surface takes it, and with none nobody does. It also goes on
    /// top, as with every other move of the focus: an app's surface may lie over it, and who has the keys must be seen.
    fn settle_focus(&mut self) {
        let valid = self.focused.is_some_and(|id| self.stack().any(|s| s.id == id && Self::focusable(s)));
        if !valid {
            self.focused = None;
            // the errors say "not there" and "not focusable", which `shell_top` has just ruled out
            if let Some(id) = self.shell_top() {
                let _ = self.user_focus(id);
            }
        }
    }

    /// Remove every surface of `owner` (its process ended); how many there were.
    pub fn release_owner(&mut self, owner: u32) -> usize {
        let mut gone = 0;
        for slot in 0..SURFACES {
            if self.slots[slot].is_some_and(|s| s.owner == owner) {
                self.remove(slot);
                gone += 1;
            }
        }
        self.settle_focus();
        gone
    }

    /// Mark `r` (surface coordinates, clipped to the surface) as changed; it shows at the next `present`.
    pub fn damage(&mut self, id: u32, owner: u32, r: Rect) -> Result<(), Error> {
        let slot = self.find(id, owner).ok_or(Error::NoSurface)?;
        let s = self.slots[slot].as_mut().ok_or(Error::NoSurface)?;
        let r = r.intersect(&Rect::new(0, 0, s.at.w, s.at.h));
        s.pending.add(r);
        Ok(())
    }

    /// Show what was damaged since the last present (the first present shows the whole surface). The answer is the
    /// present's sequence number. Under a surface that covers all of it nothing changes on the screen (#987): whatever
    /// uncovers it repaints that place from the picture it then has.
    pub fn present(&mut self, id: u32, owner: u32) -> Result<u32, Error> {
        let slot = self.find(id, owner).ok_or(Error::NoSurface)?;
        let s = self.slots[slot].as_mut().ok_or(Error::NoSurface)?;
        let (at, first) = (s.at, !s.shown);
        s.shown = true;
        let pending = core::mem::replace(&mut s.pending, Damage::EMPTY);
        let seen = !self.covered(id);
        if seen && first {
            self.book(at);
        } else if seen {
            for r in pending.rects() {
                self.book(r.offset(at.x, at.y));
            }
        }
        self.presents = self.presents.wrapping_add(1);
        self.settle_focus();
        Ok(self.presents)
    }

    /// Move a surface to `(x, y)` (the window manager's call, not an app's): old and new place are repainted.
    pub fn place(&mut self, id: u32, owner: u32, x: i32, y: i32) -> Result<(), Error> {
        let slot = self.find(id, owner).ok_or(Error::NoSurface)?;
        let s = self.slots[slot].as_mut().ok_or(Error::NoSurface)?;
        let (old, shown) = (s.at, s.shown);
        s.at = Rect::new(x, y, old.w, old.h);
        if shown {
            self.book(old);
            self.book(Rect::new(x, y, old.w, old.h));
        }
        self.settle_focus();
        Ok(())
    }

    /// Position in the stacking order of the live surface `id`.
    fn stack_pos(&self, id: u32) -> Option<usize> {
        self.order[..self.n].iter().position(|&o| self.slots[o as usize].is_some_and(|s| s.id == id))
    }

    /// Move `slot` to the top and repaint what it covers.
    fn lift(&mut self, slot: usize) -> Result<(), Error> {
        let p = self.order[..self.n].iter().position(|&o| o as usize == slot).ok_or(Error::NoSurface)?;
        self.order.copy_within(p + 1..self.n, p);
        self.order[self.n - 1] = slot as u8;
        if let Some(s) = self.slots[slot].filter(|s| s.shown) {
            self.book(s.at);
        }
        Ok(())
    }

    /// Put the owner's own surface on top of the others. An app may do it only while the surface holds focus (it
    /// would otherwise cover the focused app); a caller with `Caps::SHELL` may always. Focus stays where it is: only
    /// `focus_to` and `user_focus` move it.
    pub fn raise(&mut self, id: u32, owner: u32, caps: Caps) -> Result<(), Error> {
        let slot = self.find(id, owner).ok_or(Error::NoSurface)?;
        if self.focused != Some(id) && !caps.has(Caps::SHELL) {
            return Err(Error::NotPermitted);
        }
        self.lift(slot)
    }

    /// The topmost shown, on-screen surface whose owner `want` accepts: the shell's target (`focus_to`).
    pub fn shown_top(&self, mut want: impl FnMut(u32) -> bool) -> Option<u32> {
        self.stack().rev().find(|s| Self::focusable(s) && want(s.owner)).map(|s| s.id)
    }

    /// The topmost shown shell surface: where the system raise (hold-Esc) takes focus.
    pub fn shell_top(&self) -> Option<u32> {
        self.stack().rev().find(|s| s.shell && Self::focusable(s)).map(|s| s.id)
    }

    /// The owner of the focused surface: who gets input (#633).
    pub fn focus(&self) -> Option<u32> {
        let id = self.focused?;
        self.stack().find(|s| s.id == id).map(|s| s.owner)
    }

    /// Give focus to surface `id` (any owner's) and put it on top: the shell's call. Without `Caps::SHELL` it is
    /// refused, so a background app cannot take input from the focused one by asking.
    pub fn focus_to(&mut self, id: u32, caps: Caps) -> Result<(), Error> {
        if !caps.has(Caps::SHELL) {
            return Err(Error::NotPermitted);
        }
        self.user_focus(id)
    }

    /// Give focus to surface `id` and put it on top: the kernel acting on the user's own key or touch, which no
    /// client can call.
    pub fn user_focus(&mut self, id: u32) -> Result<(), Error> {
        let slot = self.slots.iter().position(|s| s.is_some_and(|s| s.id == id)).ok_or(Error::NoSurface)?;
        if !self.slots[slot].as_ref().is_some_and(Self::focusable) {
            return Err(Error::NotFocusable);
        }
        self.lift(slot)?;
        self.focused = Some(id);
        Ok(())
    }

    /// Whether nothing of the shown surface `id` can be seen because one shown surface over it covers all of it.
    pub fn covered(&self, id: u32) -> bool {
        let mut over = self.stack().skip_while(|s| s.id != id).filter(|s| s.shown);
        let Some(at) = over.next().filter(|s| s.id == id).map(|s| s.at.intersect(&Rect::SCREEN)) else { return false };
        over.any(|s| s.at.intersect(&at) == at)
    }

    /// The live surfaces, bottom to top.
    fn stack(&self) -> impl DoubleEndedIterator<Item = &Surface> {
        self.order[..self.n].iter().filter_map(|&o| self.slots[o as usize].as_ref())
    }

    /// Whether buffer `b` has damage to repaint.
    pub fn dirty(&self, b: usize) -> bool {
        !self.damage[b & 1].is_empty()
    }

    /// Whether something changed that no finished compose holds: only then is there a reason to compose. Damage that is
    /// left without it is what one buffer missed while the other was painted, and the glass shows it already.
    pub fn unshown(&self) -> bool {
        self.unshown
    }

    /// The screen damage buffer `b` has not seen yet.
    pub fn damage_of(&self, b: usize) -> &Damage {
        &self.damage[b & 1]
    }

    /// Repaint buffer `b`'s damage into `dst` and forget it; each damaged pixel is written once, from the topmost shown
    /// surface over it or the background (`compose_rect`). `pixels(id)` gives a surface's picture (rows of its width);
    /// a surface whose picture is missing or too short shows as background. The pixels written.
    pub fn compose<'p>(
        &mut self,
        b: usize,
        dst: &mut impl Canvas,
        mut pixels: impl FnMut(u32) -> Option<&'p [u16]>,
    ) -> u64 {
        let written = self.compose_pass(b, dst, |_| true, true, &mut pixels);
        self.finish(b);
        written
    }

    /// One pass of a compose in several (the gfx service can map only a few surfaces at a time): paint into `dst`
    /// buffer `b`'s damage, but only the pieces of surfaces `want` accepts, and the background only when `background`.
    /// A surface that is not wanted still covers what is under it, so a later pass cannot show a lower surface through
    /// it. The damage stays until `finish`; the passes together write every damaged pixel once, as `compose` does.
    pub fn compose_pass<'p>(
        &self,
        b: usize,
        dst: &mut impl Canvas,
        want: impl FnMut(u32) -> bool,
        background: bool,
        mut pixels: impl FnMut(u32) -> Option<&'p [u16]>,
    ) -> u64 {
        let mut pass = Pass { want, background };
        self.damage[b & 1].rects().iter().map(|r| self.compose_rect(*r, dst, &mut pass, &mut pixels)).sum()
    }

    /// Buffer `b` has been repainted (by `compose_pass` passes) and is on its way to the glass: forget its damage. It
    /// holds every change so far.
    pub fn finish(&mut self, b: usize) {
        self.damage[b & 1].clear();
        self.unshown = false;
    }

    /// The shown surfaces that touch buffer `b`'s damage, topmost first, into `out`; how many. The passes of a
    /// compose map these.
    pub fn visible_in_damage(&self, b: usize, out: &mut [u32; SURFACES]) -> usize {
        let d = &self.damage[b & 1];
        let mut n = 0;
        for s in self.stack().rev().filter(|s| s.shown) {
            if d.rects().iter().any(|r| !r.intersect(&s.at).is_empty()) {
                out[n] = s.id;
                n += 1;
            }
        }
        n
    }

    /// What a full compose shows at logical `(x, y)` now: the topmost shown surface's pixel there, or the background
    /// (also for a missing or short picture, as `compose`). The reference the kernel checks a composed buffer against
    /// (`comp.correct`), without a third framebuffer.
    pub fn pixel_at<'p>(&self, x: i32, y: i32, mut pixels: impl FnMut(u32) -> Option<&'p [u16]>) -> u16 {
        let here = Rect::new(x, y, 1, 1);
        let Some(s) = self.stack().rev().find(|s| s.shown && !s.at.intersect(&here).is_empty()) else {
            return BACKGROUND;
        };
        let (w, h) = (s.at.w as usize, s.at.h as usize);
        let (cx, cy) = ((x - s.at.x) as usize, (y - s.at.y) as usize);
        let i = match self.layout {
            Layout::Upright => cy * w + cx,
            Layout::Panel => (w - 1 - cx) * h + cy,
        };
        pixels(s.id).filter(|p| p.len() >= w * h).map_or(BACKGROUND, |p| p[i])
    }

    /// One damaged rectangle, in horizontal bands cut at the surfaces' top and bottom edges: in a band every shown
    /// surface covers whole rows or none, so from the top surface down each takes the stretches of the band still
    /// uncovered (a blit each), and what no surface covers is filled with the background. Nothing is drawn twice and
    /// a surface wholly under others is never read.
    fn compose_rect<'p>(
        &self,
        r: Rect,
        dst: &mut impl Canvas,
        pass: &mut Pass<impl FnMut(u32) -> bool>,
        pixels: &mut impl FnMut(u32) -> Option<&'p [u16]>,
    ) -> u64 {
        let mut ys = [0i64; 2 * SURFACES + 2];
        let mut n = 0;
        let (top, bottom) = (r.y as i64, r.y1());
        for y in
            [top, bottom].into_iter().chain(self.stack().filter(|s| s.shown).flat_map(|s| [s.at.y as i64, s.at.y1()]))
        {
            if (top..=bottom).contains(&y) && !ys[..n].contains(&y) {
                ys[n] = y;
                n += 1;
            }
        }
        ys[..n].sort_unstable();
        let mut written = 0;
        for w in ys[..n].windows(2) {
            written += self.compose_band(Rect::from_edges(r.x as i64, w[0], r.x1(), w[1]), dst, pass, pixels);
        }
        written
    }

    /// One band of `compose_rect`: every shown surface covers all of its rows or none. From the top surface down,
    /// each takes the band's stretches still uncovered (`Gaps::cover`); what is left is background.
    fn compose_band<'p>(
        &self,
        band: Rect,
        dst: &mut impl Canvas,
        pass: &mut Pass<impl FnMut(u32) -> bool>,
        pixels: &mut impl FnMut(u32) -> Option<&'p [u16]>,
    ) -> u64 {
        let mut gaps = Gaps::new(band.x as i64, band.x1());
        let mut written = 0;
        for s in self.stack().rev().filter(|s| s.shown && !s.at.intersect(&band).is_empty()) {
            if gaps.n == 0 {
                break; // covered whole: nothing below is read
            }
            let wanted = (pass.want)(s.id);
            // Asked for only once part of the surface shows.
            let mut pic: Option<Option<&[u16]>> = None;
            gaps.cover(s.at.x as i64, s.at.x1(), |v0, v1| {
                if !wanted {
                    return; // another pass paints it; it still covers what is under it
                }
                let part = Rect::from_edges(v0, band.y as i64, v1, band.y1());
                let (px, py) = ((part.x - s.at.x) as u32, (part.y - s.at.y) as u32);
                let whole = s.at.w as usize * s.at.h as usize;
                match *pic.get_or_insert_with(|| pixels(s.id).filter(|p| p.len() >= whole)) {
                    Some(p) if self.layout == Layout::Panel => dst.blit_native(part, p, s.at.w, s.at.h, px, py),
                    Some(p) => dst.blit(part, p, s.at.w as usize, px, py),
                    None => dst.fill(part, BACKGROUND),
                }
                written += part.area();
            });
        }
        for &(g0, g1) in gaps.left().iter().filter(|_| pass.background) {
            let part = Rect::from_edges(g0, band.y as i64, g1, band.y1());
            dst.fill(part, BACKGROUND);
            written += part.area();
        }
        written
    }
}

/// What one pass of a compose paints (`compose_pass`).
struct Pass<W: FnMut(u32) -> bool> {
    want: W,
    background: bool,
}

/// The x-stretches of a band no surface has covered yet. A surface splits at most one stretch in two, so
/// `SURFACES + 1` is enough.
struct Gaps {
    g: [(i64, i64); SURFACES + 1],
    n: usize,
}

impl Gaps {
    fn new(x0: i64, x1: i64) -> Gaps {
        let mut g = [(0, 0); SURFACES + 1];
        g[0] = (x0, x1);
        Gaps { g, n: 1 }
    }
    fn left(&self) -> &[(i64, i64)] {
        &self.g[..self.n]
    }
    /// A surface over `[x0, x1)`: `take(v0, v1)` for every uncovered stretch it covers, which is then covered.
    fn cover(&mut self, x0: i64, x1: i64, mut take: impl FnMut(i64, i64)) {
        let mut kept = [(0i64, 0i64); SURFACES + 1];
        let mut nk = 0;
        for &(g0, g1) in self.left() {
            let (v0, v1) = (g0.max(x0), g1.min(x1));
            if v0 >= v1 {
                kept[nk] = (g0, g1);
                nk += 1;
                continue;
            }
            take(v0, v1);
            for (a, b) in [(g0, v0), (v1, g1)] {
                if a < b && nk < kept.len() {
                    kept[nk] = (a, b);
                    nk += 1;
                }
            }
        }
        (self.g, self.n) = (kept, nk);
    }
}

/// The frame flip (double buffering): which buffer is on the glass, and whether the other may be drawn.
///
/// The kernel queues a flip after pointing the scan-out at the drawn buffer, and lands it once it sees the engine
/// reading that buffer (its live source address). Until then both buffers are off-limits (`back` is None): the old
/// front may still be on the glass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flip {
    front: usize,
    pending: Option<usize>,
    /// Flips completed.
    pub flips: u32,
}

impl Flip {
    /// Buffer 0 on the glass.
    pub const fn new() -> Flip {
        Flip { front: 0, pending: None, flips: 0 }
    }
    /// The buffer on the glass (the one scanned out; with a flip pending, the one being left).
    pub const fn front(&self) -> usize {
        self.front
    }
    /// The buffer that may be drawn into: None while a flip is pending.
    pub fn back(&self) -> Option<usize> {
        self.pending.is_none().then_some(self.front ^ 1)
    }
    /// Queue a flip to the back buffer (the scan-out was just pointed at it). False (nothing queued) while one is
    /// pending.
    pub fn queue(&mut self) -> bool {
        match self.back() {
            Some(b) => {
                self.pending = Some(b);
                true
            }
            None => false,
        }
    }
    /// The pending flip's target: the buffer the scan-out was pointed at (None with none pending).
    pub fn pending(&self) -> Option<usize> {
        self.pending
    }
    /// The engine is seen reading the pending flip's target: the flip is done and the old front free. True when a
    /// pending flip completed now.
    pub fn land(&mut self) -> bool {
        match self.pending.take() {
            Some(b) => {
                self.front = b;
                self.flips = self.flips.wrapping_add(1);
                true
            }
            None => false,
        }
    }
}

impl Default for Flip {
    fn default() -> Self {
        Flip::new()
    }
}

#[cfg(test)]
mod tests;
