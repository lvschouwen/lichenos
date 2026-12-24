//! The input service (input, service 5): focus, and keys by signal then pull. The service signals the connection's
//! notification bit when events wait; the app then calls NEXT_EVENT until it answers none, because one signal stands
//! for any number of queued events and the bit is not signalled again for events already queued.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::input::{Reply, Request};
use crate::client::Client;
use crate::events::{fired, Hub};
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::input::{mods, Event, Key, KeyAction};

#[derive(Debug)]
pub struct Input<O: Os = Sys> {
    c: Client<O>,
    bit: u32,
}

/// Key codes (`Key::code`): USB HID usage ids (usage page 7), as the kernel's input service reports them, and the
/// badge's own keys, which have no HID usage, at 0xF000 and up. The names an app needs, so it never writes the number.
pub mod usage {
    pub const RETURN: u16 = 0x28;
    pub const ESCAPE: u16 = 0x29;
    pub const BACKSPACE: u16 = 0x2A;
    pub const TAB: u16 = 0x2B;
    pub const SPACE: u16 = 0x2C;
    pub const RIGHT: u16 = 0x4F;
    pub const LEFT: u16 = 0x50;
    pub const DOWN: u16 = 0x51;
    pub const UP: u16 = 0x52;
    pub const KEYPAD_ENTER: u16 = 0x58;
    /// What moves through a list or a picture, for `Key::acts`.
    pub const ARROWS: [u16; 4] = [RIGHT, LEFT, DOWN, UP];
    /// What moves through a list whose Left and Right change something.
    pub const UP_DOWN: [u16; 2] = [DOWN, UP];
    /// The badge's Fn key and its six shape keys (kcore `keymap::usage`).
    pub const FN: u16 = 0xF000;
    pub const SQUARE: u16 = 0xF001;
    pub const TRIANGLE: u16 = 0xF002;
    pub const CROSS: u16 = 0xF003;
    pub const CIRCLE: u16 = 0xF004;
    pub const CLOUD: u16 = 0xF005;
    pub const DIAMOND: u16 = 0xF006;
    /// Is `code` one of the badge's own keys (no HID usage)?
    pub const fn is_badge_key(code: u16) -> bool {
        FN <= code && code <= DIAMOND
    }
}

/// The most events one `drain` takes: a server that never says "none" cannot keep the app in the loop for ever.
pub const DRAIN_MAX: usize = 1024;

