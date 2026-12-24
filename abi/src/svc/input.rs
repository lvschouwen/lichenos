//! The input service, protocol version 1 (#624): key events and focus. Only the focused app gets key events; an app
//! asks for focus (the shell decides) and learns when it gains or loses it.
//!
//! Events use signal-then-pull, the pattern for every service-to-app event (#624 decision 9): at SVC_CONNECT the app
//! names a notification bit; when events wait, the service signals it, and the app pulls them one per NEXT_EVENT call
//! until the reply says none is left. The service never needs a handle to the app or a message the app did not ask
//! for, and a slow app only delays its own queue.
//!
//! Esc is the one key that comes late: held for two seconds it is the system's (back to Home), and no app sees anything
//! of such a hold. A shorter press reaches the app when the key is let go, as press and release together (#880).
//!
//! A key that types, an arrow or Backspace comes again as REPEAT while it is held (#881, `Key::acts`); Enter never does.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
/// The oldest protocol version the server still answers (`msg::Payload` versioning).
pub const VERSION_MIN: u8 = 1;

pub mod op {
    pub const FOCUS: u16 = 1;
    pub const UNFOCUS: u16 = 2;
    /// Pull the next queued event (signal then pull).
    pub const NEXT_EVENT: u16 = 3;
}

/// The event tag in NEXT_EVENT's reply.
pub mod tag {
    pub const NONE: u8 = 0;
    pub const KEY: u8 = 1;
    pub const FOCUS_GAINED: u8 = 2;
    pub const FOCUS_LOST: u8 = 3;
}

/// Modifier bits (u16); others are refused.
pub mod mods {
    pub const SHIFT: u16 = 1 << 0;
    pub const CTRL: u16 = 1 << 1;
    pub const ALT: u16 = 1 << 2;
    pub const META: u16 = 1 << 3;
    pub const FN: u16 = 1 << 4;
    pub const ALL: u16 = (1 << 5) - 1;
}

wire_enum! {
    pub enum KeyAction {
        Down = 1,
        Up = 2,
        Repeat = 3,
    }
}

/// Wire: code u16, mods u16, action u8, text u32, time_us u64.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    /// HID keyboard usage id (usage page 7); badge keys without one use 0xF000 and up.
    pub code: u16,
    pub mods: u16,
    pub action: KeyAction,
    /// The Unicode scalar value the key types under the current layout, 0 for none; a REPEAT types it again. Any character,
    /// not only ASCII: with the right Alt key (AltGr, then without `mods::ALT`) or after an accent, which types nothing
    /// itself (#881).
    pub text: u32,
    /// TIME_MONO when the key changed, or repeated.
    pub time_us: u64,
}

impl Key {
    /// Whether an app acts on it: a press, or the REPEAT of one of `held`, the keys that may act again while they are
    /// held down. What asks or decides belongs to a press alone.
    pub fn acts(&self, held: &[u16]) -> bool {
        self.action == KeyAction::Down || self.action == KeyAction::Repeat && held.contains(&self.code)
    }
}

