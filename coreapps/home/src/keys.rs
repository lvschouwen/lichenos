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

/// Key presses one wake can hold. The input service queues 16 events and more arrive while the app drains them, so this
/// is far past both: a burst of remote taps (#825) must not lose its tail.
pub const BATCH: usize = 64;

/// The key presses of one wake, in order.
#[derive(Clone, Copy)]
pub struct Presses {
    keys: [Option<Key>; BATCH],
    n: usize,
}

impl Presses {
    pub const fn new() -> Self {
        Presses { keys: [None; BATCH], n: 0 }
    }
    /// A key went down; codes the UI has no key for are not kept.
    pub fn push(&mut self, code: u16) {
        if let (Some(key), Some(slot)) = (ui_key(code), self.keys.get_mut(self.n)) {
            *slot = Some(key);
            self.n += 1;
        }
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    /// Each press, as a screen's `frame` takes it.
    pub fn iter(&self) -> impl Iterator<Item = Option<Key>> + '_ {
        self.keys[..self.n].iter().copied()
    }
}

impl Default for Presses {
    fn default() -> Self {
        Self::new()
    }
}
