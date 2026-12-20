//! Scrolling lists (#652): the window follows the focus, Up and Down wrap over all rows, damage stays inside the area.
use lichen_ui::*;

#[test]
fn window_maths() {
    // 3 rows of 40 + 6 shadow fit in 150.
    assert_eq!(visible_rows(150, 40), 3);
    assert_eq!(visible_rows(10, 40), 1);
    assert_eq!(scroll_into_view(0, 0, 3, 10), 0);
    assert_eq!(scroll_into_view(0, 3, 3, 10), 1);
    assert_eq!(scroll_into_view(1, 0, 3, 10), 0);
    assert_eq!(scroll_into_view(0, 9, 3, 10), 7);
    // Everything fits, or the old top is past the end after the list shrank.
    assert_eq!(scroll_into_view(4, 1, 5, 5), 0);
    assert_eq!(scroll_into_view(9, 5, 3, 6), 3);
    assert_eq!(scroll_into_view(0, 0, 0, 0), 0);
}

const AREA: Rect = Rect::new(10, 10, 180, 140);

fn frame(buf: &mut [u16], st: &mut State, sc: &mut Scroll, key: Option<Key>, count: usize) -> Output {
    let mut s = Surface::new(buf, 200, 160, 200).unwrap();
    Ui::frame(&mut s, st, key, |ui| {
        ui.list(AREA, &mut *sc, 100, count, 40, |ui, i, r| {
            let label = format!("row {i}");
            ui.row(100 + i as u16, r, &label, "v");
        });
    })
}

#[test]
fn down_scrolls_and_wraps() {
    let mut buf = vec![0u16; 200 * 160];
    let (mut st, mut sc) = (State::new(), Scroll::default());
    frame(&mut buf, &mut st, &mut sc, None, 8);
    assert_eq!((st.focus(), sc.top), (100, 0));
    for want in [101, 102] {
        frame(&mut buf, &mut st, &mut sc, Some(Key::Down), 8);
        assert_eq!((st.focus(), sc.top), (want, 0));
    }
    // Past the third row the window moves by one.
    frame(&mut buf, &mut st, &mut sc, Some(Key::Down), 8);
    assert_eq!((st.focus(), sc.top), (103, 1));
    for _ in 0..4 {
        frame(&mut buf, &mut st, &mut sc, Some(Key::Down), 8);
    }
    assert_eq!((st.focus(), sc.top), (107, 5));
    // The last row wraps to the first, and Up from the first to the last.
    frame(&mut buf, &mut st, &mut sc, Some(Key::Down), 8);
    assert_eq!((st.focus(), sc.top), (100, 0));
    frame(&mut buf, &mut st, &mut sc, Some(Key::Up), 8);
    assert_eq!((st.focus(), sc.top), (107, 5));
}

#[test]
fn enter_reports_the_row_and_damage_stays_in_the_area() {
    let mut buf = vec![0u16; 200 * 160];
    let (mut st, mut sc) = (State::new(), Scroll::default());
    frame(&mut buf, &mut st, &mut sc, None, 8);
    frame(&mut buf, &mut st, &mut sc, Some(Key::Down), 8);
    let o = frame(&mut buf, &mut st, &mut sc, Some(Key::Enter), 8);
    assert_eq!(o.activated, Some(101));
    // A focus move inside the window repaints two rows, not the list.
    let o = frame(&mut buf, &mut st, &mut sc, Some(Key::Down), 8);
    let d = o.damage.unwrap();
    assert!(d.h <= 2 * 46 + 46, "{d:?}");
    assert_eq!(d.intersect(AREA), d);
}

#[test]
fn short_list_has_no_bar_and_empty_list_is_fine() {
    let mut buf = vec![0u16; 200 * 160];
    let (mut st, mut sc) = (State::new(), Scroll::default());
    frame(&mut buf, &mut st, &mut sc, None, 3);
    // No bar: the right edge band of the area beside an unfocused row is still the sheet.
    let s = Surface::new(&mut buf, 200, 160, 200).unwrap();
    assert_eq!(s.pixel(AREA.right() - 3, AREA.y + 46 + 20), Some(raw_bg()));
    let (mut st2, mut sc2) = (State::new(), Scroll::default());
    let mut buf2 = vec![0u16; 200 * 160];
    let o = frame(&mut buf2, &mut st2, &mut sc2, Some(Key::Down), 0);
    assert_eq!(o.activated, None);
    assert_eq!(st2.focus(), NONE);
}

#[test]
fn shrinking_list_clamps_the_window() {
    let mut buf = vec![0u16; 200 * 160];
    let (mut st, mut sc) = (State::new(), Scroll::default());
    frame(&mut buf, &mut st, &mut sc, None, 8);
    for _ in 0..5 {
        frame(&mut buf, &mut st, &mut sc, Some(Key::Down), 8);
    }
    assert_eq!(sc.top, 3);
    frame(&mut buf, &mut st, &mut sc, None, 4);
    assert_eq!(sc.top, 1);
    assert!(st.focus() == NONE || (100..104).contains(&st.focus()));
}

fn raw_bg() -> u16 {
    use embedded_graphics::prelude::RawData;
    embedded_graphics::pixelcolor::raw::RawU16::from(bg()).into_inner()
}

#[test]
fn long_list_shows_a_bar_in_that_band() {
    let mut buf = vec![0u16; 200 * 160];
    let (mut st, mut sc) = (State::new(), Scroll::default());
    frame(&mut buf, &mut st, &mut sc, None, 8);
    let s = Surface::new(&mut buf, 200, 160, 200).unwrap();
    assert_ne!(s.pixel(AREA.right() - 3, AREA.y + 46 + 20), Some(raw_bg()));
}
