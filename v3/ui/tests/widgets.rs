//! Pixels, damage and actions of a frame (#652). Goldens are ASCII maps: `.` sheet, `H` hue, `I` ink.
use embedded_graphics::prelude::RawData;
use lichen_ui::*;

const W: u32 = 24;
const H: u32 = 20;

fn ascii(s: &Surface, hue: u16) -> String {
    let mut out = String::new();
    for y in 0..H as i32 {
        for x in 0..W as i32 {
            let p = s.pixel(x, y).unwrap();
            out.push(match p {
                p if p == raw(BG) => '.',
                p if p == raw(INK) => 'I',
                p if p == hue => 'H',
                _ => '?',
            });
        }
        out.push('\n');
    }
    out
}

fn raw(c: embedded_graphics::pixelcolor::Rgb565) -> u16 {
    embedded_graphics::pixelcolor::raw::RawU16::from(c).into_inner()
}

fn rows(spec: &[(usize, &str)]) -> String {
    spec.iter().map(|(n, r)| format!("{r}\n").repeat(*n)).collect()
}

const C1: Rect = Rect::new(2, 2, 12, 8);

#[test]
fn focused_card_has_shadow_and_outline() {
    let mut buf = vec![0u16; (W * H) as usize];
    let mut s = Surface::new(&mut buf, W, H, W as usize).unwrap();
    let mut st = State::new();
    let mut ui = Ui::begin(&mut s, &mut st, None);
    ui.card(1, C1, "", Hue::Coral);
    ui.end();
    let want = rows(&[
        (2, "........................"),
        (2, "..IIIIIIIIIIII.........."),
        (4, "..IIHHHHHHHHII.........."),
        (2, "..IIIIIIIIIIIIIIIIII...."),
        (6, "........IIIIIIIIIIII...."),
        (4, "........................"),
    ]);
    assert_eq!(ascii(&s, raw(Hue::Coral.colour())), want);
}

#[test]
fn unfocused_card_is_flat() {
    let mut buf = vec![0u16; (W * H) as usize];
    let mut s = Surface::new(&mut buf, W, H, W as usize).unwrap();
    let mut st = State::new();
    st.set_focus(2);
    let mut ui = Ui::begin(&mut s, &mut st, None);
    ui.card(1, C1, "", Hue::Coral);
    ui.card(2, Rect::new(16, 14, 6, 4), "", Hue::Sky);
    ui.end();
    let h = raw(Hue::Coral.colour());
    for y in 0..H as i32 {
        for x in 0..W as i32 {
            let inside = (2..14).contains(&x) && (2..10).contains(&y);
            if (14..24).contains(&x) || y >= 12 {
                continue; // card 2's area
            }
            assert_eq!(s.pixel(x, y).unwrap(), if inside { h } else { raw(BG) }, "({x},{y})");
        }
    }
}

fn run(buf: &mut [u16], st: &mut State, key: Option<Key>, wide: bool) -> Output {
    let mut s = Surface::new(buf, 200, 100, 200).unwrap();
    let mut ui = Ui::begin(&mut s, st, key);
    ui.card(1, Rect::new(10, 10, 80, 60), "A", Hue::Coral);
    ui.card(2, Rect::new(106, 10, if wide { 90 } else { 80 }, 60), "B", Hue::Sun);
    ui.end()
}

#[test]
fn first_frame_damages_everything_then_nothing() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    let o = run(&mut buf, &mut st, None, false);
    assert_eq!(o.damage, Some(Rect::new(0, 0, 200, 100)));
    let o = run(&mut buf, &mut st, None, false);
    assert_eq!(o.damage, None);
    assert_eq!(o.activated, None);
    assert!(!o.back);
}

#[test]
fn focus_move_damages_only_the_two_cards() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    run(&mut buf, &mut st, None, false);
    assert_eq!(st.focus(), 1);
    let o = run(&mut buf, &mut st, Some(Key::Right), false);
    assert_eq!(st.focus(), 2);
    // Card 1 with its shadow to card 2 with its shadow.
    assert_eq!(o.damage, Some(Rect::new(10, 10, 106 + 80 + 6 - 10, 66)));
}

#[test]
fn a_resized_widget_repaints_old_and_new_box() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    run(&mut buf, &mut st, None, false);
    let o = run(&mut buf, &mut st, None, true);
    assert_eq!(o.damage, Some(Rect::new(106, 10, 96, 66)));
}

#[test]
fn enter_reports_the_focused_id_and_back_the_flag() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    run(&mut buf, &mut st, None, false);
    run(&mut buf, &mut st, Some(Key::Right), false);
    let o = run(&mut buf, &mut st, Some(Key::Enter), false);
    assert_eq!(o.activated, Some(2));
    assert_eq!(o.damage, None);
    assert!(run(&mut buf, &mut st, Some(Key::Back), false).back);
}

#[test]
fn removed_trailing_widget_is_cleared_and_focus_recovers() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    run(&mut buf, &mut st, None, false);
    run(&mut buf, &mut st, Some(Key::Right), false);
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    let mut ui = Ui::begin(&mut s, &mut st, None);
    ui.card(1, Rect::new(10, 10, 80, 60), "A", Hue::Coral);
    let o = ui.end();
    assert_eq!(o.damage, Some(Rect::new(106, 10, 86, 66)));
    assert_eq!(s.pixel(120, 30), Some(raw(BG)));
    assert_eq!(st.focus(), NONE);
    // The next frame lands focus on the first widget again.
    run(&mut buf, &mut st, None, false);
    assert_eq!(st.focus(), 1);
}

#[test]
fn text_is_clipped_to_its_widget() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    let mut ui = Ui::begin(&mut s, &mut st, None);
    ui.row(1, Rect::new(10, 10, 100, 30), "a label far too long to fit in the row", "ok");
    ui.end();
    // Nothing right of the row and its shadow was touched.
    for y in 0..100 {
        for x in 117..200 {
            assert_eq!(s.pixel(x, y), Some(raw(BG)), "({x},{y})");
        }
    }
}

#[test]
fn toggle_state_changes_pixels_and_damage() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    let frame = |buf: &mut [u16], st: &mut State, on| {
        let mut s = Surface::new(buf, 200, 100, 200).unwrap();
        let mut ui = Ui::begin(&mut s, st, None);
        ui.toggle(1, Rect::new(10, 10, 160, 40), "Wi-Fi", on);
        ui.end()
    };
    frame(&mut buf, &mut st, false);
    let o = frame(&mut buf, &mut st, true);
    assert_eq!(o.damage, Some(Rect::new(10, 10, 166, 46)));
    assert_eq!(frame(&mut buf, &mut st, true).damage, None);
}

#[test]
fn widgets_past_the_table_still_draw() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    let mut ui = Ui::begin(&mut s, &mut st, None);
    for _ in 0..MAX_WIDGETS + 3 {
        ui.label(Rect::new(0, 0, 100, 20), "x", TextSize::Body, false);
    }
    ui.card(9, Rect::new(10, 40, 40, 40), "", Hue::Sun);
    ui.end();
    assert_eq!(s.pixel(30, 60), Some(raw(Hue::Sun.colour())));
}

#[test]
fn surface_rejects_bad_geometry() {
    let mut b = vec![0u16; 100];
    assert!(Surface::new(&mut b, 10, 10, 10).is_some());
    assert!(Surface::new(&mut b, 10, 10, 9).is_none());
    assert!(Surface::new(&mut b, 10, 11, 10).is_none());
    assert!(Surface::new(&mut b, 0, 10, 10).is_none());
    assert!(Surface::new(&mut b, 10, 10, 12).is_none());
}
