//! The compositor's core (#632): surfaces, their stacking order, damage, the focus owner and the frame flip. Pure
//! logic, host-tested; the kernel's display service owns one `Compositor` and drives it from its serve loop.
//!
//! - A surface is an owner's RGB565 picture of `w x h` logical pixels, placed at `(x, y)` on the 720x720 logical
//!   screen. It is hidden until its first `present`. Surfaces are opaque; where none covers the screen the
//!   background shows.
//! - The stacking order is bottom to top; a new surface goes on top, `raise` moves one there. The focus owner is the
//!   owner of the topmost shown surface (input routing, #633, asks `focus`; nothing here routes input).
//! - Damage: an owner marks what changed (`damage`, surface coordinates) and `present`s; presented damage, and every
//!   change of what covers the screen (show, move, raise, release), becomes screen damage. There are two buffers
//!   (double buffering): screen damage is booked to both, and `compose` repaints, into the buffer it is given, all
//!   damage that buffer has not seen yet. So a buffer that was shown while the other was drawn catches up by
//!   repainting, never by copying from a buffer that may be on the glass.
//! - `Flip`: which buffer is shown and which may be drawn. A queued flip counts as shown until the frame counter has
//!   moved after it was queued; until then neither buffer may be drawn into.
//!
//! The service API mirrors `lichen-abi` `svc::gfx` (create, release, damage, present), with the caller's owner (the
//! kernel passes the process id) on every call; ids are the compositor's, unique across owners, and every call checks
//! the owner.
use crate::frame::{Frame, HEIGHT, WIDTH};

/// Surfaces the compositor holds at once.
pub const SURFACES: usize = 8;
/// Damage rectangles kept per list before they are merged into their bounding box.
pub const DAMAGE_RECTS: usize = 8;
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
    fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x.saturating_add(dx), self.y.saturating_add(dy), self.w, self.h)
    }
}

