//! The palette mode (#926): dark is the default, and switching it repaints the whole surface in the other colours. One
//! test function, because the mode is process-wide and tests of one binary run in parallel.
use embedded_graphics::pixelcolor::raw::{RawData, RawU16};
use lichen_ui::*;

fn raw(c: embedded_graphics::pixelcolor::Rgb565) -> u16 {
    RawU16::from(c).into_inner()
}

fn draw(buf: &mut [u16], st: &mut State) -> Output {
    let mut s = Surface::new(buf, 120, 60, 120).unwrap();
    Ui::frame(&mut s, st, None, |ui| {
        ui.card(1, Rect::new(10, 10, 60, 30), "A", Hue::Sun);
    })
}

#[test]
fn dark_is_the_default_and_switching_repaints_every_pixel() {
    assert_eq!(mode(), Mode::Dark);
    let mut buf = vec![0u16; 120 * 60];
    let mut st = State::new();
    draw(&mut buf, &mut st);
    assert_eq!(buf[0], raw(DARK.bg));
    assert!(buf.contains(&raw(DARK.sun)));
    // nothing changed: nothing is repainted
    assert_eq!(draw(&mut buf, &mut st).damage, None);

    // the registry value decides at startup; an unknown or missing one keeps dark
    set_from_setting(Some(b"sepia"));
    assert_eq!(mode(), Mode::Dark);
    set_from_setting(Some(b"light"));
    assert_eq!(mode(), Mode::Light);
    let out = draw(&mut buf, &mut st);
    assert!(out.damage.is_some(), "a mode change repaints without an invalidate");
    assert_eq!(buf[0], raw(LIGHT.bg));
    assert!(buf.contains(&raw(LIGHT.sun)));
    assert!(!buf.contains(&raw(DARK.bg)) && !buf.contains(&raw(DARK.sun)), "no dark pixel is left behind");
    set_from_setting(None);
    assert_eq!(mode(), Mode::Dark);
}
