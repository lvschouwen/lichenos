//! The input service, protocol version 1 (#624): key events and focus. Only the focused app gets key events; an app
//! asks for focus (the shell decides) and is told when it gains or loses it. Events are `Kind::Event` messages (txn 0)
//! whose ops are numbered apart from the requests' (`event`). How they reach the app is wave 2's (v3/docs/abi.md, open
//! question 9): a connection carries SEND only, so the app will pass an endpoint of its own (RECV kept) with FOCUS.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;

pub mod op {
    pub const FOCUS: u16 = 1;
    pub const UNFOCUS: u16 = 2;
}

pub mod event {
    pub const KEY: u16 = 1;
    pub const FOCUS_GAINED: u16 = 2;
    pub const FOCUS_LOST: u16 = 3;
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
    /// The Unicode scalar value the key types under the current layout, 0 for none.
    pub text: u32,
    /// TIME_MONO when the key changed.
    pub time_us: u64,
}

fn text_ok(t: u32) -> bool {
    t == 0 || char::from_u32(t).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Focus,
    Unfocus,
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Focus => op::FOCUS,
            Request::Unfocus => op::UNFOCUS,
        }
    }
    fn put_body(&self, _w: &mut Writer) -> WireResult<()> {
        Ok(())
    }
    fn get_body(op: u16, _r: &mut Reader) -> WireResult<Self> {
        match op {
            op::FOCUS => Ok(Request::Focus),
            op::UNFOCUS => Ok(Request::Unfocus),
            _ => Err(WireError::UnknownOp),
        }
    }
}
payload!(Request, id::INPUT, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// Whether focus was granted now; if not, FOCUS_GAINED follows when it is.
    Focus {
        granted: bool,
    },
    Unfocused,
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Focus { .. } => op::FOCUS,
            Reply::Unfocused => op::UNFOCUS,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Focus { granted } => w.bool(granted),
            Reply::Unfocused => Ok(()),
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        match op {
            op::FOCUS => Ok(Reply::Focus { granted: r.bool()? }),
            op::UNFOCUS => Ok(Reply::Unfocused),
            _ => Err(WireError::UnknownOp),
        }
    }
}
payload!(Reply, id::INPUT, VERSION, Kind::Reply);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Key(Key),
    FocusGained,
    FocusLost,
}

impl Event {
    fn op_of(&self) -> u16 {
        match self {
            Event::Key(_) => event::KEY,
            Event::FocusGained => event::FOCUS_GAINED,
            Event::FocusLost => event::FOCUS_LOST,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Event::Key(k) => {
                if k.mods & !mods::ALL != 0 || !text_ok(k.text) {
                    return Err(WireError::BadValue);
                }
                w.u16(k.code)?;
                w.u16(k.mods)?;
                k.action.put(w)?;
                w.u32(k.text)?;
                w.u64(k.time_us)
            }
            Event::FocusGained | Event::FocusLost => Ok(()),
        }
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        match op {
            event::KEY => {
                let k = Key {
                    code: r.u16()?,
                    mods: r.u16()?,
                    action: KeyAction::get(r)?,
                    text: r.u32()?,
                    time_us: r.u64()?,
                };
                if k.mods & !mods::ALL != 0 || !text_ok(k.text) {
                    return Err(WireError::BadValue);
                }
                Ok(Event::Key(k))
            }
            event::FOCUS_GAINED => Ok(Event::FocusGained),
            event::FOCUS_LOST => Ok(Event::FocusLost),
            _ => Err(WireError::UnknownOp),
        }
    }
}
payload!(Event, id::INPUT, VERSION, Kind::Event);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{decode, encode, MSG_MAX};
    use crate::testkit::check_payload;

    const KEY: Key = Key { code: 0x04, mods: mods::SHIFT, action: KeyAction::Down, text: 'A' as u32, time_us: 1 << 40 };

    #[test]
    fn fuzz_all() {
        check_payload!(Request, &[Request::Focus, Request::Unfocus]);
        check_payload!(Reply, &[Reply::Focus { granted: false }, Reply::Focus { granted: true }, Reply::Unfocused]);
        let ops = check_payload!(
            Event,
            &[
                Event::Key(KEY),
                Event::Key(Key { text: 0, action: KeyAction::Repeat, ..KEY }),
                Event::FocusGained,
                Event::FocusLost
            ]
        );
        assert!((event::KEY..=event::FOCUS_LOST).all(|o| ops[o as usize]));
    }

    #[test]
    fn events_carry_no_txn_and_valid_text() {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Event::FocusLost, 55, &mut buf).unwrap();
        assert_eq!(&buf[8..12], &[0; 4]);
        buf[8] = 1;
        assert!(decode::<Event>(&buf[..n]).is_err());
        let surrogate = Event::Key(Key { text: 0xD800, ..KEY });
        assert_eq!(encode(&surrogate, 0, &mut buf), Err(WireError::BadValue));
        let unknown_mod = Event::Key(Key { mods: 1 << 5, ..KEY });
        assert_eq!(encode(&unknown_mod, 0, &mut buf), Err(WireError::BadValue));
    }
}