impl<O: Os> Input<O> {
    /// Connects and binds a fresh bit of the hub's notification to the connection.
    pub fn connect(os: O, hub: &mut Hub<O>) -> Result<Self> {
        let bit = hub.alloc_bit()?;
        match Client::connect(os, id::INPUT, Some((hub.notify(), bit))) {
            Ok(c) => Ok(Input { c, bit }),
            Err(e) => {
                hub.free_bit(bit);
                Err(e)
            }
        }
    }
    /// The hub bit that means "input has events".
    pub fn bit(&self) -> u32 {
        self.bit
    }
    /// Whether `bits` from `Hub::wait` say there is input to pull.
    pub fn ready(&self, bits: u32) -> bool {
        fired(bits, self.bit)
    }
    fn call(&mut self, req: &Request) -> Result<Reply> {
        let mut b = [0; MSG_MAX];
        self.c.call_plain::<_, Reply>(req, &mut b)
    }
    /// Asks for keyboard focus; true when granted now (else FOCUS_GAINED is queued when it is).
    pub fn focus(&mut self) -> Result<bool> {
        match self.call(&Request::Focus)? {
            Reply::Focus { granted } => Ok(granted),
            _ => Err(Error::PROTO),
        }
    }
    pub fn unfocus(&mut self) -> Result<()> {
        match self.call(&Request::Unfocus)? {
            Reply::Unfocused => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
    /// The next queued event, None when the queue is empty.
    pub fn next_event(&mut self) -> Result<Option<Event>> {
        match self.call(&Request::NextEvent)? {
            Reply::Next(e) => Ok(e),
            _ => Err(Error::PROTO),
        }
    }
    /// Pulls until none is left (at most `DRAIN_MAX`), calling `f` on each; returns how many.
    pub fn drain(&mut self, mut f: impl FnMut(Event)) -> Result<usize> {
        let mut n = 0;
        while n < DRAIN_MAX {
            match self.next_event()? {
                Some(e) => f(e),
                None => break,
            }
            n += 1;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::reply;
    use crate::mock::MockOs;
    use core::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::vec::Vec;

    fn key(code: u16) -> Event {
        Event::Key(Key { code, mods: 0, action: KeyAction::Down, text: 0, time_us: 5 })
    }

    #[test]
    fn one_signal_with_several_queued_events_drains_them_all() {
        let os = MockOs::new();
        let q: Rc<RefCell<VecDeque<Event>>> = Rc::default();
        let q2 = q.clone();
        os.serve(id::INPUT, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::NextEvent => reply(&h, &Reply::Next(q2.borrow_mut().pop_front()), None),
                Request::Focus => reply(&h, &Reply::Focus { granted: true }, None),
                Request::Unfocus => reply(&h, &Reply::Unfocused, None),
            }
        });
        let mut hub = Hub::new(&os).unwrap();
        let mut input = Input::connect(&os, &mut hub).unwrap();
        assert!(input.focus().unwrap());
        q.borrow_mut().extend([key(4), key(5), Event::FocusLost, key(6)]);
        os.signal_service(id::INPUT); // ONE signal for four events
        let bits = hub.wait(0).unwrap();
        assert!(input.ready(bits));
        let mut got = Vec::new();
        assert_eq!(input.drain(|e| got.push(e)), Ok(4));
        assert_eq!(got, [key(4), key(5), Event::FocusLost, key(6)]);
        assert_eq!(hub.wait(0), Ok(0), "the signal was taken once");
        assert_eq!(input.drain(|_| panic!("none left")), Ok(0));
    }

    #[test]
    fn a_server_that_never_ends_cannot_trap_the_app() {
        let os = MockOs::new();
        os.serve(id::INPUT, |_, bytes| {
            let (h, _) = msg::decode::<Request>(bytes).unwrap();
            reply(&h, &Reply::Next(Some(Event::FocusGained)), None)
        });
        let mut hub = Hub::new(&os).unwrap();
        let mut input = Input::connect(&os, &mut hub).unwrap();
        assert_eq!(input.drain(|_| {}), Ok(DRAIN_MAX));
    }

    #[test]
    fn the_badge_key_codes_are_the_kernels() {
        // kcore/src/keymap.rs `usage` is the source of the badge keys; a rename or renumber there fails here
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../kcore/src/keymap.rs")).unwrap();
        for (name, code) in [
            ("FN", usage::FN),
            ("SQUARE", usage::SQUARE),
            ("TRIANGLE", usage::TRIANGLE),
            ("CROSS", usage::CROSS),
            ("CIRCLE", usage::CIRCLE),
            ("CLOUD", usage::CLOUD),
            ("DIAMOND", usage::DIAMOND),
        ] {
            assert!(src.contains(&std::format!("pub const {name}: u16 = {code:#06X};")), "{name} {code:#x}");
            assert!(usage::is_badge_key(code));
        }
        assert!(!usage::is_badge_key(usage::ESCAPE) && !usage::is_badge_key(0xF007));
        // every named key's row(s) in the keymap, parsed (`code: 0x... ... // nn NAME`): a renumbered row fails
        let code_of = |name: &str| -> std::vec::Vec<u16> {
            src.lines()
                .filter(|l| {
                    l.contains("Some(Mapped {")
                        && l.rsplit("// ").next().is_some_and(|c| c.split_whitespace().nth(1) == Some(name))
                })
                .map(|l| {
                    let hex = l.split("code: 0x").nth(1).unwrap().split(',').next().unwrap();
                    u16::from_str_radix(hex, 16).unwrap()
                })
                .collect()
        };
        for (name, code) in [
            ("RETURN", usage::RETURN),
            ("ESC", usage::ESCAPE),
            ("BACKSPACE", usage::BACKSPACE),
            ("TAB", usage::TAB),
            ("SPACE", usage::SPACE),
            ("RIGHT", usage::RIGHT),
            ("LEFT", usage::LEFT),
            ("DOWN", usage::DOWN),
            ("UP", usage::UP),
        ] {
            let rows = code_of(name);
            assert!(
                !rows.is_empty() && rows.iter().all(|&c| c == code),
                "{name}: keymap rows {rows:x?}, usage {code:#x}"
            );
        }
        // KEYPAD_ENTER is HID 0x58, which the badge has no key for (Home maps it anyway)
        assert_eq!(usage::KEYPAD_ENTER, 0x58);
    }

    #[test]
    fn two_connections_get_two_bits() {
        let os = MockOs::new();
        os.serve(id::INPUT, |_, _| Vec::new().into());
        os.serve(id::GFX, |_, _| Vec::new().into());
        let mut hub = Hub::new(&os).unwrap();
        let a = Input::connect(&os, &mut hub).unwrap();
        let b = hub.alloc_bit().unwrap();
        assert_ne!(a.bit(), b);
    }
}
