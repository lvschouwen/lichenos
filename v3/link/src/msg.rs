//! Control-channel messages (channel 0). The first payload byte is the message type; fields follow in little
//! endian, with no padding. A message must be consumed exactly: trailing bytes are a refusal.
//!
//! | type | name      | layout after the type byte                                                              |
//! |------|-----------|-----------------------------------------------------------------------------------------|
//! | 1    | HELLO     | major u8, minor u8, caps u32, max_frame u16, window u16, credits 7 x u16, nonce u32, build_id u32 |
//! | 2    | HELLO_ACK | the HELLO layout (the answerer's values), then echo u32 (the HELLO nonce), session u16  |
//! | 3    | REFUSE    | reason u8 (1 major, 2 caps, 3 frame, 4 nonce), major u8, minor u8 (the refuser's), echo u32 |
//! | 4    | IDENT_REQ | nothing                                                                                 |
//! | 5    | IDENT     | chip u8, major u8, minor u8, build_id u32, md5 16 B, free_heap u32, min_heap u32        |
//!
//! HELLO, HELLO_ACK and REFUSE travel in session 0 (seq 0, ack 0, credit 0); IDENT_REQ and IDENT inside a session.

use crate::frame::CHANNELS;

pub const T_HELLO: u8 = 1;
pub const T_HELLO_ACK: u8 = 2;
pub const T_REFUSE: u8 = 3;
pub const T_IDENT_REQ: u8 = 4;
pub const T_IDENT: u8 = 5;

/// Largest encoded control message.
pub const MAX_CONTROL: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum RefuseReason {
    MajorMismatch = 1,
    Caps = 2,
    Frame = 3,
    Nonce = 4,
}

impl RefuseReason {
    pub const fn from_u8(n: u8) -> Option<RefuseReason> {
        match n {
            1 => Some(RefuseReason::MajorMismatch),
            2 => Some(RefuseReason::Caps),
            3 => Some(RefuseReason::Frame),
            4 => Some(RefuseReason::Nonce),
            _ => None,
        }
    }
}

/// HELLO and the body of HELLO_ACK. `credits` and `window` are what the sender grants the other side.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hello {
    pub major: u8,
    pub minor: u8,
    pub caps: u32,
    pub max_frame: u16,
    pub window: u16,
    pub credits: [u16; CHANNELS],
    pub nonce: u32,
    pub build_id: u32,
}

/// IDENT: who this side is (#514's lesson: free and minimum heap on the wire). No MAC.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ident {
    pub chip: u8,
    pub major: u8,
    pub minor: u8,
    pub build_id: u32,
    pub md5: [u8; 16],
    pub free_heap: u32,
    pub min_heap: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Control {
    Hello(Hello),
    HelloAck { hello: Hello, echo: u32, session: u16 },
    Refuse { reason: RefuseReason, major: u8, minor: u8, echo: u32 },
    IdentReq,
    Ident(Ident),
}

struct W<'a> {
    buf: &'a mut [u8],
    n: usize,
}

impl W<'_> {
    fn put(&mut self, s: &[u8]) -> Option<()> {
        let end = self.n.checked_add(s.len())?;
        self.buf.get_mut(self.n..end)?.copy_from_slice(s);
        self.n = end;
        Some(())
    }
}

struct R<'a> {
    buf: &'a [u8],
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.buf.split_at_checked(n)?;
        self.buf = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn done(&self) -> Option<()> {
        self.buf.is_empty().then_some(())
    }
}

fn put_hello(w: &mut W, h: &Hello) -> Option<()> {
    w.put(&[h.major, h.minor])?;
    w.put(&h.caps.to_le_bytes())?;
    w.put(&h.max_frame.to_le_bytes())?;
    w.put(&h.window.to_le_bytes())?;
    for c in h.credits {
        w.put(&c.to_le_bytes())?;
    }
    w.put(&h.nonce.to_le_bytes())?;
    w.put(&h.build_id.to_le_bytes())
}

fn get_hello(r: &mut R) -> Option<Hello> {
    let major = r.u8()?;
    let minor = r.u8()?;
    let caps = r.u32()?;
    let max_frame = r.u16()?;
    let window = r.u16()?;
    let mut credits = [0u16; CHANNELS];
    for c in credits.iter_mut() {
        *c = r.u16()?;
    }
    Some(Hello { major, minor, caps, max_frame, window, credits, nonce: r.u32()?, build_id: r.u32()? })
}

