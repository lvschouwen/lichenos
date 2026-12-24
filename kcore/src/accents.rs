//! Letters that no key has a cap for (#881): the right Alt key as AltGr. The layout is the one X.Org calls "English
//! (intl., with AltGr dead keys)": without AltGr every key types what is printed on it, `'` and `"` too. With AltGr a key
//! types a letter or sign of its own (`e` for `é`, `5` for `€`), or an accent for the letter that follows (`'`, then `n`,
//! for `ń`). The accents are Unicode's combining characters, so a caller tells the two apart with `is_accent`.
//!
//! Ours alone, all with AltGr and Shift: `6` is the comma below of Romanian, `/` the stroke through `ł` and `đ`, and `7`, `-`
//! and `v` are `¾`, the en dash and `™`.

/// The stroke through a letter. Unicode does not make `ł` out of `l` and this mark; the keyboard does.
const STROKE: char = '\u{335}';

/// A key's plain character, what it types with AltGr, and what with AltGr and Shift.
const THIRD: [[u16; 3]; 42] = [
    key('`', '\u{300}', '\u{303}'),
    key('1', '¹', '¡'),
    key('2', '²', '\u{30B}'),
    key('3', '³', '\u{304}'),
    key('4', '¤', '£'),
    key('5', '€', '\u{327}'),
    key('6', '\u{302}', '\u{326}'),
    key('7', '¼', '¾'),
    key('8', '½', '\u{328}'),
    key('9', '‘', '\u{306}'),
    key('0', '’', '\u{30A}'),
    key('-', '¥', '–'),
    key('=', '×', '÷'),
    key('q', 'ä', 'Ä'),
    key('w', 'å', 'Å'),
    key('e', 'é', 'É'),
    key('r', 'ë', 'Ë'),
    key('t', 'þ', 'Þ'),
    key('y', 'ü', 'Ü'),
    key('u', 'ú', 'Ú'),
    key('i', 'í', 'Í'),
    key('o', 'ó', 'Ó'),
    key('p', 'ö', 'Ö'),
    key('[', '«', '“'),
    key(']', '»', '”'),
    key('\\', '¬', '¦'),
    key('a', 'á', 'Á'),
    key('s', 'ß', '§'),
    key('d', 'ð', 'Ð'),
    key('j', 'ï', 'Ï'),
    key('l', 'ø', 'Ø'),
    key(';', '¶', '°'),
    key('\'', '\u{301}', '\u{308}'),
    key('z', 'æ', 'Æ'),
    key('x', 'œ', 'Œ'),
    key('c', '©', '¢'),
    key('v', '®', '™'),
    key('n', 'ñ', 'Ñ'),
    key('m', 'µ', 'µ'),
    key(',', 'ç', 'Ç'),
    key('.', '\u{307}', '\u{30C}'),
    key('/', '¿', STROKE),
];

/// All of them lie in Unicode's first 65,536.
const fn key(plain: char, alt: char, shifted: char) -> [u16; 3] {
    assert!(plain as u32 <= 0xFFFF && alt as u32 <= 0xFFFF && shifted as u32 <= 0xFFFF);
    [plain as u16, alt as u16, shifted as u16]
}

/// An accent and the letters that take it, each followed by what the two make.
const MADE: [(char, &str); 15] = [
    ('\u{300}', "AÀEÈIÌOÒUÙaàeèiìoòuù"),
    ('\u{301}', "AÁCĆEÉIÍLĹNŃOÓRŔSŚUÚYÝZŹaácćeéiílĺnńoórŕsśuúyýzź"),
    ('\u{302}', "AÂCĈEÊGĜHĤIÎJĴOÔSŜUÛWŴYŶaâcĉeêgĝhĥiîjĵoôsŝuûwŵyŷ"),
    ('\u{303}', "AÃIĨNÑOÕUŨaãiĩnñoõuũ"),
    ('\u{304}', "AĀEĒIĪOŌUŪaāeēiīoōuū"),
    ('\u{306}', "AĂEĔGĞIĬOŎUŬaăeĕgğiĭoŏuŭ"),
    // on an i, which has its dot, the dot above takes it away: Turkish has both
    ('\u{307}', "CĊEĖGĠIİZŻcċeėgġiızż"),
    ('\u{308}', "AÄEËIÏOÖUÜYŸaäeëiïoöuüyÿ"),
    ('\u{30A}', "AÅUŮaåuů"),
    ('\u{30B}', "OŐUŰoőuű"),
    ('\u{30C}', "CČDĎEĚLĽNŇRŘSŠTŤZŽcčdďeělľnňrřsštťzž"),
    ('\u{326}', "SȘTȚsștț"),
    ('\u{327}', "CÇGĢKĶLĻNŅRŖSŞTŢcçgģkķlļnņrŗsştţ"),
    ('\u{328}', "AĄEĘIĮUŲaąeęiįuų"),
    (STROKE, "DĐHĦLŁOØTŦdđhħlłoøtŧ"),
];

/// Whether what a key types is an accent, which waits for the letter to put it on.
pub const fn is_accent(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36F}')
}

/// What the key that types `plain` types with AltGr (`shift`: and Shift). None: nothing of its own.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub fn third(plain: char, shift: bool) -> Option<char> {
    let k = THIRD.iter().find(|k| u32::from(k[0]) == plain as u32)?;
    char::from_u32(u32::from(k[1 + usize::from(shift)]))
}

