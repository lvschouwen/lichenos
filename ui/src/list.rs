//! A scrolling list: only the rows that fit are described each frame, Up and Down walk all of them (wrapping) and the
//! window follows the focus. The rows themselves are the app's: any focusable widget, id `base + index`.
use crate::focus::{Key, NONE};
use crate::geom::Rect;
use crate::theme::{dim, ink, SHADOW};
use crate::ui::{in_list, Ui};

const BAR_W: i32 = 6;

/// Where a list's window starts; keep one per list, in the app's own state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scroll {
    pub top: usize,
}

/// How many rows of `row_h` fit in `h` pixels when each needs `SHADOW` of space after it for its focus shadow; at
/// least 1 so a list never shows nothing.
pub fn visible_rows(h: i32, row_h: i32) -> usize {
    (h / (row_h + SHADOW).max(1)).max(1) as usize
}

/// The window start that keeps row `sel` inside `n` visible rows of `count`, moving `top` as little as possible and
/// never showing blank space past the end.
pub fn scroll_into_view(top: usize, sel: usize, n: usize, count: usize) -> usize {
    if n == 0 || count <= n {
        return 0;
    }
    let top = top.min(count - n);
    if sel < top {
        sel
    } else if sel >= top + n {
        sel + 1 - n
    } else {
        top
    }
}

impl Ui<'_, '_> {
    /// A list of `count` rows in `area`, `row_h` tall; `item(ui, index, rect)` describes row `index` (use id `base +
    /// index` so Enter and focus map back). Rows leave `SHADOW` free beside and below themselves; when the list does
    /// not fit, a scroll bar shows the window. Up and Down move through all rows and wrap; Left, Right and other
    /// widgets keep their spatial rule.
    pub fn list(
        &mut self,
        area: Rect,
        sc: &mut Scroll,
        base: u16,
        count: usize,
        row_h: i32,
        mut item: impl FnMut(&mut Self, usize, Rect),
    ) {
        let count = count.min((NONE - base) as usize);
        let n = visible_rows(area.h, row_h).min(count);
        self.st.list = (base, count as u16);
        let f = self.st.focus;
        let mut sel = in_list(f, (base, count as u16)).then(|| (f - base) as usize);
        if let (Some(i), Some(k)) = (sel, self.key) {
            let to = match k {
                Key::Up => (i + count - 1) % count,
                Key::Down => (i + 1) % count,
                _ => i,
            };
            self.st.focus = base + to as u16;
            sel = Some(to);
        }
        sc.top = scroll_into_view(sc.top, sel.unwrap_or(sc.top), n, count);
        let bar = count > n;
        let w = area.w.saturating_sub(SHADOW + if bar { BAR_W + SHADOW } else { 0 });
        for i in 0..n {
            item(
                self,
                sc.top + i,
                Rect::new(
                    area.x,
                    area.y.saturating_add((i as i32).saturating_mul(row_h.saturating_add(SHADOW))),
                    w,
                    row_h,
                ),
            );
        }
        if bar {
            self.scroll_bar(
                Rect::new(area.right().saturating_sub(BAR_W), area.y, BAR_W, area.h.saturating_sub(SHADOW)),
                sc.top,
                n,
                count,
            );
        }
    }

    /// The thumb of a window of `n` of `count` rows starting at `top`.
    fn scroll_bar(&mut self, r: Rect, top: usize, n: usize, count: usize) {
        let sig = crate::ui::sig(8, NONE, &[top as u32, n as u32, count as u32], "");
        self.widget(NONE, r, sig, |s, r, _| {
            s.fill_rect(r, dim());
            // Thumb of at least 8 px, at most the track; a track shorter than that (or negative) just shows the track.
            // i32 throughout: a track is under 2^12 px and a list under 2^16 rows, so the products stay in range, and 64-bit
            // division would link compiler-builtins' u64 divider (about 1 KB of a core app's 64 KiB text)
            let h = r.h.max(0);
            let (n, count, top) = (n as i32, count as i32, top as i32);
            let thumb = (h * n / count.max(1)).clamp(8.min(h), h);
            let y = r.y + (h - thumb) * top / (count - n).max(1);
            s.fill_rect(Rect::new(r.x, y, r.w, thumb), ink());
        });
    }
}
