//! Input keys to UI keys. HID keyboard usage ids (page 7); #633 maps the badge's own keys onto these.
use lichen_ui::Key;

pub fn ui_key(code: u16) -> Option<Key> {
    Some(match code {
        0x28 | 0x58 => Key::Enter, // Return, keypad Enter
        0x29 => Key::Back,         // Escape
        0x4F => Key::Right,
        0x50 => Key::Left,
        0x51 => Key::Down,
        0x52 => Key::Up,
        _ => return None,
    })
}