impl Control {
    /// Encodes into `out`; `None` if `out` is too small.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let mut w = W { buf: out, n: 0 };
        match self {
            Control::Hello(h) => {
                w.put(&[T_HELLO])?;
                put_hello(&mut w, h)?;
            }
            Control::HelloAck { hello, echo, session } => {
                w.put(&[T_HELLO_ACK])?;
                put_hello(&mut w, hello)?;
                w.put(&echo.to_le_bytes())?;
                w.put(&session.to_le_bytes())?;
            }
            Control::Refuse { reason, major, minor, echo } => {
                w.put(&[T_REFUSE, *reason as u8, *major, *minor])?;
                w.put(&echo.to_le_bytes())?;
            }
            Control::IdentReq => w.put(&[T_IDENT_REQ])?,
            Control::Ident(i) => {
                w.put(&[T_IDENT, i.chip, i.major, i.minor])?;
                w.put(&i.build_id.to_le_bytes())?;
                w.put(&i.md5)?;
                w.put(&i.free_heap.to_le_bytes())?;
                w.put(&i.min_heap.to_le_bytes())?;
            }
        }
        Some(w.n)
    }

    /// Decodes exactly one message; `None` for an unknown type, a bad field or any trailing byte.
    pub fn decode(payload: &[u8]) -> Option<Control> {
        let mut r = R { buf: payload };
        let msg = match r.u8()? {
            T_HELLO => Control::Hello(get_hello(&mut r)?),
            T_HELLO_ACK => {
                let hello = get_hello(&mut r)?;
                Control::HelloAck { hello, echo: r.u32()?, session: r.u16()? }
            }
            T_REFUSE => Control::Refuse {
                reason: RefuseReason::from_u8(r.u8()?)?,
                major: r.u8()?,
                minor: r.u8()?,
                echo: r.u32()?,
            },
            T_IDENT_REQ => Control::IdentReq,
            T_IDENT => {
                let (chip, major, minor, build_id) = (r.u8()?, r.u8()?, r.u8()?, r.u32()?);
                let md5: [u8; 16] = r.take(16)?.try_into().ok()?;
                Control::Ident(Ident { chip, major, minor, build_id, md5, free_heap: r.u32()?, min_heap: r.u32()? })
            }
            _ => return None,
        };
        r.done()?;
        Some(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn hello() -> Hello {
        Hello {
            major: 1,
            minor: 2,
            caps: 0x1F,
            max_frame: 1536,
            window: 8,
            credits: [1, 2, 3, 4, 5, 6, 7],
            nonce: 0xDEAD_BEEF,
            build_id: 0x0102_0304,
        }
    }

    #[test]
    fn sizes() {
        let mut b = [0u8; MAX_CONTROL];
        assert_eq!(Control::Hello(hello()).encode(&mut b), Some(33));
        assert_eq!(Control::HelloAck { hello: hello(), echo: 1, session: 2 }.encode(&mut b), Some(39));
        assert_eq!(Control::Refuse { reason: RefuseReason::Caps, major: 1, minor: 0, echo: 3 }.encode(&mut b), Some(8));
        assert_eq!(Control::IdentReq.encode(&mut b), Some(1));
        let i = Ident { chip: 1, major: 1, minor: 0, build_id: 2, md5: [3; 16], free_heap: 4, min_heap: 5 };
        assert_eq!(Control::Ident(i).encode(&mut b), Some(32));
        assert_eq!(Control::Hello(hello()).encode(&mut b[..10]), None);
    }

    #[test]
    fn trailing_byte_and_bad_reason_refused() {
        let mut b = [0u8; MAX_CONTROL];
        let n = Control::IdentReq.encode(&mut b).unwrap();
        assert!(Control::decode(&b[..n]).is_some());
        assert!(Control::decode(&[T_IDENT_REQ, 0]).is_none());
        assert!(Control::decode(&[T_REFUSE, 9, 1, 0, 0, 0, 0, 0]).is_none());
        assert!(Control::decode(&[]).is_none());
        assert!(Control::decode(&[99]).is_none());
    }

    proptest! {
        #[test]
        fn any_bytes_decode_or_none(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            if let Some(c) = Control::decode(&bytes) {
                let mut b = [0u8; 64];
                let n = c.encode(&mut b).unwrap();
                prop_assert_eq!(&b[..n], &bytes[..]);
            }
        }
    }
}