fn key_ok(k: &Key) -> bool {
    k.mods & !mods::ALL == 0 && (k.text == 0 || char::from_u32(k.text).is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Key(Key),
    FocusGained,
    FocusLost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Focus,
    Unfocus,
    NextEvent,
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Focus => op::FOCUS,
            Request::Unfocus => op::UNFOCUS,
            Request::NextEvent => op::NEXT_EVENT,
        }
    }
    fn put_body(&self, _w: &mut Writer) -> WireResult<()> {
        Ok(())
    }
    fn get_body(op: u16, _r: &mut Reader) -> WireResult<Self> {
        match op {
            op::FOCUS => Ok(Request::Focus),
            op::UNFOCUS => Ok(Request::Unfocus),
            op::NEXT_EVENT => Ok(Request::NextEvent),
            _ => Err(WireError::UnknownOp),
        }
    }
}
payload!(Request, id::INPUT, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// Whether focus was granted now; if not, FOCUS_GAINED is queued when it is.
    Focus {
        granted: bool,
    },
    Unfocused,
    /// The next event, None when the queue is empty. Wire: a tag u8 (`tag`), then a key's fields for KEY.
    Next(Option<Event>),
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Focus { .. } => op::FOCUS,
            Reply::Unfocused => op::UNFOCUS,
            Reply::Next(_) => op::NEXT_EVENT,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Focus { granted } => w.bool(granted),
            Reply::Unfocused => Ok(()),
            Reply::Next(None) => w.u8(tag::NONE),
            Reply::Next(Some(Event::FocusGained)) => w.u8(tag::FOCUS_GAINED),
            Reply::Next(Some(Event::FocusLost)) => w.u8(tag::FOCUS_LOST),
            Reply::Next(Some(Event::Key(k))) => {
                if !key_ok(&k) {
                    return Err(WireError::BadValue);
                }
                w.u8(tag::KEY)?;
                w.u16(k.code)?;
                w.u16(k.mods)?;
                k.action.put(w)?;
                w.u32(k.text)?;
                w.u64(k.time_us)
            }
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        match op {
            op::FOCUS => Ok(Reply::Focus { granted: r.bool()? }),
            op::UNFOCUS => Ok(Reply::Unfocused),
            op::NEXT_EVENT => Ok(Reply::Next(match r.u8()? {
                tag::NONE => None,
                tag::FOCUS_GAINED => Some(Event::FocusGained),
                tag::FOCUS_LOST => Some(Event::FocusLost),
                tag::KEY => {
                    let k = Key {
                        code: r.u16()?,
                        mods: r.u16()?,
                        action: KeyAction::get(r)?,
                        text: r.u32()?,
                        time_us: r.u64()?,
                    };
                    if !key_ok(&k) {
                        return Err(WireError::BadValue);
                    }
                    Some(Event::Key(k))
                }
                _ => return Err(WireError::BadValue),
            })),
            _ => Err(WireError::UnknownOp),
        }
    }
}
payload!(Reply, id::INPUT, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{encode, MSG_MAX};
    use crate::testkit::check_payload;

    const KEY: Key = Key { code: 0x04, mods: mods::SHIFT, action: KeyAction::Down, text: 'A' as u32, time_us: 1 << 40 };

    #[test]
    fn an_app_names_the_keys_that_may_act_again() {
        let (down, again, up) = (KEY, Key { action: KeyAction::Repeat, ..KEY }, Key { action: KeyAction::Up, ..KEY });
        assert!(down.acts(&[]) && !again.acts(&[]) && !up.acts(&[]));
        assert!(down.acts(&[0x51]) && !again.acts(&[0x51]));
        assert!(again.acts(&[0x51, 0x04]) && !up.acts(&[0x51, 0x04]));
    }

    #[test]
    fn fuzz_all() {
        let ops = check_payload!(Request, &[Request::Focus, Request::Unfocus, Request::NextEvent]);
        assert!((op::FOCUS..=op::NEXT_EVENT).all(|o| ops[o as usize]));
        let ops = check_payload!(
            Reply,
            &[
                Reply::Focus { granted: false },
                Reply::Focus { granted: true },
                Reply::Unfocused,
                Reply::Next(None),
                Reply::Next(Some(Event::Key(KEY))),
                Reply::Next(Some(Event::Key(Key { text: 0, action: KeyAction::Repeat, ..KEY }))),
                Reply::Next(Some(Event::FocusGained)),
                Reply::Next(Some(Event::FocusLost)),
            ]
        );
        assert!((op::FOCUS..=op::NEXT_EVENT).all(|o| ops[o as usize]));
    }

    #[test]
    fn rejects_bad_keys() {
        let mut buf = [0u8; MSG_MAX];
        let surrogate = Reply::Next(Some(Event::Key(Key { text: 0xD800, ..KEY })));
        assert_eq!(encode(&surrogate, 0, &mut buf), Err(WireError::BadValue));
        let unknown_mod = Reply::Next(Some(Event::Key(Key { mods: 1 << 5, ..KEY })));
        assert_eq!(encode(&unknown_mod, 0, &mut buf), Err(WireError::BadValue));
    }
}
