//! Layout helpers: pure geometry, no drawing.
use crate::geom::Rect;

/// Rows stacked top to bottom at one x and width.
pub struct VStack {
    x: i32,
    w: i32,
    gap: i32,
    y: i32,
}

impl VStack {
    pub const fn new(x: i32, y: i32, w: i32, gap: i32) -> Self {
        VStack { x, w, gap, y }
    }

    /// The next row, `h` tall; the cursor moves past it and the gap.
    pub fn next(&mut self, h: i32) -> Rect {
        let r = Rect::new(self.x, self.y, self.w, h);
        self.y = self.y.saturating_add(h).saturating_add(self.gap);
        r
    }

    /// Where the next row would start.
    pub const fn y(&self) -> i32 {
        self.y
    }
}

/// `cols` x `rows` equal cells in `area`, `gap` apart, indexed row-major. Keep `gap` at least `SHADOW` when the cells
/// take focus. Cell sizes round down; the leftover pixels stay at the right and bottom edge.
pub struct Grid {
    pub area: Rect,
    pub cols: i32,
    pub rows: i32,
    pub gap: i32,
}

impl Grid {
    pub const fn new(area: Rect, cols: i32, rows: i32, gap: i32) -> Self {
        Grid { area, cols, rows, gap }
    }

    pub fn len(&self) -> usize {
        (self.cols.max(0) as usize).saturating_mul(self.rows.max(0) as usize)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Cell `i`, EMPTY when out of range.
    pub fn cell(&self, i: usize) -> Rect {
        if i >= self.len() {
            return Rect::EMPTY;
        }
        let (c, r) = ((i % self.cols as usize) as i32, (i / self.cols as usize) as i32);
        let cw = self.area.w.saturating_sub(self.gap.saturating_mul(self.cols - 1)) / self.cols;
        let ch = self.area.h.saturating_sub(self.gap.saturating_mul(self.rows - 1)) / self.rows;
        let at =
            |origin: i32, k: i32, size: i32| origin.saturating_add(k.saturating_mul(size.saturating_add(self.gap)));
        Rect::new(at(self.area.x, c, cw), at(self.area.y, r, ch), cw, ch)
    }
}