/// A set of damaged rectangles, at most `DAMAGE_RECTS`: an added rectangle that overlaps one already held merges
/// with it, and a full list collapses into its bounding box. It may cover more than was damaged, never less.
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
    /// Add `r` (empty ones are dropped).
    pub fn add(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        let mut r = r;
        // Merging can make the grown rectangle overlap another: repeat until nothing overlaps it.
        while let Some(i) = self.rects().iter().position(|o| !o.intersect(&r).is_empty()) {
            r = r.union(&self.rects[i]);
            self.rects[i] = self.rects[self.n - 1];
            self.n -= 1;
        }
        if self.n == DAMAGE_RECTS {
            let all = self.rects().iter().fold(r, |a, o| a.union(o));
            (self.rects[0], self.n) = (all, 1);
            return;
        }
        self.rects[self.n] = r;
        self.n += 1;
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `SURFACES` surfaces exist already.
    Full,
    /// No such surface, or not the caller's (the same answer: an owner learns nothing about others' ids).
    NoSurface,
    /// A size of 0 or past the screen.
    BadSize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Surface {
    id: u32,
    owner: u32,
    /// Where it sits on the screen and how big it is (logical pixels).
    at: Rect,
    shown: bool,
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
    /// Presents so far: the frame number a present answers.
    presents: u32,
    /// Buffers damage is booked to: 2 when double-buffered, 1 when one buffer is both drawn and scanned out.
    buffers: usize,
}

impl Default for Compositor {
    fn default() -> Self {
        Compositor::new()
    }
}

impl Compositor {
    /// Double-buffered: both buffers start damaged whole (what is in them is not the compositor's).
    pub const fn new() -> Compositor {
        Compositor::with_buffers(2)
    }

    /// Single-buffered (#632: no flip yet): only buffer 0 is booked and composed; the scanned-out buffer is drawn into,
    /// so a compose may tear for one frame.
    pub const fn single() -> Compositor {
        Compositor::with_buffers(1)
    }

    const fn with_buffers(buffers: usize) -> Compositor {
        let mut whole = Damage::EMPTY;
        (whole.rects[0], whole.n) = (Rect::SCREEN, 1);
        let mut damage = [whole; 2];
        if buffers == 1 {
            damage[1] = Damage::EMPTY;
        }
        let slots = [None; SURFACES];
        Compositor { slots, order: [0; SURFACES], n: 0, next_id: 1, damage, presents: 0, buffers }
    }

    fn find(&self, id: u32, owner: u32) -> Option<usize> {
        self.slots.iter().position(|s| s.is_some_and(|s| s.id == id && s.owner == owner))
    }

    fn book(&mut self, r: Rect) {
        let r = r.intersect(&Rect::SCREEN);
        self.damage[..self.buffers].iter_mut().for_each(|d| d.add(r));
    }

    /// A new surface of `w x h` for `owner` at the screen's top-left, on top of the others, hidden until presented.
    pub fn create(&mut self, owner: u32, w: u32, h: u32) -> Result<u32, Error> {
        if !(1..=WIDTH).contains(&w) || !(1..=HEIGHT).contains(&h) {
            return Err(Error::BadSize);
        }
        let slot = self.slots.iter().position(Option::is_none).ok_or(Error::Full)?;
        let id = self.next_id;
        // Never 0, never reused within a boot short of 2^32 creates.
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        let at = Rect::new(0, 0, w, h);
        self.slots[slot] = Some(Surface { id, owner, at, shown: false, pending: Damage::EMPTY });
        self.order[self.n] = slot as u8;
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
        Ok(())
    }

    fn remove(&mut self, slot: usize) {
        if let Some(s) = self.slots[slot].take() {
            if s.shown {
                self.book(s.at);
            }
        }
        let pos = self.order[..self.n].iter().position(|&o| o as usize == slot);
        if let Some(p) = pos {
            self.order.copy_within(p + 1..self.n, p);
            self.n -= 1;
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
    /// present's sequence number.
    pub fn present(&mut self, id: u32, owner: u32) -> Result<u32, Error> {
        let slot = self.find(id, owner).ok_or(Error::NoSurface)?;
        let s = self.slots[slot].as_mut().ok_or(Error::NoSurface)?;
        let (at, first) = (s.at, !s.shown);
        s.shown = true;
        let pending = core::mem::replace(&mut s.pending, Damage::EMPTY);
        if first {
            self.book(at);
        } else {
            for r in pending.rects() {
                self.book(r.offset(at.x, at.y));
            }
        }
        self.presents = self.presents.wrapping_add(1);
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
        Ok(())
    }

    /// Put a surface on top of the others.
    pub fn raise(&mut self, id: u32, owner: u32) -> Result<(), Error> {
        let slot = self.find(id, owner).ok_or(Error::NoSurface)?;
        let p = self.order[..self.n].iter().position(|&o| o as usize == slot).ok_or(Error::NoSurface)?;
        self.order.copy_within(p + 1..self.n, p);
        self.order[self.n - 1] = slot as u8;
        if let Some(s) = self.slots[slot].filter(|s| s.shown) {
            self.book(s.at);
        }
        Ok(())
    }

    /// The owner of the topmost shown surface that covers some of the screen: who gets input (#633).
    pub fn focus(&self) -> Option<u32> {
        self.stack().rev().find(|s| s.shown && !s.at.intersect(&Rect::SCREEN).is_empty()).map(|s| s.owner)
    }

    /// The live surfaces, bottom to top.
    fn stack(&self) -> impl DoubleEndedIterator<Item = &Surface> {
        self.order[..self.n].iter().filter_map(|&o| self.slots[o as usize].as_ref())
    }

    /// Whether buffer `b` has damage to repaint.
    pub fn dirty(&self, b: usize) -> bool {
        !self.damage[b & 1].is_empty()
    }

    /// The screen damage buffer `b` has not seen yet.
    pub fn damage_of(&self, b: usize) -> &Damage {
        &self.damage[b & 1]
    }

    /// Repaint buffer `b`'s damage into `dst` (bottom to top, from the topmost surface that covers a rectangle
    /// whole: nothing below an opaque cover is drawn), and forget it. `pixels(id)` gives a surface's picture (rows of
    /// its width); a surface whose picture is missing or too short shows as background. The pixels written.
    pub fn compose<'p>(
        &mut self,
        b: usize,
        dst: &mut impl Canvas,
        mut pixels: impl FnMut(u32) -> Option<&'p [u16]>,
    ) -> u64 {
        let damage = core::mem::replace(&mut self.damage[b & 1], Damage::EMPTY);
        let mut written = 0;
        for r in damage.rects() {
            let from = self.stack().rev().position(|s| s.shown && s.at.contains(r));
            let skip = from.map_or(0, |top| self.shown_below(top));
            if from.is_none() {
                dst.fill(*r, BACKGROUND);
                written += r.area();
            }
            for s in self.stack().filter(|s| s.shown).skip(skip) {
                let part = s.at.intersect(r);
                if part.is_empty() {
                    continue;
                }
                let (sx, sy) = ((part.x - s.at.x) as u32, (part.y - s.at.y) as u32);
                match pixels(s.id).filter(|p| p.len() >= s.at.w as usize * s.at.h as usize) {
                    Some(p) => dst.blit(part, p, s.at.w as usize, sx, sy),
                    None => dst.fill(part, BACKGROUND),
                }
                written += part.area();
            }
        }
        written
    }

    /// How many shown surfaces lie below the one `top_from_top` places from the top of the stack.
    fn shown_below(&self, top_from_top: usize) -> usize {
        let idx = self.n - 1 - top_from_top;
        self.order[..idx].iter().filter(|&&o| self.slots[o as usize].is_some_and(|s| s.shown)).count()
    }
}

/// The frame flip (double buffering): which buffer is on the glass, and whether the other may be drawn.
///
/// The kernel queues a flip by pointing the scan-out at the drawn buffer and then reading the frame counter, and
/// passes that count here. The new buffer is on the glass, and the old one free, only once the counter has moved
/// past that reading: a frame boundary after the queue. Until then both buffers are off-limits (`back` is None).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flip {
    front: usize,
    pending: Option<(usize, u32)>,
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
    /// Queue a flip to the back buffer; `frames` is the frame count read after the scan-out was pointed at it. False
    /// (nothing queued) while one is pending.
    pub fn queue(&mut self, frames: u32) -> bool {
        match self.back() {
            Some(b) => {
                self.pending = Some((b, frames));
                true
            }
            None => false,
        }
    }
    /// The pending flip's target: the buffer the scan-out was pointed at (None with none pending).
    pub fn pending(&self) -> Option<usize> {
        self.pending.map(|(b, _)| b)
    }
    /// The engine is seen reading the pending flip's target (the kernel reads its live source address): the flip is
    /// done and the old front free. True when a pending flip completed now.
    pub fn land(&mut self) -> bool {
        match self.pending {
            Some((b, _)) => {
                (self.front, self.pending) = (b, None);
                self.flips = self.flips.wrapping_add(1);
                true
            }
            None => false,
        }
    }
    /// With the current frame count: true when a pending flip completed now (the old front is free).
    pub fn poll(&mut self, frames: u32) -> bool {
        match self.pending {
            Some((b, at)) if frames != at => {
                (self.front, self.pending) = (b, None);
                self.flips = self.flips.wrapping_add(1);
                true
            }
            _ => false,
        }
    }
}

impl Default for Flip {
    fn default() -> Self {
        Flip::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::to_phys;

    const SENTINEL: u16 = 0xDEAD;

    fn frame(px: &mut [u16]) -> Frame<'_> {
        Frame::new(px, WIDTH as usize).unwrap()
    }

    /// The logical pixel `(x, y)` of a physical framebuffer.
    fn at(px: &[u16], x: u32, y: u32) -> u16 {
        let (c, r) = to_phys(x, y);
        px[(r * WIDTH + c) as usize]
    }

    /// A surface picture whose pixel encodes its position and a tag, so a wrong offset shows.
    fn picture(w: u32, h: u32, tag: u16) -> Vec<u16> {
        (0..w * h).map(|i| tag ^ ((i % w) as u16).wrapping_mul(31) ^ ((i / w) as u16).wrapping_mul(7)).collect()
    }

    /// What the screen must show at `(x, y)`: the topmost shown surface's pixel, else the background.
    fn expected(layers: &[(Rect, &[u16])], x: i32, y: i32) -> u16 {
        for (r, p) in layers.iter().rev() {
            if x >= r.x && y >= r.y && x < r.x + r.w as i32 && y < r.y + r.h as i32 {
                return p[((y - r.y) as u32 * r.w + (x - r.x) as u32) as usize];
            }
        }
        BACKGROUND
    }

    fn check_screen(px: &[u16], layers: &[(Rect, &[u16])]) {
        for y in (0..HEIGHT).step_by(7) {
            for x in (0..WIDTH).step_by(5) {
                assert_eq!(at(px, x, y), expected(layers, x as i32, y as i32), "logical ({x}, {y})");
            }
        }
    }

    #[test]
    fn damage_merges_overlaps_and_collapses_when_full() {
        let mut d = Damage::EMPTY;
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(5, 5, 10, 10));
        assert_eq!(d.rects(), &[Rect::new(0, 0, 15, 15)]);
        d.add(Rect::new(100, 100, 0, 5));
        assert_eq!(d.rects().len(), 1, "an empty rectangle is dropped");
        for i in 0..DAMAGE_RECTS as i32 {
            d.add(Rect::new(50 + i * 20, 300, 10, 10));
        }
        assert_eq!(d.rects(), &[Rect::new(0, 0, 50 + 7 * 20 + 10, 310)], "a full list is one bounding box");
    }

    #[test]
    fn a_merge_that_grows_into_a_third_rectangle_takes_it_too() {
        let mut d = Damage::EMPTY;
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(20, 0, 10, 10));
        d.add(Rect::new(5, 5, 20, 2));
        assert_eq!(d.rects(), &[Rect::new(0, 0, 30, 10)]);
    }

    #[test]
    fn surfaces_answer_their_owner_only() {
        let mut c = Compositor::new();
        let a = c.create(1, 100, 100).unwrap();
        assert_eq!(c.present(a, 2), Err(Error::NoSurface));
        assert_eq!(c.damage(a, 2, Rect::new(0, 0, 1, 1)), Err(Error::NoSurface));
        assert_eq!(c.release(a, 2), Err(Error::NoSurface));
        assert_eq!(c.create(1, 0, 5), Err(Error::BadSize));
        assert_eq!(c.create(1, WIDTH + 1, 5), Err(Error::BadSize));
        assert_eq!(c.present(a, 1), Ok(1));
        assert_eq!(c.release(a, 1), Ok(()));
        assert_eq!(c.present(a, 1), Err(Error::NoSurface));
    }

    #[test]
    fn the_table_is_bounded_and_ids_are_not_reused() {
        let mut c = Compositor::new();
        let ids: Vec<u32> = (0..SURFACES).map(|_| c.create(7, 8, 8).unwrap()).collect();
        assert_eq!(c.create(7, 8, 8), Err(Error::Full));
        c.release(ids[3], 7).unwrap();
        let again = c.create(7, 8, 8).unwrap();
        assert!(!ids.contains(&again));
        assert!(!c.holds(ids[3]) && c.holds(again));
        assert_eq!(c.release_owner(7), SURFACES);
        assert!(c.create(9, 8, 8).is_ok());
    }

    #[test]
    fn focus_is_the_topmost_shown_surface_owner() {
        let mut c = Compositor::new();
        assert_eq!(c.focus(), None);
        let a = c.create(1, 100, 100).unwrap();
        let b = c.create(2, 100, 100).unwrap();
        assert_eq!(c.focus(), None, "nothing presented yet");
        c.present(a, 1).unwrap();
        assert_eq!(c.focus(), Some(1), "b is on top but hidden");
        c.present(b, 2).unwrap();
        assert_eq!(c.focus(), Some(2));
        c.raise(a, 1).unwrap();
        assert_eq!(c.focus(), Some(1));
        c.place(a, 1, -200, 0).unwrap();
        assert_eq!(c.focus(), Some(2), "a surface wholly off the screen takes no input");
        assert_eq!(c.release_owner(2), 1);
        assert_eq!(c.focus(), None);
    }

    #[test]
    fn two_surfaces_compose_in_order_into_both_buffers() {
        let mut c = Compositor::new();
        let (ra, rb) = (Rect::new(40, 60, 300, 200), Rect::new(200, 150, 400, 500));
        let a = c.create(1, ra.w, ra.h).unwrap();
        let b = c.create(2, rb.w, rb.h).unwrap();
        c.place(a, 1, ra.x, ra.y).unwrap();
        c.place(b, 2, rb.x, rb.y).unwrap();
        let (mut pa, pb) = (picture(ra.w, ra.h, 0x1111), picture(rb.w, rb.h, 0x2222));
        c.present(a, 1).unwrap();
        c.present(b, 2).unwrap();
        let mut bufs = [vec![SENTINEL; (WIDTH * HEIGHT) as usize], vec![SENTINEL; (WIDTH * HEIGHT) as usize]];
        for (i, px) in bufs.iter_mut().enumerate() {
            let pics = [(a, pa.clone()), (b, pb.clone())];
            c.compose(i, &mut frame(px), |id| pics.iter().find(|p| p.0 == id).map(|p| &p.1[..]));
            check_screen(px, &[(ra, &pa), (rb, &pb)]);
            assert!(!c.dirty(i));
        }
        // a changes under b, and is raised: both buffers catch up, each on its own compose.
        pa.iter_mut().for_each(|p| *p ^= 0x00F0);
        c.damage(a, 1, Rect::new(0, 0, ra.w, ra.h)).unwrap();
        c.present(a, 1).unwrap();
        c.raise(a, 1).unwrap();
        for (i, px) in bufs.iter_mut().enumerate() {
            let pics = [(a, pa.clone()), (b, pb.clone())];
            c.compose(i, &mut frame(px), |id| pics.iter().find(|p| p.0 == id).map(|p| &p.1[..]));
            check_screen(px, &[(rb, &pb), (ra, &pa)]);
        }
    }

    #[test]
    fn a_single_buffered_compositor_books_buffer_0_only() {
        let mut c = Compositor::single();
        assert!(c.dirty(0) && !c.dirty(1));
        let a = c.create(1, 10, 10).unwrap();
        c.present(a, 1).unwrap();
        let pic = picture(10, 10, 0x1234);
        let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
        c.compose(0, &mut frame(&mut px), |_| Some(&pic[..]));
        assert_eq!(at(&px, 3, 4), pic[43]);
        c.damage(a, 1, Rect::new(0, 0, 1, 1)).unwrap();
        c.present(a, 1).unwrap();
        assert!(c.dirty(0) && !c.dirty(1), "buffer 1 never collects damage it would never repaint");
    }

    #[test]
    fn compose_writes_only_the_damage() {
        let mut c = Compositor::new();
        let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
        c.compose(0, &mut frame(&mut px), |_| None);
        let a = c.create(1, 100, 100).unwrap();
        let pic = picture(100, 100, 0x3333);
        c.present(a, 1).unwrap();
        c.compose(0, &mut frame(&mut px), |_| Some(&pic[..]));
        px.iter_mut().for_each(|p| *p = SENTINEL);
        c.damage(a, 1, Rect::new(10, 20, 5, 6)).unwrap();
        c.damage(a, 1, Rect::new(90, 90, 50, 50)).unwrap(); // clipped to the surface
        c.present(a, 1).unwrap();
        let mut f = frame(&mut px);
        let n = c.compose(0, &mut f, |_| Some(&pic[..]));
        assert_eq!(n, 5 * 6 + 10 * 10);

        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let inside =
                    (10..15).contains(&x) && (20..26).contains(&y) || (90..100).contains(&x) && (90..100).contains(&y);
                let v = at(&px, x, y);
                if inside {
                    assert_eq!(v, pic[(y * 100 + x) as usize]);
                } else {
                    assert_eq!(v, SENTINEL, "({x}, {y}) written outside the damage");
                }
            }
        }
    }

    #[test]
    fn a_surface_under_a_whole_cover_is_not_read() {
        let mut c = Compositor::new();
        let low = c.create(1, 720, 720).unwrap();
        let top = c.create(2, 720, 720).unwrap();
        c.present(low, 1).unwrap();
        c.present(top, 2).unwrap();
        let pic = picture(720, 720, 0x4444);
        let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
        let mut asked = Vec::new();
        c.compose(0, &mut frame(&mut px), |id| {
            asked.push(id);
            Some(&pic[..])
        });
        assert_eq!(asked, [top]);
    }

    #[test]
    fn a_missing_or_short_picture_shows_background_and_release_repaints() {
        let mut c = Compositor::new();
        let a = c.create(1, 200, 200).unwrap();
        c.present(a, 1).unwrap();
        let short = vec![0x5555u16; 200 * 199];
        let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
        c.compose(0, &mut frame(&mut px), |_| Some(&short[..]));
        assert_eq!(at(&px, 10, 10), BACKGROUND);
        let pic = picture(200, 200, 0x6666);
        c.damage(a, 1, Rect::new(0, 0, 200, 200)).unwrap();
        c.present(a, 1).unwrap();
        c.compose(0, &mut frame(&mut px), |_| Some(&pic[..]));
        assert_eq!(at(&px, 10, 10), pic[10 * 200 + 10]);
        c.release(a, 1).unwrap();
        assert_eq!(c.damage_of(0).rects(), &[Rect::new(0, 0, 200, 200)]);
        c.compose(0, &mut frame(&mut px), |_| None);
        assert_eq!(at(&px, 10, 10), BACKGROUND);
    }

    #[test]
    fn a_surface_partly_off_screen_is_clipped_with_the_right_offset() {
        let mut c = Compositor::new();
        let a = c.create(1, 100, 100).unwrap();
        c.place(a, 1, -30, 680).unwrap();
        c.present(a, 1).unwrap();
        let pic = picture(100, 100, 0x7777);
        let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
        c.compose(0, &mut frame(&mut px), |_| Some(&pic[..]));
        check_screen(&px, &[(Rect::new(-30, 680, 100, 100), &pic)]);
        assert_eq!(at(&px, 0, 680), pic[30]);
        assert_eq!(at(&px, 69, 719), pic[39 * 100 + 99]);
    }

    #[test]
    fn a_blit_from_a_short_source_clips_instead_of_panicking() {
        let mut px = vec![SENTINEL; (WIDTH * HEIGHT) as usize];
        let src = vec![9u16; 50 * 10 + 20];
        let mut f = frame(&mut px);
        f.blit(Rect::new(0, 0, 50, 50), &src, 50, 0, 0);
        assert_eq!(f.take_dirty(), Some((WIDTH - 50, WIDTH)));

        assert_eq!(at(&px, 0, 9), 9);
        assert_eq!(at(&px, 0, 10), SENTINEL, "row 10 is not whole in the source");
        let mut short = vec![SENTINEL; 1000];
        Frame::new(&mut short, WIDTH as usize).unwrap().blit(Rect::SCREEN, &src, 50, 0, 0);
    }

    #[test]
    fn a_flip_frees_the_old_front_only_after_the_frame_count_moved() {
        let mut f = Flip::new();
        assert_eq!((f.front(), f.back()), (0, Some(1)));
        assert!(f.queue(41));
        assert_eq!(f.back(), None, "nothing may be drawn while the flip is pending");
        assert!(!f.queue(41));
        assert!(!f.poll(41), "no frame boundary since the queue");
        assert_eq!(f.front(), 0);
        assert!(f.poll(42));
        assert_eq!((f.front(), f.back(), f.flips), (1, Some(0), 1));
        assert!(f.queue(u32::MAX));
        assert!(f.poll(0), "the count wraps");
        assert_eq!(f.front(), 0);
    }

    #[test]
    fn a_flip_lands_only_when_told_and_names_its_target() {
        let mut f = Flip::new();
        assert!(!f.land(), "nothing pending");
        assert_eq!(f.pending(), None);
        assert!(f.queue(0));
        assert_eq!((f.pending(), f.back()), (Some(1), None));
        assert!(f.land());
        assert_eq!((f.front(), f.back(), f.pending(), f.flips), (1, Some(0), None, 1));
    }
}