/// `letter` with `accent` on it. None: there is no such letter here, and the accent is lost.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub fn with_accent(letter: char, accent: char) -> Option<char> {
    let (_, pairs) = MADE.iter().find(|m| m.0 == accent)?;
    let mut c = pairs.chars();
    while let (Some(l), Some(made)) = (c.next(), c.next()) {
        if l == letter {
            return Some(made);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::inputsvc::Keymap;
    use crate::keymap::Badge;
    use std::collections::BTreeSet;
    use std::string::String;
    use std::vec::Vec;

    /// Every character the keyboard can make: plain, with Shift, with AltGr, and an accent on any of them.
    fn typeable() -> BTreeSet<char> {
        let caps = (1..=80u8).map(|c| Badge.map(c)).flat_map(|m| [m.text, m.shifted]);
        let mut all: BTreeSet<char> = caps.filter_map(char::from_u32).filter(|c| *c != '\0').collect();
        let third: Vec<char> = all.iter().flat_map(|c| [third(*c, false), third(*c, true)]).flatten().collect();
        let accents: Vec<char> = third.iter().copied().filter(|c| is_accent(*c)).collect();
        all.extend(third.iter().filter(|c| !is_accent(**c)));
        let made: Vec<char> = all.iter().flat_map(|l| accents.iter().filter_map(|a| with_accent(*l, *a))).collect();
        all.extend(made);
        all
    }

    #[test]
    fn every_letter_of_these_languages_can_be_typed() {
        let all = typeable();
        for (language, letters) in [
            ("Dutch", "éèëêïíóöüúáàç€"),
            ("German", "äöüßÄÖÜ„“"),
            ("French", "àâæçéèêëîïôœùûüÿÀÂÆÇÉÈÊËÎÏÔŒÙÛÜŸ«»"),
            ("Spanish", "áéíñóúü¿¡ÁÉÍÑÓÚÜªº"),
            ("Portuguese", "áâãàçéêíóôõúÁÂÃÀÇÉÊÍÓÔÕÚ"),
            ("Italian", "àèéìòùÀÈÉÌÒÙ"),
            ("Catalan", "àçèéíïòóúü·ÀÇÈÉÍÏÒÓÚÜ"),
            ("Danish and Norwegian", "æøåÆØÅ"),
            ("Swedish and Finnish", "åäöšžÅÄÖŠŽ"),
            ("Icelandic", "áðéíóúýþæöÁÐÉÍÓÚÝÞÆÖ"),
            ("Polish", "ąćęłńóśźżĄĆĘŁŃÓŚŹŻ"),
            ("Czech and Slovak", "áäčďéěíĺľňóôŕřšťúůýžÁÄČĎÉĚÍĹĽŇÓÔŔŘŠŤÚŮÝŽ"),
            ("Hungarian", "áéíóöőúüűÁÉÍÓÖŐÚÜŰ"),
            ("Romanian", "ăâîșțĂÂÎȘȚ"),
            ("Croatian and Slovenian", "čćđšžČĆĐŠŽ"),
            ("Estonian, Latvian, Lithuanian", "äõöüšžāčēģīķļņūąęėįųÄÕÖÜŠŽĀČĒĢĪĶĻŅŪĄĘĖĮŲ"),
            ("Turkish", "çğıöşüâîûÇĞİÖŞÜ"),
            ("Maltese and Esperanto", "ċġħżĉĝĥĵŝŭĊĠĦŻĈĜĤĴŜŬ"),
        ] {
            let missing: String = letters.chars().filter(|c| !all.contains(c)).collect();
            // signs with a common stand-in on the keyboard, not letters
            let known = ['„', 'ª', 'º', '·'];
            assert!(missing.chars().all(|c| known.contains(&c)), "{language}: {missing}");
        }
    }

    #[test]
    fn every_key_with_a_letter_or_sign_is_in_the_table_once_and_only_those() {
        let plain: BTreeSet<char> = (1..=80u8).filter_map(|c| char::from_u32(Badge.map(c).text)).collect();
        for k in &THIRD {
            let c = char::from_u32(u32::from(k[0])).unwrap();
            assert!(plain.contains(&c), "{c}: no such key");
            assert_eq!(THIRD.iter().filter(|o| o[0] == k[0]).count(), 1, "{c}");
        }
        let without: String = plain.iter().filter(|c| **c > ' ' && third(**c, false).is_none()).collect();
        assert_eq!(without, "bfghk", "they type their own letter with AltGr too");
        assert_eq!((third('A', false), third(' ', false), third('\0', true)), (None, None, None));
    }

    #[test]
    fn an_accent_makes_another_letter_of_one_character_and_none_is_there_twice() {
        for (accent, pairs) in &MADE {
            assert!(is_accent(*accent) && THIRD.iter().any(|k| k[1..].contains(&(*accent as u16))), "{accent:?}");
            let c: Vec<char> = pairs.chars().collect();
            assert!(c.len() % 2 == 0, "{accent:?}");
            let letters: BTreeSet<char> = c.iter().step_by(2).copied().collect();
            assert_eq!(letters.len(), c.len() / 2, "{accent:?}: a letter twice");
            for p in c.chunks(2) {
                assert!(p[0].is_ascii_alphabetic() && !p[1].is_ascii() && !is_accent(p[1]), "{p:?}");
                assert_eq!(p[0].is_uppercase(), p[1].is_uppercase(), "{p:?}");
                assert_eq!(with_accent(p[0], *accent), Some(p[1]));
            }
        }
        let made: Vec<char> = MADE.iter().flat_map(|m| m.1.chars().skip(1).step_by(2)).collect();
        assert_eq!(made.iter().collect::<BTreeSet<_>>().len(), made.len(), "two ways to the same letter in the table");
        assert_eq!(
            (with_accent('q', '\u{301}'), with_accent('é', '\u{301}'), with_accent('a', 'x')),
            (None, None, None)
        );
    }
}
