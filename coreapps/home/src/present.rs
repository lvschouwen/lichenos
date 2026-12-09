//! Home on the gfx v2 surface (#790): the service stores a surface in the panel's scan order, while lichen-ui draws
//! upright. Home draws into an upright staging picture (it keeps the unchanged widgets between frames) and copies the
//! damaged rectangle into the surface rotated (`PanelPixels::blit_upright`), so a frame costs what it changed.
use crate::home::Home;
use crate::platform::Platform;
use lichen_sdk::gfx::{PanelPixels, Rect};
use lichen_ui::{Key, Surface};

/// One frame: `key` applied, what changed drawn upright into `stage` (at least `w * h` words, `w` the surface's
/// width), and that rectangle copied into `panel`. The rectangle to damage and present, or None when nothing
/// changed. A surface or staging picture of a size Home cannot draw on gives None (nothing is drawn).
pub fn render<P: Platform>(
    home: &mut Home<P>,
    stage: &mut [u16],
    panel: &mut PanelPixels,
    key: Option<Key>,
) -> Option<Rect> {
    let (w, h) = panel.size();
    let mut s = Surface::new(stage, w as u32, h as u32, w as usize)?;
    let out = home.frame(&mut s, key);
    let d = out.damage?;
    // clipped to the surface: the service refuses a rectangle that leaves it
    let (x0, y0) = (d.x.max(0) as u32, d.y.max(0) as u32);
    let (x1, y1) =
        (((d.x as i64 + d.w as i64).clamp(0, w as i64)) as u32, ((d.y as i64 + d.h as i64).clamp(0, h as i64)) as u32);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let r = Rect { x: x0 as u16, y: y0 as u16, w: (x1 - x0) as u16, h: (y1 - y0) as u16 };
    panel.blit_upright(stage, w as usize, r);
    Some(r)
}
