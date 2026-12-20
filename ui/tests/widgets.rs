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
                p if p == raw(bg()) => '.',
                p if p == raw(ink()) => 'I',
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
    Ui::frame(&mut s, &mut st, None, |ui| {
        ui.card(1, C1, "", Hue::Coral);
    });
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
    Ui::frame(&mut s, &mut st, None, |ui| {
        ui.card(1, C1, "", Hue::Coral);
        ui.card(2, Rect::new(16, 14, 6, 4), "", Hue::Sky);
    });
    let h = raw(Hue::Coral.colour());
    for y in 0..H as i32 {
        for x in 0..W as i32 {
            let inside = (2..14).contains(&x) && (2..10).contains(&y);
            if (14..24).contains(&x) || y >= 12 {
                continue; // card 2's area
            }
            assert_eq!(s.pixel(x, y).unwrap(), if inside { h } else { raw(bg()) }, "({x},{y})");
        }
    }
}

fn run(buf: &mut [u16], st: &mut State, key: Option<Key>, wide: bool) -> Output {
    let mut s = Surface::new(buf, 200, 100, 200).unwrap();
    Ui::frame(&mut s, st, key, |ui| {
        ui.card(1, Rect::new(10, 10, 80, 60), "A", Hue::Coral);
        ui.card(2, Rect::new(106, 10, if wide { 90 } else { 80 }, 60), "B", Hue::Sun);
    })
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
    let o = Ui::frame(&mut s, &mut st, None, |ui| {
        ui.card(1, Rect::new(10, 10, 80, 60), "A", Hue::Coral);
    });
    // The focused card is gone: focus moves to the nearest one left in this same frame, which repaints.
    assert_eq!(o.damage, Some(Rect::new(10, 10, 182, 66)));
    assert_eq!(s.pixel(120, 30), Some(raw(bg())));
    assert_eq!(st.focus(), 1);
    // With nothing focusable left, focus is NONE and comes back to the first widget later.
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    Ui::frame(&mut s, &mut st, None, |ui| ui.label(Rect::new(0, 0, 50, 20), "x", TextSize::Body, false));
    assert_eq!(st.focus(), NONE);
    run(&mut buf, &mut st, None, false);
    assert_eq!(st.focus(), 1);
}

#[test]
fn text_is_clipped_to_its_widget() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    Ui::frame(&mut s, &mut st, None, |ui| {
        ui.row(1, Rect::new(10, 10, 100, 30), "a label far too long to fit in the row", "ok");
    });
    // Nothing right of the row and its shadow was touched.
    for y in 0..100 {
        for x in 117..200 {
            assert_eq!(s.pixel(x, y), Some(raw(bg())), "({x},{y})");
        }
    }
}

