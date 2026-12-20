//! One splash never mixes the two palettes (#926): the mode is latched at `begin`, so a stored theme that loads while the
//! splash runs changes nothing until the next one. Its own test binary: the mode is process-wide.
use lichen_gfx::*;

fn panel_px(a: &[u16], x: u32, y: u32) -> u16 {
    let (px, py) = to_phys(x, y);
    a[py as usize * 720 + px as usize]
}

#[test]
fn a_theme_that_loads_mid_splash_does_not_change_its_colours() {
    set_mode(Mode::Dark);
    let mut s = Splash::new();
    s.begin(4, 0);
    let mut a = vec![0u16; 720 * 720];
    render_splash(&mut Frame::new(&mut a, 720).unwrap(), &s, Draw::Frame, "fw-0123abcd");
    let dark_sheet = panel_px(&a, 2, 2);
    // the stored theme loads now
    set_mode(Mode::Light);
    render_splash(&mut Frame::new(&mut a, 720).unwrap(), &s, Draw::Segment(2, Seg::Done), "");
    assert_eq!(panel_px(&a, 2, 2), dark_sheet, "the frame is still dark");
    let r = segment_rect(s.steps(), 2);
    let (x, y) = (r.top_left.x as u32 + 6, r.top_left.y as u32 + 6);
    let done = panel_px(&a, x, y);
    // the segment took the dark set's coral, not the light set's
    let mut b = vec![0u16; 720 * 720];
    set_mode(Mode::Dark);
    let mut d = Splash::new();
    d.begin(4, 0);
    render_splash(&mut Frame::new(&mut b, 720).unwrap(), &d, Draw::Segment(2, Seg::Done), "");
    assert_eq!(done, panel_px(&b, x, y));
    // the next splash picks the new mode up
    set_mode(Mode::Light);
    let mut l = Splash::new();
    l.begin(4, 0);
    render_splash(&mut Frame::new(&mut b, 720).unwrap(), &l, Draw::Frame, "fw-0123abcd");
    assert_ne!(panel_px(&b, 2, 2), dark_sheet);
    set_mode(Mode::Dark);
}
