//! The WHY2025 badge keyboard layout (#633): the physical TCA8418 matrix, key number 1..=80 as the chip reports it, to the
//! key it is. The positions (which legend sits on which matrix position) are hardware facts, transcribed from the
//! layout v2 recorded (`firmware/components/board/tca8418_keymap.h` on legacy/v2) by owner decision; the table's format, the
//! HID usage ids (usage page 7) and the typed characters (the US layout's) are v3's own, and no names or code of that
//! file are used. Badge keys with no HID usage (the square, triangle, cross, circle, cloud and diamond keys, and Fn)
//! are `0xF000 + n`. Positions 0x47..=0x4F are not wired to a key.
//!
//! A key's `text` is what it types; `shifted` what it types under Shift (0: the same). Keys that type nothing
//! (modifiers, Esc, arrows, the badge keys) have 0 for both. Esc is key 0x01: with this table hold-Esc works. The right Alt
//! key is AltGr; what the keys type with it is in `accents` (#881).
use crate::inputsvc::{Keymap, Mapped, ALTGR};
use lichen_abi::svc::input::mods;

/// HID usage ids the OS itself reacts to, and the badge keys.
pub mod usage {
    pub const FN: u16 = 0xF000;
    pub const SQUARE: u16 = 0xF001;
    pub const TRIANGLE: u16 = 0xF002;
    pub const CROSS: u16 = 0xF003;
    pub const CIRCLE: u16 = 0xF004;
    pub const CLOUD: u16 = 0xF005;
    pub const DIAMOND: u16 = 0xF006;
}

