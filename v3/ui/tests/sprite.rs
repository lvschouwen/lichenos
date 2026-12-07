//! Sprite blits (#652): opaque, 1-bit mask, A8 blend, clipping, validation.
use lichen_ui::*;

const BASE: u16 = 0x1111;

fn surf(buf: &mut [u16]) -> Surface<'_> {
    Surface::new(buf, 8, 6, 8).unwrap()
}

#[test]
fn opaque_copies_and_clips() {
    let px = [1u16, 2, 3, 4, 5, 6]; // 3 x 2
    let sp = Sprite::new(3, 2, &px, Mask::None).unwrap();
    let mut buf = vec![BASE; 48];
    let mut s = surf(&mut buf);
    s.blit(2, 1, &sp);
    assert_eq!([s.pixel(2, 1), s.pixel(4, 1), s.pixel(2, 2), s.pixel(4, 2)], [Some(1), Some(3), Some(4), Some(6)]);
    assert_eq!(s.pixel(1, 1), Some(BASE));
    // Partly off the left and top edge: only the visible part lands, nothing else moves.
    let mut buf2 = vec![BASE; 48];
    let mut s2 = surf(&mut buf2);
    s2.blit(-1, -1, &sp);
    assert_eq!([s2.pixel(0, 0), s2.pixel(1, 0)], [Some(5), Some(6)]);
    let lit = (0..6).flat_map(|y| (0..8).map(move |x| (x, y))).filter(|&(x, y)| s2.pixel(x, y) != Some(BASE)).count();
    assert_eq!(lit, 2);
    // Fully outside, and past the right and bottom edge.
    s2.blit(8, 0, &sp);
    s2.blit(7, 5, &sp);
    assert_eq!(s2.pixel(7, 5), Some(1));
    // The clip window holds it too.
    let mut buf3 = vec![BASE; 48];
    let mut s3 = surf(&mut buf3);
    s3.set_clip(Rect::new(3, 0, 8, 6));
    s3.blit(2, 1, &sp);
    assert_eq!([s3.pixel(2, 1), s3.pixel(3, 1)], [Some(BASE), Some(2)]);
}

#[test]
fn bit_mask_leaves_hidden_pixels() {
    let px = [9u16; 10]; // 5 x 2: rows padded to one byte
    let bits = [0b1010_0000u8, 0b0101_1000];
    let sp = Sprite::new(5, 2, &px, Mask::Bits(&bits)).unwrap();
    let mut buf = vec![BASE; 48];
    let mut s = surf(&mut buf);
    s.blit(0, 0, &sp);
    let row0: Vec<_> = (0..5).map(|x| s.pixel(x, 0).unwrap()).collect();
    let row1: Vec<_> = (0..5).map(|x| s.pixel(x, 1).unwrap()).collect();
    assert_eq!(row0, [9, BASE, 9, BASE, BASE]);
    assert_eq!(row1, [BASE, 9, BASE, 9, 9]);
}

#[test]
fn alpha_blends_per_channel() {
    let white = 0xFFFFu16;
    let px = [white; 4];
    let a = [0u8, 255, 128, 64];
    let sp = Sprite::new(4, 1, &px, Mask::Alpha(&a)).unwrap();
    let mut buf = vec![0u16; 48]; // black underneath
    let mut s = surf(&mut buf);
    s.blit(0, 0, &sp);
    assert_eq!(s.pixel(0, 0), Some(0));
    assert_eq!(s.pixel(1, 0), Some(white));
    // 128/255 of (31, 63, 31): (16, 32, 16).
    assert_eq!(s.pixel(2, 0), Some(16 << 11 | 32 << 5 | 16));
    // 64/255 of (31, 63, 31): (8, 16, 8).
    assert_eq!(s.pixel(3, 0), Some(8 << 11 | 16 << 5 | 8));
}

#[test]
fn bad_sizes_are_rejected() {
    let px = [0u16; 6];
    assert!(Sprite::new(3, 2, &px, Mask::None).is_some());
    assert!(Sprite::new(3, 3, &px, Mask::None).is_none());
    assert!(Sprite::new(0, 6, &px, Mask::None).is_none());
    assert!(Sprite::new(3, 2, &px, Mask::Bits(&[0; 3])).is_none());
    assert!(Sprite::new(3, 2, &px, Mask::Bits(&[0; 2])).is_some());
    assert!(Sprite::new(3, 2, &px, Mask::Alpha(&[0; 5])).is_none());
}

#[test]
fn icon_widget_draws_once_and_follows_its_tag() {
    let px = [7u16; 4];
    let sp = Sprite::new(2, 2, &px, Mask::None).unwrap();
    let px2 = [8u16; 4];
    let sp2 = Sprite::new(2, 2, &px2, Mask::None).unwrap();
    let mut buf = vec![0u16; 48];
    let mut st = State::new();
    let mut frame = |sp: &Sprite, tag| {
        let mut s = surf(&mut buf);
        let mut ui = Ui::begin(&mut s, &mut st, None);
        ui.icon(3, 2, sp, tag);
        ui.end().damage
    };
    assert!(frame(&sp, 1).is_some());
    assert_eq!(frame(&sp, 1), None);
    assert_eq!(frame(&sp2, 2), Some(Rect::new(3, 2, 2, 2)));
    assert_eq!(buf[2 * 8 + 3], 8);
}
