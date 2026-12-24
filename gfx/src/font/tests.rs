use super::*;
use std::collections::BTreeMap;
use std::format;
use std::string::String;
use std::vec::Vec;

const EMOJI_TXT: &str = include_str!("../../font/emoji.txt");
const LETTERS_TXT: &str = include_str!("../../font/letters.txt");

/// `(name, characters, rows as text)` of a drawing file.
fn drawings(text: &str) -> Vec<(&str, &str, Vec<&str>)> {
    let mut out: Vec<(&str, &str, Vec<&str>)> = Vec::new();
    for l in text.lines().filter(|l| !l.is_empty() && !l.starts_with("//")) {
        match l.strip_prefix("= ") {
            Some(head) => {
                let (name, chars) = head.split_once(": ").unwrap();
                out.push((name, chars, Vec::new()));
            }
            None => out.last_mut().unwrap().2.push(l),
        }
    }
    out
}

fn as_text(rows: &[u32], w: usize) -> Vec<String> {
    rows.iter().map(|r| (0..w).map(|x| if r >> x & 1 == 1 { '#' } else { '.' }).collect()).collect()
}

/// CRC-32 (zlib's) of all pictures of a set, 32 rows of 32 bits each.
fn crc(set: &Set) -> u32 {
    let mut c = !0u32;
    for i in 0..set.count {
        let rows = set.rows(i);
        for b in rows.iter().chain(&[0; 32 - ROWS]).flat_map(|r| r.to_le_bytes()) {
            c = (0..8).fold(c ^ u32::from(b), |c, _| c >> 1 ^ (0xEDB8_8320 & (c & 1).wrapping_neg()));
        }
    }
    !c
}

#[test]
fn every_picture_unpacks_to_what_the_script_packed() {
    assert_eq!(crc(&letters::LARGE), letters::LARGE_CHECK);
    assert_eq!(crc(&letters::SMALL), letters::SMALL_CHECK);
    assert_eq!(crc(&emoji::EMOJI), emoji::EMOJI_CHECK);
    let n: usize = letters::RUNS.iter().map(|r| usize::from(r.1)).sum();
    assert_eq!((letters::LARGE.count, letters::SMALL.count), (n, n));
    assert!(letters::RUNS.is_sorted_by_key(|r| r.0));
    assert_eq!(emoji::EMOJI.rows(emoji::EMOJI.count), [0; ROWS], "past the last one");
}

/// Fails after a change of the text without `tools/gen_font.py emoji`.
#[test]
fn the_table_is_the_drawings_of_the_text_file() {
    let all = drawings(EMOJI_TXT);
    assert_eq!(all.len(), emoji::EMOJI.count);
    let mut seen = BTreeMap::new();
    for (i, (name, chars, rows)) in all.iter().enumerate() {
        assert_eq!(as_text(&emoji::EMOJI.rows(i), 20), *rows, "{name}");
        for c in chars.chars() {
            assert_eq!(drawing(c), Some(i), "{name}: {c}");
            assert_eq!(cells(c), 2, "{name}: {c} (U+{:04X})", u32::from(c));
            assert!(letter(c).is_none(), "{name}: {c} is a letter of the font too");
            assert_eq!(seen.insert(c, *name), None);
        }
    }
    let known = (0..0x11_0000).filter_map(char::from_u32).filter(|c| drawing(*c).is_some()).count();
    assert_eq!(known, seen.len(), "no character has a drawing by accident");
}

#[test]
fn our_own_letters_are_in_the_table() {
    for (name, chars, rows) in drawings(LETTERS_TXT) {
        let c = chars.chars().next().unwrap();
        let size = if rows[0].len() == 10 { Size::Large10x20 } else { Size::Small8x13 };
        assert_eq!(as_text(&font_picture(c, size).rows[..rows.len()], rows[0].len()), rows, "{name}");
    }
}

