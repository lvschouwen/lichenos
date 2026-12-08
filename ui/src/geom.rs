//! Integer rectangles for layout and damage.

/// A rectangle in surface pixels; `w` and `h` of 0 or less mean empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const EMPTY: Rect = Rect { x: 0, y: 0, w: 0, h: 0 };

    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// One past the last column.
    pub const fn right(&self) -> i32 {
        self.x.saturating_add(self.w)
    }

    /// One past the last row.
    pub const fn bottom(&self) -> i32 {
        self.y.saturating_add(self.h)
    }

    /// The smallest rectangle holding both; an empty one contributes nothing.
    pub fn union(self, o: Rect) -> Rect {
        if self.is_empty() {
            return if o.is_empty() { Rect::EMPTY } else { o };
        }
        if o.is_empty() {
            return self;
        }
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect::new(x, y, self.right().max(o.right()).saturating_sub(x), self.bottom().max(o.bottom()).saturating_sub(y))
    }

    /// The overlap, EMPTY when there is none.
    pub fn intersect(self, o: Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let (r, b) = (self.right().min(o.right()), self.bottom().min(o.bottom()));
        if r <= x || b <= y || self.is_empty() || o.is_empty() {
            Rect::EMPTY
        } else {
            Rect::new(x, y, r.saturating_sub(x), b.saturating_sub(y))
        }
    }

    /// Shrunk by `d` on every side (grown when negative).
    pub fn inset(self, d: i32) -> Rect {
        let d2 = d.saturating_mul(2);
        Rect::new(
            self.x.saturating_add(d),
            self.y.saturating_add(d),
            self.w.saturating_sub(d2),
            self.h.saturating_sub(d2),
        )
    }

    /// Grown to the right and down by `d` (a shadow's reach).
    pub fn grow_br(self, d: i32) -> Rect {
        Rect::new(self.x, self.y, self.w.saturating_add(d), self.h.saturating_add(d))
    }

    pub const fn centre(&self) -> (i32, i32) {
        (self.x.saturating_add(self.w / 2), self.y.saturating_add(self.h / 2))
    }
}
