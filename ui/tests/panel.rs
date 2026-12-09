//! A panel-order surface (#805): the same drawing as an upright one, stored the way the panel scans (column x is the run of
//! h pixels at (w - 1 - x) * h), so an app draws straight into a mapped gfx surface.
use embedded_graphics::pixelcolor::Rgb565;
use lichen_ui::*;

const W: u32 = 40;
const H: u32 = 30;

/// Draw one scene (fills, an outline, a sprite with and without a mask, text, a clip window) on `s`.
fn scene(s: &mut Surface) {
    s.fill_rect(Rect::new(0, 0, W as i32, H as i32), Rgb565::new(1, 2, 3));
    s.fill_rect(Rect::new(3, 4, 20, 9), Rgb565::new(31, 0, 0));
    s.stroke_rect(Rect::new(5, 6, 30, 18), 2, Rgb565::new(0, 63, 0));
    let px: Vec<u16> = (1..=12).collect();
    let sp = Sprite::new(4, 3, &px, Mask::None).unwrap();
    s.blit(30, 20, &sp);
    s.blit(-2, -1, &sp); // clipped at the top left
    let bits = [0b1010_0000u8, 0b0101_0000, 0b1010_0000];
    let masked = Sprite::new(4, 3, &px, Mask::Bits(&bits)).unwrap();
    s.blit(10, 22, &masked);
    s.text(2, 12, "Hi", TextSize::Body, Rgb565::new(31, 63, 31));
    s.set_clip(Rect::new(20, 0, 10, 10));
    s.fill_rect(Rect::new(0, 0, W as i32, H as i32), Rgb565::new(0, 0, 31));
    s.clear_clip();
}

#[test]
fn a_panel_surface_draws_what_an_upright_one_draws_rotated() {
    let mut up = vec![0u16; (W * H) as usize];
    scene(&mut Surface::new(&mut up, W, H, W as usize).unwrap());
    let mut pan = vec![0u16; (W * H) as usize];
    let mut ps = Surface::new_panel(&mut pan, W, H).unwrap();
    scene(&mut ps);
    for y in 0..H as usize {
        for x in 0..W as usize {
            assert_eq!(pan[panel_index(W as usize, H as usize, x, y)], up[y * W as usize + x], "({x}, {y})");
            assert_eq!(ps_pixel(&mut pan, x, y), up[y * W as usize + x]);
        }
    }
}

fn ps_pixel(pan: &mut [u16], x: usize, y: usize) -> u16 {
    Surface::new_panel(pan, W, H).unwrap().pixel(x as i32, y as i32).unwrap()
}

#[test]
fn a_panel_fill_is_one_run_per_column() {
    let mut pan = vec![0u16; (W * H) as usize];
    let mut s = Surface::new_panel(&mut pan, W, H).unwrap();
    s.fill_rect(Rect::new(2, 3, 1, 4), Rgb565::new(31, 0, 0));
    let v = pan[panel_index(W as usize, H as usize, 2, 3)];
    assert_ne!(v, 0);
    let col = (W as usize - 1 - 2) * H as usize;
    assert!(pan[col + 3..col + 7].iter().all(|&p| p == v));
    assert_eq!(pan.iter().filter(|&&p| p != 0).count(), 4);
}

#[test]
fn a_panel_surface_needs_all_its_words() {
    let mut short = vec![0u16; (W * H) as usize - 1];
    assert!(Surface::new_panel(&mut short, W, H).is_none());
    let mut ok = vec![0u16; (W * H) as usize];
    assert!(Surface::new_panel(&mut ok, 0, H).is_none());
    assert!(Surface::new_panel(&mut ok, 5000, 1).is_none());
    assert!(Surface::new_panel(&mut ok, W, H).is_some());
}

/// #805 L2: the compositor in `Layout::Panel` reads a surface at the same index a panel `Surface` writes it, so what Home
/// draws is what the compositor shows (a direct pin of the ui, gfx and SDK copies of the arithmetic).
#[test]
fn a_panel_surface_is_what_the_panel_layout_compositor_reads() {
    use lichen_gfx::{Compositor, Layout};
    let mut pan = vec![0u16; (W * H) as usize];
    let mut s = Surface::new_panel(&mut pan, W, H).unwrap();
    for y in 0..H as i32 {
        for x in 0..W as i32 {
            // a colour that differs at every pixel (W * H is under 2^16)
            s.fill_rect(
                Rect::new(x, y, 1, 1),
                Rgb565::from(embedded_graphics::pixelcolor::raw::RawU16::new((y * W as i32 + x + 1) as u16)),
            );
        }
    }
    let want: Vec<u16> =
        (0..H as i32).flat_map(|y| (0..W as i32).map(move |x| (y, x))).map(|(y, x)| s.pixel(x, y).unwrap()).collect();
    let mut c = Compositor::new().with_layout(Layout::Panel);
    let id = c.create(1, W, H).unwrap();
    c.present(id, 1).unwrap();
    for y in 0..H as i32 {
        for x in 0..W as i32 {
            assert_eq!(
                c.pixel_at(x, y, |_| Some(&pan[..])),
                want[(y as usize) * W as usize + x as usize],
                "({x}, {y})"
            );
        }
    }
}