/// Index = chip key number - 1.
const LAYOUT: [Option<Mapped>; 80] = [
    Some(Mapped { code: 0x0029, text: 0x0, shifted: 0x0, modifier: 0 }), // 01 ESC
    Some(Mapped { code: 0xf001, text: 0x0, shifted: 0x0, modifier: 0 }), // 02 SQUARE
    Some(Mapped { code: 0xf002, text: 0x0, shifted: 0x0, modifier: 0 }), // 03 TRIANGLE
    Some(Mapped { code: 0xf003, text: 0x0, shifted: 0x0, modifier: 0 }), // 04 CROSS
    Some(Mapped { code: 0xf004, text: 0x0, shifted: 0x0, modifier: 0 }), // 05 CIRCLE
    Some(Mapped { code: 0xf005, text: 0x0, shifted: 0x0, modifier: 0 }), // 06 CLOUD
    Some(Mapped { code: 0xf006, text: 0x0, shifted: 0x0, modifier: 0 }), // 07 DIAMOND
    Some(Mapped { code: 0x002a, text: 0x0, shifted: 0x0, modifier: 0 }), // 08 BACKSPACE
    Some(Mapped { code: 0x0027, text: 0x30, shifted: 0x29, modifier: 0 }), // 09 0
    Some(Mapped { code: 0x002d, text: 0x2d, shifted: 0x5f, modifier: 0 }), // 0a -
    Some(Mapped { code: 0x0035, text: 0x60, shifted: 0x7e, modifier: 0 }), // 0b `
    Some(Mapped { code: 0x001e, text: 0x31, shifted: 0x21, modifier: 0 }), // 0c 1
    Some(Mapped { code: 0x001f, text: 0x32, shifted: 0x40, modifier: 0 }), // 0d 2
    Some(Mapped { code: 0x0020, text: 0x33, shifted: 0x23, modifier: 0 }), // 0e 3
    Some(Mapped { code: 0x0021, text: 0x34, shifted: 0x24, modifier: 0 }), // 0f 4
    Some(Mapped { code: 0x0022, text: 0x35, shifted: 0x25, modifier: 0 }), // 10 5
    Some(Mapped { code: 0x0023, text: 0x36, shifted: 0x5e, modifier: 0 }), // 11 6
    Some(Mapped { code: 0x0024, text: 0x37, shifted: 0x26, modifier: 0 }), // 12 7
    Some(Mapped { code: 0x0025, text: 0x38, shifted: 0x2a, modifier: 0 }), // 13 8
    Some(Mapped { code: 0x0026, text: 0x39, shifted: 0x28, modifier: 0 }), // 14 9
    Some(Mapped { code: 0x002b, text: 0x0, shifted: 0x0, modifier: 0 }), // 15 TAB
    Some(Mapped { code: 0x0014, text: 0x71, shifted: 0x51, modifier: 0 }), // 16 q
    Some(Mapped { code: 0x001a, text: 0x77, shifted: 0x57, modifier: 0 }), // 17 w
    Some(Mapped { code: 0x0008, text: 0x65, shifted: 0x45, modifier: 0 }), // 18 e
    Some(Mapped { code: 0x0015, text: 0x72, shifted: 0x52, modifier: 0 }), // 19 r
    Some(Mapped { code: 0x0017, text: 0x74, shifted: 0x54, modifier: 0 }), // 1a t
    Some(Mapped { code: 0x001c, text: 0x79, shifted: 0x59, modifier: 0 }), // 1b y
    Some(Mapped { code: 0x0018, text: 0x75, shifted: 0x55, modifier: 0 }), // 1c u
    Some(Mapped { code: 0x000c, text: 0x69, shifted: 0x49, modifier: 0 }), // 1d i
    Some(Mapped { code: 0x0012, text: 0x6f, shifted: 0x4f, modifier: 0 }), // 1e o
    Some(Mapped { code: 0xf000, text: 0x0, shifted: 0x0, modifier: mods::FN }), // 1f FN
    Some(Mapped { code: 0x0004, text: 0x61, shifted: 0x41, modifier: 0 }), // 20 a
    Some(Mapped { code: 0x0016, text: 0x73, shifted: 0x53, modifier: 0 }), // 21 s
    Some(Mapped { code: 0x0007, text: 0x64, shifted: 0x44, modifier: 0 }), // 22 d
    Some(Mapped { code: 0x0009, text: 0x66, shifted: 0x46, modifier: 0 }), // 23 f
    Some(Mapped { code: 0x000a, text: 0x67, shifted: 0x47, modifier: 0 }), // 24 g
    Some(Mapped { code: 0x000b, text: 0x68, shifted: 0x48, modifier: 0 }), // 25 h
    Some(Mapped { code: 0x000d, text: 0x6a, shifted: 0x4a, modifier: 0 }), // 26 j
    Some(Mapped { code: 0x000e, text: 0x6b, shifted: 0x4b, modifier: 0 }), // 27 k
    Some(Mapped { code: 0x000f, text: 0x6c, shifted: 0x4c, modifier: 0 }), // 28 l
    Some(Mapped { code: 0x00e1, text: 0x0, shifted: 0x0, modifier: mods::SHIFT }), // 29 LSHIFT
    Some(Mapped { code: 0x001d, text: 0x7a, shifted: 0x5a, modifier: 0 }), // 2a z
    Some(Mapped { code: 0x001b, text: 0x78, shifted: 0x58, modifier: 0 }), // 2b x
    Some(Mapped { code: 0x0006, text: 0x63, shifted: 0x43, modifier: 0 }), // 2c c
    Some(Mapped { code: 0x0019, text: 0x76, shifted: 0x56, modifier: 0 }), // 2d v
    Some(Mapped { code: 0x0005, text: 0x62, shifted: 0x42, modifier: 0 }), // 2e b
    Some(Mapped { code: 0x0011, text: 0x6e, shifted: 0x4e, modifier: 0 }), // 2f n
    Some(Mapped { code: 0x0010, text: 0x6d, shifted: 0x4d, modifier: 0 }), // 30 m
    Some(Mapped { code: 0x0036, text: 0x2c, shifted: 0x3c, modifier: 0 }), // 31 ,
    Some(Mapped { code: 0x0037, text: 0x2e, shifted: 0x3e, modifier: 0 }), // 32 .
    Some(Mapped { code: 0x0050, text: 0x0, shifted: 0x0, modifier: 0 }), // 33 LEFT
    Some(Mapped { code: 0x0051, text: 0x0, shifted: 0x0, modifier: 0 }), // 34 DOWN
    Some(Mapped { code: 0x004f, text: 0x0, shifted: 0x0, modifier: 0 }), // 35 RIGHT
    Some(Mapped { code: 0x0038, text: 0x2f, shifted: 0x3f, modifier: 0 }), // 36 /
    Some(Mapped { code: 0x0052, text: 0x0, shifted: 0x0, modifier: 0 }), // 37 UP
    Some(Mapped { code: 0x00e5, text: 0x0, shifted: 0x0, modifier: mods::SHIFT }), // 38 RSHIFT
    Some(Mapped { code: 0x0033, text: 0x3b, shifted: 0x3a, modifier: 0 }), // 39 ;
    Some(Mapped { code: 0x0034, text: 0x27, shifted: 0x22, modifier: 0 }), // 3a '
    Some(Mapped { code: 0x0028, text: 0x0, shifted: 0x0, modifier: 0 }), // 3b RETURN
    Some(Mapped { code: 0x002e, text: 0x3d, shifted: 0x2b, modifier: 0 }), // 3c =
    Some(Mapped { code: 0x00e0, text: 0x0, shifted: 0x0, modifier: mods::CTRL }), // 3d LCTRL
    Some(Mapped { code: 0x00e3, text: 0x0, shifted: 0x0, modifier: mods::META }), // 3e LGUI
    Some(Mapped { code: 0x00e2, text: 0x0, shifted: 0x0, modifier: mods::ALT }), // 3f LALT
    Some(Mapped { code: 0x0031, text: 0x5c, shifted: 0x7c, modifier: 0 }), // 40 \
    Some(Mapped { code: 0x002c, text: 0x20, shifted: 0x20, modifier: 0 }), // 41 SPACE
    Some(Mapped { code: 0x002c, text: 0x20, shifted: 0x20, modifier: 0 }), // 42 SPACE
    Some(Mapped { code: 0x002c, text: 0x20, shifted: 0x20, modifier: 0 }), // 43 SPACE
    Some(Mapped { code: 0x00e6, text: 0x0, shifted: 0x0, modifier: mods::ALT | ALTGR }), // 44 RALT
    Some(Mapped { code: 0x0013, text: 0x70, shifted: 0x50, modifier: 0 }), // 45 p
    Some(Mapped { code: 0x002f, text: 0x5b, shifted: 0x7b, modifier: 0 }), // 46 [
    None,                                                                // 47
    None,                                                                // 48
    None,                                                                // 49
    None,                                                                // 4a
    None,                                                                // 4b
    None,                                                                // 4c
    None,                                                                // 4d
    None,                                                                // 4e
    None,                                                                // 4f
    Some(Mapped { code: 0x0030, text: 0x5d, shifted: 0x7d, modifier: 0 }), // 50 ]
];

