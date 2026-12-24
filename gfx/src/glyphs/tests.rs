use super::*;
use crate::words::tests::Noise;

#[test]
fn the_width_of_a_character() {
    for (s, n) in [
        ("", 0),
        ("abc", 3),
        ("\u{e9}\u{142}\u{439}\u{3b1}\u{20ac}\u{2116}\u{2665}\u{2713}", 8),
        ("e\u{301}", 1),
        ("\u{1F600}", 2),
        ("\u{2764}\u{FE0F}", 2),
        // a skin tone and a joiner take nothing: the two people of a couple stand side by side
        ("\u{1F44D}\u{1F3FD}", 2),
        ("\u{1F469}\u{200D}\u{1F4BB}", 4),
        // a flag is its two letters
        ("\u{1F1F3}\u{1F1F1}", 2),
        ("\u{4E2D}\u{6587}", 4),
        ("\u{AC00}\u{3042}\u{FF21}\u{20000}", 8),
        ("a\u{AD}b\u{202E}c", 3),
        ("\u{a0}\u{2003}", 2),
    ] {
        assert_eq!(text_cells(s), n, "{s:?}");
    }
    assert!(WIDE.is_sorted_by_key(|w| w.0) && WIDE.iter().all(|w| w.0 <= w.1));
}

#[test]
fn a_cut_keeps_an_accent_with_its_letter_and_a_wide_one_whole() {
    let s = "ne\u{301}e\u{1F600}x";
    assert_eq!(&s[..fit_cells(s, 2)], "ne\u{301}");
    assert_eq!(&s[..fit_cells(s, 4)], "ne\u{301}e", "half of the emoji would fit");
    assert_eq!(&s[..fit_cells(s, 5)], "ne\u{301}e\u{1F600}");
    assert_eq!((fit_cells(s, 0), fit_cells(s, 99), fit_cells("", 3)), (0, s.len(), 0));
    let mut r = Noise(0x9E37_79B9_7F4A_7C15);
    for _ in 0..20_000 {
        let (t, cols) = (r.text(80), r.next(40));
        let at = fit_cells(&t, cols);
        assert!(text_cells(&t[..at]) <= cols, "{t:?} at {cols}");
        let more = t[at..].chars().next().map_or(0, cells);
        assert!(at == t.len() || text_cells(&t[..at]) + more > cols, "{t:?} at {cols}: another one fits");
    }
}

#[test]
fn an_accent_goes_down_to_a_small_letter_and_no_further() {
    // rows 0 to 2, as the font has an acute
    let acute = |top| {
        let mut r: Rows = [0; 32];
        (r[0], r[1], r[2]) = (4, 2, 1);
        let first = lower_accent(&mut r, top, 20);
        (r.iter().position(|v| *v != 0).unwrap(), first)
    };
    assert_eq!(acute(8), (4, 4), "one free row above an e, as in the font's own");
    assert_eq!(acute(3), (0, 0), "a capital leaves it where it is");
    assert_eq!(acute(0), (0, 0));
    assert_eq!(acute(20), (16, 16));
    let mut below: Rows = [0; 32];
    below[17] = 1;
    assert_eq!((lower_accent(&mut below, 8, 20), below[17]), (8, 1), "a cedilla stays below");
    assert_eq!(lower_accent(&mut [0; 32], 8, 20), 8);
}