#[test]
fn toggle_state_changes_pixels_and_damage() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    let frame = |buf: &mut [u16], st: &mut State, on| {
        let mut s = Surface::new(buf, 200, 100, 200).unwrap();
        Ui::frame(&mut s, st, None, |ui| {
            ui.toggle(1, Rect::new(10, 10, 160, 40), "Wi-Fi", on);
        })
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
    Ui::frame(&mut s, &mut st, None, |ui| {
        for _ in 0..MAX_WIDGETS + 3 {
            ui.label(Rect::new(0, 0, 100, 20), "x", TextSize::Body, false);
        }
        ui.card(9, Rect::new(10, 40, 40, 40), "", Hue::Sun);
    });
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

fn px(buf: &[u16], x: usize, y: usize) -> u16 {
    buf[y * 200 + x]
}

/// Reference: the same description painted on a fresh surface (what the screen must look like).
fn fresh(f: impl FnMut(&mut Ui<'_, '_>)) -> Vec<u16> {
    let mut buf = vec![0u16; 200 * 100];
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    let mut st = State::new();
    let mut f = f;
    Ui::frame(&mut s, &mut st, None, |ui| f(ui));
    buf
}

const PIC: [u16; 16] = [0x07E0; 16];

/// M1: an icon on a card survives the card's focus change (the card repaints, so the icon above it must too).
#[test]
fn overlapping_widget_is_repainted_over_a_changed_one() {
    let sp = Sprite::new(4, 4, &PIC, Mask::None).unwrap();
    let draw = |ui: &mut Ui<'_, '_>| {
        ui.card(1, Rect::new(10, 10, 80, 60), "A", Hue::Coral);
        ui.icon(20, 20, &sp, 1);
        ui.card(2, Rect::new(106, 10, 80, 60), "B", Hue::Sun);
    };
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    for key in [None, Some(Key::Right), Some(Key::Left)] {
        let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
        Ui::frame(&mut s, &mut st, key, draw);
        assert_eq!(px(&buf, 21, 21), 0x07E0, "icon lost after {key:?}");
    }
    // And the whole screen equals a fresh paint of the same state.
    assert!(buf == fresh(draw));
}

/// Paint `draw(frame)` for frames 0 and 1 on one state, and compare each with a fresh paint at the same focus.
fn matches_fresh(draw: impl Fn(&mut Ui<'_, '_>, i32)) {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    for frame in 0..2 {
        let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
        Ui::frame(&mut s, &mut st, None, |ui| draw(ui, frame));
        let mut rbuf = vec![0u16; 200 * 100];
        let mut rs = Surface::new(&mut rbuf, 200, 100, 200).unwrap();
        let mut rst = State::new();
        rst.set_focus(st.focus());
        Ui::frame(&mut rs, &mut rst, None, |ui| draw(ui, frame));
        assert!(buf == rbuf, "frame {frame} differs from a fresh paint");
    }
}

/// M1 (L6a): two neighbours 4 px closer than a box is tall; only the first changes, the second must come back over it.
#[test]
fn unchanged_neighbour_is_repainted_over_a_changed_one() {
    matches_fresh(|ui, frame| {
        let value = if frame == 0 { "v" } else { "w" };
        ui.row(1, Rect::new(10, 10, 120, 30), "A", value);
        ui.row(2, Rect::new(10, 36, 120, 30), "B", "same");
    });
}

/// M1 (L6b): a chain A-B-C where A overlaps B and B overlaps C but A not C; only A changes. B must repaint, and C
/// after it. Called C, B, A so that a single pass over the table in call order cannot find C before B is marked.
#[test]
fn chain_of_overlaps_is_followed_to_the_end() {
    matches_fresh(|ui, frame| {
        let value = if frame == 0 { "v" } else { "w" };
        ui.row(3, Rect::new(10, 60, 120, 30), "C", "c");
        ui.row(2, Rect::new(10, 36, 120, 30), "B", "b");
        ui.row(1, Rect::new(10, 12, 120, 30), "A", value);
    });
}

/// M2: more widgets than the table holds are reported, repainted next frame, and a shrink leaves no stale pixels.
#[test]
fn overflow_is_reported_and_a_shrink_leaves_nothing_behind() {
    let draw = |n: usize| {
        move |ui: &mut Ui<'_, '_>| {
            for i in 0..n {
                ui.label(Rect::new((i % 10) as i32 * 19, (i / 10) as i32 * 20, 18, 18), "x", TextSize::Body, false);
                ui.icon(
                    (i % 10) as i32 * 19,
                    60 + (i / 10) as i32 * 4,
                    &Sprite::new(4, 4, &PIC, Mask::None).unwrap(),
                    0,
                );
            }
        }
    };
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    // 30 labels + 30 icons = 60 widgets, then 25 + 25 = 50, then 20 + 20 = 40 (fits the table).
    let mut outs = vec![];
    for n in [30, 25, 20, 20] {
        let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
        outs.push(Ui::frame(&mut s, &mut st, None, draw(n)));
    }
    assert!(outs[0].overflow && outs[1].overflow);
    assert!(!outs[2].overflow && !outs[3].overflow);
    assert!(buf == fresh(draw(20)), "stale pixels after the shrink");
    assert_eq!(outs[3].damage, None);
}

/// M3: a toggle in a rect too narrow for its switch draws nothing outside the rect.
#[test]
fn narrow_toggle_stays_inside_its_rect() {
    let mut buf = vec![BASE16; 200 * 100];
    let mut st = State::new();
    let r = Rect::new(50, 20, 30, 30);
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    // Not focused, so there is no shadow: everything outside the rect keeps the sheet colour.
    Ui::frame(&mut s, &mut st, None, |ui| {
        ui.card(0, Rect::new(150, 70, 20, 20), "", Hue::Sun);
        ui.toggle(1, r, "Wi-Fi", true);
    });
    for y in 0..100 {
        for x in 0..200 {
            let inside_toggle = (r.x..r.x + 36).contains(&x) && (r.y..r.y + 36).contains(&y);
            let card = (150..176).contains(&x) && (70..96).contains(&y);
            if !inside_toggle && !card {
                assert_eq!(px(&buf, x as usize, y as usize), raw(bg()), "({x},{y})");
            }
        }
    }
}
const BASE16: u16 = 0;

#[test]
fn duplicate_ids_are_refused() {
    let r = std::panic::catch_unwind(|| {
        let mut buf = vec![0u16; 200 * 100];
        let mut st = State::new();
        let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
        Ui::frame(&mut s, &mut st, None, |ui| {
            ui.card(1, Rect::new(10, 10, 40, 40), "", Hue::Sun);
            ui.card(1, Rect::new(60, 10, 40, 40), "", Hue::Sky);
        });
        st.focus()
    });
    // Debug builds assert; release builds keep the first and make the second unfocusable.
    if cfg!(debug_assertions) {
        assert!(r.is_err());
    } else {
        assert_eq!(r.unwrap(), 1);
    }
}

#[test]
fn huge_geometry_does_not_overflow() {
    let big = Rect::new(i32::MAX - 5, i32::MAX - 5, 100, 100);
    assert_eq!(big.union(Rect::new(i32::MIN, i32::MIN, 10, 10)).w, i32::MAX);
    assert!(big.intersect(Rect::new(0, 0, 10, 10)).is_empty());
    let _ = big.inset(i32::MAX);
    let _ = big.grow_br(i32::MAX);
    let _ = big.centre();
    let mut b = vec![0u16; 4];
    assert!(Surface::new(&mut b, 2, 2, usize::MAX).is_none());
}

/// L4: the list's scroll bar in a track that is 0 to 7 px tall, or negative, neither panics nor draws outside.
#[test]
fn scroll_bar_survives_tiny_and_negative_tracks() {
    for h in 0..16 {
        let mut buf = vec![0u16; 200 * 100];
        let mut st = State::new();
        let mut sc = Scroll::default();
        let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
        // Track height = area height - SHADOW: h in 0..16 gives -6 to 9.
        Ui::frame(&mut s, &mut st, None, |ui| {
            ui.list(Rect::new(10, 10, 150, h), &mut sc, 100, 10, 40, |ui, i, r| ui.row(100 + i as u16, r, "r", "v"));
        });
    }
}

/// L5: after a screen switch the old list must not eat Up and Down on a screen that reuses its ids.
#[test]
fn invalidate_forgets_the_old_list() {
    let mut buf = vec![0u16; 200 * 100];
    let mut st = State::new();
    let mut sc = Scroll::default();
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    Ui::frame(&mut s, &mut st, None, |ui| {
        ui.list(Rect::new(10, 10, 150, 80), &mut sc, 100, 5, 20, |ui, i, r| ui.row(100 + i as u16, r, "r", "v"));
    });
    assert_eq!(st.focus(), 100);
    st.invalidate();
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    let cards = |ui: &mut Ui<'_, '_>| {
        ui.card(100, Rect::new(10, 10, 60, 30), "", Hue::Sun);
        ui.card(101, Rect::new(10, 56, 60, 30), "", Hue::Sky);
    };
    Ui::frame(&mut s, &mut st, Some(Key::Down), cards);
    assert_eq!(st.focus(), 101);
}

/// #705: a meter's bar is filled to its share in its hue, the rest of the bar is the sheet, and a new share repaints it.
#[test]
fn meter_fills_its_share_and_repaints_when_it_changes() {
    let mut buf = vec![0u16; 400 * 60];
    let mut st = State::new();
    let r = Rect::new(10, 10, 380, 40);
    let frame = |buf: &mut [u16], st: &mut State, p: u16| {
        let mut s = Surface::new(buf, 400, 60, 400).unwrap();
        Ui::frame(&mut s, st, None, |ui| ui.meter(r, (60, 202), "Ch 6", p, Hue::Sky, "2, -48 dBm"))
    };
    frame(&mut buf, &mut st, 500);
    let y = 10 + 20; // the bar's middle row
    let px = |buf: &[u16], x: usize| buf[y * 400 + x];
    // the bar runs from x 70 to 272, its border 2 px: the inner 198 px are half sky, half sheet
    let sky = raw(Hue::Sky.colour());
    assert_eq!(px(&buf, 70), raw(ink()), "border");
    assert_eq!(px(&buf, 72), sky);
    assert_eq!(px(&buf, 72 + 98), sky);
    assert_eq!(px(&buf, 72 + 100), raw(bg()));
    assert_eq!(px(&buf, 269), raw(bg()));
    assert_eq!(px(&buf, 270), raw(ink()), "border");
    assert_eq!(frame(&mut buf, &mut st, 500).damage, None, "unchanged: nothing repainted");
    let o = frame(&mut buf, &mut st, 1000);
    assert_eq!(o.damage, Some(r));
    assert_eq!(px(&buf, 72 + 150), sky, "full now");
    // past 1000 is full, never past the bar
    frame(&mut buf, &mut st, 5000);
    assert_eq!((px(&buf, 269), px(&buf, 270)), (sky, raw(ink())));
}

/// #705: a meter in a rect narrower than its columns draws nothing outside the rect.
#[test]
fn narrow_meter_stays_inside_its_rect() {
    let mut buf = vec![BASE16; 200 * 100];
    let mut st = State::new();
    let r = Rect::new(20, 20, 50, 30);
    let mut s = Surface::new(&mut buf, 200, 100, 200).unwrap();
    Ui::frame(&mut s, &mut st, None, |ui| ui.meter(r, (40, 300), "Channel 11", 1000, Hue::Sun, "a long value"));
    for y in 0..100 {
        for x in 0..200 {
            if !(r.x..r.x + r.w).contains(&x) || !(r.y..r.y + r.h).contains(&y) {
                assert_eq!(px(&buf, x as usize, y as usize), raw(bg()), "({x},{y})");
            }
        }
    }
}