/// What a chip key number outside the table or on an unwired position is called: `0xF100 + n`, typing nothing.
const fn unwired(code: u8) -> Mapped {
    Mapped { code: 0xF100 + code as u16, text: 0, shifted: 0, modifier: 0 }
}

/// The badge's keyboard.
pub struct Badge;

impl Keymap for Badge {
    fn map(&self, code: u8) -> Mapped {
        match code.checked_sub(1).and_then(|i| LAYOUT.get(i as usize)) {
            Some(Some(m)) => *m,
            _ => unwired(code),
        }
    }
    fn third(&self, plain: char, shift: bool) -> Option<char> {
        crate::accents::third(plain, shift)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::inputsvc::HID_ESC;
    use std::collections::BTreeMap;

    fn at(code: u8) -> Mapped {
        Badge.map(code)
    }

    #[test]
    fn esc_is_key_one_and_is_the_hid_escape() {
        assert_eq!(at(0x01).code, HID_ESC);
    }

    #[test]
    fn known_positions() {
        assert_eq!((at(0x08).code, at(0x3b).code, at(0x15).code), (0x2a, 0x28, 0x2b), "backspace, return, tab");
        assert_eq!((at(0x33).code, at(0x34).code, at(0x35).code, at(0x37).code), (0x50, 0x51, 0x4f, 0x52));
        assert_eq!((at(0x16).text, at(0x20).text, at(0x45).text), ('q' as u32, 'a' as u32, 'p' as u32));
        assert_eq!((at(0x02).code, at(0x07).code, at(0x1f).code), (usage::SQUARE, usage::DIAMOND, usage::FN));
        assert_eq!(at(0x50).text, ']' as u32);
    }

    #[test]
    fn modifiers_carry_their_bit_and_type_nothing() {
        for (c, bit) in [
            (0x29, mods::SHIFT),
            (0x38, mods::SHIFT),
            (0x3d, mods::CTRL),
            (0x3e, mods::META),
            (0x3f, mods::ALT),
            (0x44, mods::ALT | ALTGR),
            (0x1f, mods::FN),
        ] {
            assert_eq!((at(c).modifier, at(c).text), (bit, 0), "{c:#x}");
        }
    }

    #[test]
    fn shift_selects_the_shifted_character() {
        assert_eq!((at(0x0c).text, at(0x0c).shifted), ('1' as u32, '!' as u32));
        assert_eq!((at(0x16).text, at(0x16).shifted), ('q' as u32, 'Q' as u32));
        assert_eq!((at(0x39).text, at(0x39).shifted), (';' as u32, ':' as u32));
    }

    #[test]
    fn every_position_is_a_key_or_explicitly_unwired() {
        let unwired: std::vec::Vec<u8> = (1..=80u8).filter(|&c| at(c).code == 0xF100 + c as u16).collect();
        assert_eq!(unwired, (0x47..=0x4f).collect::<std::vec::Vec<u8>>());
        // outside the matrix too
        assert_eq!(at(0).code, 0xF100);
        assert_eq!(at(81).code, 0xF100 + 81);
    }

    #[test]
    fn no_two_positions_share_a_usage_but_the_three_space_bars() {
        let mut seen: BTreeMap<u16, std::vec::Vec<u8>> = BTreeMap::new();
        for c in (1..=80u8).filter(|&c| LAYOUT[c as usize - 1].is_some()) {
            seen.entry(at(c).code).or_default().push(c);
        }
        for (usage, codes) in &seen {
            assert!(codes.len() == 1 || (*usage == 0x2c && codes == &[0x41, 0x42, 0x43]), "{usage:#x}: {codes:?}");
        }
    }

    #[test]
    fn every_key_that_types_has_printable_text() {
        for c in 1..=80u8 {
            let m = at(c);
            for t in [m.text, m.shifted] {
                assert!(t == 0 || char::from_u32(t).is_some_and(|ch| !ch.is_control()), "{c:#x}");
            }
        }
    }
}
