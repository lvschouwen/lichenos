//! The poster-wall home grid of #652: six cards, rendered at the panel size, written as a .ppm for a look.
use lichen_ui::*;

const N: u32 = 720;

#[test]
fn home_grid_renders_six_cards() {
    let mut buf = vec![0u16; (N * N) as usize];
    let mut s = Surface::new(&mut buf, N, N, N as usize).unwrap();
    let mut st = State::new();
    let apps = [
        ("Status", Hue::Sky),
        ("Settings", Hue::Sun),
        ("Updater", Hue::Coral),
        ("MeshCore", Hue::Sky),
        ("Files", Hue::Sun),
        ("About", Hue::Coral),
    ];
    let grid = Grid::new(Rect::new(36, 130, 648, 554), 2, 3, 12);
    // Right, Down, Enter: focus lands on card 3 and activates it.
    let mut out = None;
    for key in [None, Some(Key::Right), Some(Key::Down), Some(Key::Enter)] {
        out = Some(Ui::frame(&mut s, &mut st, key, |ui| {
            ui.heading(Rect::new(36, 36, 648, 60), "Lichen OS", "Home");
            for (i, (name, hue)) in apps.iter().enumerate() {
                ui.card(i as u16, grid.cell(i), name, *hue);
            }
        }));
    }
    let out = out.unwrap();
    assert_eq!(out.activated, Some(3));
    // The focused card carries the shadow: ink just right of and below its box.
    let c = grid.cell(3);
    assert_eq!(s.pixel(c.right() + 2, c.y + 20), Some(ink_raw()));
    assert_eq!(s.pixel(c.x + 20, c.bottom() + 2), Some(ink_raw()));
    // A card that is not focused has none.
    let c0 = grid.cell(0);
    assert_ne!(s.pixel(c0.right() + 2, c0.y + 20), Some(ink_raw()));

    let mut ppm = format!("P6\n{N} {N}\n255\n").into_bytes();
    for y in 0..N as i32 {
        for x in 0..N as i32 {
            let p = s.pixel(x, y).unwrap();
            let (r, g, b) = ((p >> 11) & 31, (p >> 5) & 63, p & 31);
            ppm.extend([(r << 3 | r >> 2) as u8, (g << 2 | g >> 4) as u8, (b << 3 | b >> 2) as u8]);
        }
    }
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    std::fs::write(dir.join("home-grid.ppm"), ppm).unwrap();
}

/// The ink of the palette in force as raw RGB565.
fn ink_raw() -> u16 {
    use embedded_graphics::prelude::RawData;
    embedded_graphics::pixelcolor::raw::RawU16::from(ink()).into_inner()
}
