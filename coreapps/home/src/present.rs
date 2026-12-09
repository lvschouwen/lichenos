//! Home on the gfx v2 surface (#790, #805): the service stores a surface in the panel's scan order and Home draws into it
//! directly. The caller hands over the mapped surface as a slice; a `lichen_ui::Surface` in panel order puts each pixel where
//! the panel wants it, so there is no staging picture and no copy: a frame costs what it changed. Home keeps the unchanged
//! widgets because the surface persists between frames.
//!
//! Stated assumption (#805, owner 12-09): the core-app start hands Home its surface SHM from the System reserve (#792), so
//! Home sizes nothing but its manifest limits and allocates no frame buffer of its own.
use crate::home::Home;
use crate::platform::Platform;
use lichen_sdk::gfx::Rect;
use lichen_ui::{Key, Surface};

/// One frame: `key` applied and what changed drawn straight into `px`, the `w x h` surface in panel order (at least
/// `w * h` words). The rectangle to damage and present, or None when nothing changed. A surface of a size Home cannot
/// draw on (zero, oversized, a short slice) gives None and nothing is drawn.
pub fn render_into<P: Platform>(home: &mut Home<P>, px: &mut [u16], w: u16, h: u16, key: Option<Key>) -> Option<Rect> {
    let mut s = Surface::new_panel(px, w as u32, h as u32)?;
    let out = home.frame(&mut s, key);
    let d = out.damage?;
    // clipped to the surface: the service refuses a rectangle that leaves it
    let (x0, y0) = (d.x.max(0) as u32, d.y.max(0) as u32);
    let (x1, y1) =
        (((d.x as i64 + d.w as i64).clamp(0, w as i64)) as u32, ((d.y as i64 + d.h as i64).clamp(0, h as i64)) as u32);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    Some(Rect { x: x0 as u16, y: y0 as u16, w: (x1 - x0) as u16, h: (y1 - y0) as u16 })
}
