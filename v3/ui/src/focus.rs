//! Focus: which widget has it and where a key moves it. Spatial, so grids, lists and button rows all work from the
//! rectangles the widgets registered; no order list to keep in sync.
use crate::geom::Rect;

/// The keys the UI takes (#633 maps the badge's keys to these).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Back,
}

/// "No widget": the id of non-focusable widgets, and the focus before the first one registers.
pub const NONE: u16 = u16::MAX;

/// The focusable `(id, rect)` that an arrow key moves `cur` to. The nearest widget in the key's direction wins (an
/// off-axis offset counts double, so Down in a grid stays in its column); with none that way, focus wraps to the
/// far side on the same line. Stays on `cur` when nothing else lines up (a list has no left or right) or `cur` is
/// not among the items. Enter and Back do not move focus.
pub fn navigate(items: &[(u16, Rect)], cur: u16, key: Key) -> u16 {
    let (dx, dy) = match key {
        Key::Up => (0, -1),
        Key::Down => (0, 1),
        Key::Left => (-1, 0),
        Key::Right => (1, 0),
        Key::Enter | Key::Back => return cur,
    };
    let Some(&(_, from)) = items.iter().find(|(id, _)| *id == cur) else { return cur };
    let (fx, fy) = from.centre();
    // Distance along the key's axis (positive = that way) and across it.
    let axes = |r: &Rect| {
        let (x, y) = r.centre();
        let (ax, ay) = ((x - fx) as i64, (y - fy) as i64);
        (ax * dx + ay * dy, (ax * dy + ay * dx).abs())
    };
    let ahead = items
        .iter()
        .filter(|(id, _)| *id != cur)
        .map(|(id, r)| (*id, axes(r)))
        .filter(|(_, (along, _))| *along > 0)
        .min_by_key(|(_, (along, across))| (along + 2 * across, *across));
    if let Some((id, _)) = ahead {
        return id;
    }
    // Wrap: among the widgets behind, the one most in line, farthest first.
    items
        .iter()
        .filter(|(id, _)| *id != cur)
        .map(|(id, r)| (*id, axes(r)))
        .filter(|(_, (along, _))| *along < 0)
        .min_by_key(|(_, (along, across))| (*across, *along))
        .map_or(cur, |(id, _)| id)
}