#[test]
fn what_people_write_has_a_picture() {
    let texts = [
        "Dutch: één coöperatie, geïnd, ’s avonds, ĳ, €",
        "German: Zwölf Boxkämpfer jagen Viktor quer über den großen Sylter Deich, „STRASSE“ ẞ",
        "French: Portez ce vieux whisky au juge blond qui fume, là, où, çà, œuf, ÿ, naïve, « Noël »",
        "Spanish: ¿El pingüino Wenceslao hizo kilómetros? ¡Sí, mañana!",
        "Portuguese: À noite, vovô Kowalsky vê o ímã cair no pé do pinguim, coração, põe",
        "Polish: Pchnąć w tę łódź jeża lub ośm skrzyń fig ŻŹĆŃĄĘŁÓŚ",
        "Czech: Příliš žluťoučký kůň úpěl ďábelské ódy ŘŠČŤĎŇŮ",
        "Slovak: Kŕdeľ ďatľov učí koňa žrať kôru, ĺ ŕ ä",
        "Hungarian: Árvíztűrő tükörfúrógép ŐŰ",
        "Romanian: Muzicologă în bej vând whisky și tequila, preț fix ȘȚĂÎÂ",
        "Turkish: Pijamalı hasta yağız şoföre çabucak güvendi İĞŞ ₺",
        "Icelandic: Kæmi ný öxi hér, ykist þjófum nú bæði víl og ádrepa ÞÐ",
        "Danish, Norwegian, Swedish: Høj bly gom vandt fræk sexquiz på wc, Åse, ö",
        "Baltic: Įlinkdama fechtuotojo špaga sublykčiojusi pragręžė apvalų arbūzą, ķ ļ ņ ģ ō ē",
        "Greek: Ξεσκεπάζω την ψυχοφθόρα βδελυγμία, ΐ ΰ ϊ ϋ ό ύ ώ ΆΈΉΊΌΎΏ",
        "Russian: Съешь же ещё этих мягких французских булок, да выпей чаю Ё № ₽",
        "Ukrainian: Жебракують філософи при ґанку церкви в Гадячі, ще й шатро їхнє п’яне знаємо ЄІЇҐ ₴",
        "Belarusian, Serbian, Macedonian: ўЎ ђ ћ љ њ џ ј ѓ ќ ѕ",
        "Esperanto: Eĥoŝanĝo ĉiuĵaŭde",
        "Signs: € £ ¥ ¢ ₿ ₹ ₩ ₪ ₫ ™ © ® ° µ ± × ÷ ½ ¼ ¾ § ¶ • … – — ‘’ “” ‹› «» † ‡ ‰ № ℃ Ω",
        "Symbols: ← ↑ → ↓ ↔ ↕ ⇐ ⇒ ■ □ ▲ ▼ ▶ ◀ ◆ ◇ ● ○ ★ ☆ ♠ ♣ ♥ ♦ ♪ ♫ ♀ ♂ ✓ ✗ ∞ ≈ ≠ ≤ ≥ √ ∑ ∂",
        "Boxes: ─│┌┐└┘├┤┬┴┼═║╔╗╚╝█▓▒░▀▄▌▐",
    ];
    for t in texts {
        for c in t.chars().filter(|c| !c.is_ascii()) {
            for size in [Size::Large10x20, Size::Small8x13] {
                assert!(!font_picture(c, size).is_none(), "{c} (U+{:04X}) at {size:?} in {t}", u32::from(c));
            }
        }
    }
    for c in drawings(EMOJI_TXT).iter().flat_map(|d| d.1.chars()) {
        assert!(!font_picture(c, Size::Small8x13).is_none(), "{c} small");
    }
}

/// The table's letters are the ones of the ASCII font the blitters have: same place, same strokes.
#[test]
fn a_letter_with_an_accent_stands_as_the_letter_without() {
    use embedded_graphics::mono_font::ascii::{FONT_10X20, FONT_8X13};
    for (size, font, small) in [(Size::Large10x20, &FONT_10X20, 8), (Size::Small8x13, &FONT_8X13, 5)] {
        // not with an a: the font itself draws the one below an accent a little rounder
        for (with, plain) in "éöñůçšо".chars().zip("eonucso".chars()) {
            let (a, b) = (font_picture(with, size).rows, crate::upright::decode(font, plain));
            let foot = size.cell().1 as usize * 4 / 5;
            assert_eq!(a[small..foot], b[small..foot], "{with} and {plain} at {size:?}");
        }
    }
}

#[test]
fn a_picture_stays_in_its_cells() {
    for c in (0..0x11_0000).filter_map(char::from_u32) {
        for size in [Size::Large10x20, Size::Small8x13] {
            let p = font_picture(c, size);
            let (w, h) = size.cell();
            assert_eq!(usize::from(p.cells), cells(c));
            let wide = p.rows.iter().fold(0, |a, r| a | r);
            assert!(wide >> (w * u32::from(p.cells).max(1)) == 0, "{c} at {size:?} is wider than its cells");
            assert!(p.rows[h as usize..].iter().all(|r| *r == 0), "{c} at {size:?} is higher than its cell");
        }
    }
}

/// `sheet-<size>-<k>.ppm` in the directory `LICHEN_GFX_DUMP` names: every drawing large, and beside it as it is.
#[test]
fn sheet() {
    let Ok(dir) = std::env::var("LICHEN_GFX_DUMP") else { return };
    const PER_ROW: usize = 12;
    let all = drawings(EMOJI_TXT);
    for size in [Size::Large10x20, Size::Small8x13] {
        let (w, k) = (PER_ROW * 96, 3usize);
        let h = all.len().div_ceil(PER_ROW) * 68;
        let mut px = std::vec![[18u8, 18, 22]; w * h];
        for (i, d) in all.iter().enumerate() {
            let p = font_picture(d.1.chars().next().unwrap(), size);
            let (x0, y0) = (i % PER_ROW * 96 + 4, i / PER_ROW * 68 + 4);
            for (y, x) in (0..ROWS).flat_map(|y| (0..20).map(move |x| (y, x))).filter(|(y, x)| p.rows[*y] >> x & 1 == 1)
            {
                for (dy, dx) in (0..k).flat_map(|a| (0..k).map(move |b| (a, b))) {
                    px[(y0 + y * k + dy) * w + x0 + x * k + dx] = [240, 236, 220];
                }
                px[(y0 + 20 + y) * w + x0 + 66 + x] = [240, 236, 220];
            }
        }
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        out.extend(px.iter().flatten());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(std::path::Path::new(&dir).join(format!("sheet-{size:?}.ppm")), out).unwrap();
    }
}
