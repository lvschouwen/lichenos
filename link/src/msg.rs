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
//! | 6    | QUIESCE   | reason u8 (1 install, 2 reset), token u32 (minor 1, host to device)                     |
//! | 7    | QUIESCE_ACK | token u32 (minor 1, device to host: radios are stopped)                              |
//! | 8    | ERROR     | code u16, channel u8 (0xFF = none), detail u32 (minor 1, either direction)              |
//! | 9    | TIME_REQ  | t1 u64 (the host's microsecond clock; minor 2, host to device)                           |
//! | 10   | TIME      | t1 u64 (echo), t2 u64 (the device's microsecond clock), gen u32 (the device's boot generation, never 0; minor 2, device to host) |
//! | 11   | BT_SET    | on u8 (0 or 1): Bluetooth is wanted, in this session only (`CAP_BT`, host to device)    |
//! | 12   | BT_STATE  | state u8 (0 off, 1 on, 2 refused), reason u8 (`bt_refusal`; 0 unless refused) (`CAP_BT`, device to host) |
//!
//! HELLO, HELLO_ACK and REFUSE travel in session 0 (seq 0, ack 0, credit 0); IDENT_REQ and IDENT inside a session.

use crate::frame::{CHANNELS, MINOR_NET};

pub const T_HELLO: u8 = 1;
pub const T_HELLO_ACK: u8 = 2;
pub const T_REFUSE: u8 = 3;
pub const T_IDENT_REQ: u8 = 4;
pub const T_IDENT: u8 = 5;
pub const T_QUIESCE: u8 = 6;
pub const T_QUIESCE_ACK: u8 = 7;
pub const T_ERROR: u8 = 8;
pub const T_TIME_REQ: u8 = 9;
pub const T_TIME: u8 = 10;
pub const T_BT_SET: u8 = 11;
pub const T_BT_STATE: u8 = 12;

/// ERROR channel field meaning "no channel".
pub const NO_CHANNEL: u8 = 0xFF;

/// ERROR codes. Append-only; a receiver accepts an unknown code (it is only reported).
pub mod error_code {
    /// The request is not supported by this firmware.
    pub const UNSUPPORTED: u16 = 1;
    /// Radio policy refused the request (region, power, duty cycle, airplane mode).
    pub const POLICY: u16 = 2;
    /// A radio or peripheral fault.
    pub const FAULT: u16 = 3;
    /// A queue overflowed and frames were dropped; `detail` is the drop count.
    pub const OVERLOAD: u16 = 4;
    /// A request arrived in a state that cannot take it (for instance traffic while quiesced).
    pub const BUSY: u16 = 5;
}

/// Why Bluetooth stays off although the host asked for it. Append-only; a receiver accepts an unknown reason (it is only
/// reported).
pub mod bt_refusal {
    /// Not enough free memory for the controller next to what runs already.
    pub const NO_MEMORY: u8 = 1;
    /// This image has no Bluetooth controller.
    pub const NOT_IN_IMAGE: u8 = 2;
    /// No host to be on for: it said that it is about to install or reset (QUIESCE).
    pub const NO_LIVE_HOST: u8 = 3;
    /// The controller did not start.
    pub const FAULT: u8 = 4;
}

/// The longest a device may take to answer BT_SET: its radio finishes a join or a scan first. The host gives up after it.
pub const BT_ANSWER_MS: u32 = 20_000;

/// What the device's Bluetooth controller is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BtState {
    Off,
    /// It runs, and the HCI channel carries its packets.
    On,
    /// It stays off; the reason is one of [`bt_refusal`], or one that only a newer device knows.
    Refused(u8),
}

/// Largest encoded control message.
pub const MAX_CONTROL: usize = 41;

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

/// Why the C6 is asked to stop its radios.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum QuiesceReason {
    /// An image install follows; the P4 will reset the C6 into its ROM loader.
    Install = 1,
    /// A reset follows.
    Reset = 2,
}

impl QuiesceReason {
    pub const fn from_u8(n: u8) -> Option<QuiesceReason> {
        match n {
            1 => Some(QuiesceReason::Install),
            2 => Some(QuiesceReason::Reset),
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
    HelloAck {
        hello: Hello,
        echo: u32,
        session: u16,
    },
    Refuse {
        reason: RefuseReason,
        major: u8,
        minor: u8,
        echo: u32,
    },
    IdentReq,
    Ident(Ident),
    /// Host to device: stop the radios; answer with `QuiesceAck` carrying the same token.
    Quiesce {
        reason: QuiesceReason,
        token: u32,
    },
    /// Device to host: the radios are stopped.
    QuiesceAck {
        token: u32,
    },
    /// An explicit error report. `channel` is a channel number or [`NO_CHANNEL`].
    Error {
        code: u16,
        channel: u8,
        detail: u32,
    },
    /// Host to device (#779): what time is it? `t1` is the host's microsecond clock when it sent this.
    TimeReq {
        t1: u64,
    },
    /// Device to host: the answer. `t1` is echoed, `t2` is the device's microsecond clock when it answered, `gen` its
    /// boot generation (never 0; it changes on every device restart, so an offset from an older boot is never reused).
    Time {
        t1: u64,
        t2: u64,
        r#gen: u32,
    },
    /// Host to device (#873): whether Bluetooth is wanted. It counts for the session it is sent in; every session starts
    /// with Bluetooth off.
    BtSet {
        on: bool,
    },
    /// Device to host: the answer to `BtSet`, and any later change.
    BtState(BtState),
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
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn done(&self) -> Option<()> {
        self.buf.is_empty().then_some(())
    }
}

/// Credits in the fixed part of a HELLO (channels 0..=6); channel 7's follows the build id from minor 3.
const FIXED_CREDITS: usize = 7;

fn put_hello(w: &mut W, h: &Hello) -> Option<()> {
    w.put(&[h.major, h.minor])?;
    w.put(&h.caps.to_le_bytes())?;
    w.put(&h.max_frame.to_le_bytes())?;
    w.put(&h.window.to_le_bytes())?;
    for c in h.credits.iter().take(FIXED_CREDITS) {
        w.put(&c.to_le_bytes())?;
    }
    w.put(&h.nonce.to_le_bytes())?;
    w.put(&h.build_id.to_le_bytes())?;
    if h.minor >= MINOR_NET {
        w.put(&h.credits.last().copied().unwrap_or(0).to_le_bytes())?;
    }
    Some(())
}

fn get_hello(r: &mut R) -> Option<Hello> {
    let major = r.u8()?;
    let minor = r.u8()?;
    let caps = r.u32()?;
    let max_frame = r.u16()?;
    let window = r.u16()?;
    let mut credits = [0u16; CHANNELS];
    // The last channel's credit is not in the fixed part: it follows the build id from minor 3 on.
    for c in credits.iter_mut().take(FIXED_CREDITS) {
        *c = r.u16()?;
    }
    let nonce = r.u32()?;
    let build_id = r.u32()?;
    if minor >= MINOR_NET {
        *credits.last_mut()? = r.u16()?;
    }
    Some(Hello { major, minor, caps, max_frame, window, credits, nonce, build_id })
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
            Control::Quiesce { reason, token } => {
                w.put(&[T_QUIESCE, *reason as u8])?;
                w.put(&token.to_le_bytes())?;
            }
            Control::QuiesceAck { token } => {
                w.put(&[T_QUIESCE_ACK])?;
                w.put(&token.to_le_bytes())?;
            }
            Control::Error { code, channel, detail } => {
                w.put(&[T_ERROR])?;
                w.put(&code.to_le_bytes())?;
                w.put(&[*channel])?;
                w.put(&detail.to_le_bytes())?;
            }
            Control::TimeReq { t1 } => {
                w.put(&[T_TIME_REQ])?;
                w.put(&t1.to_le_bytes())?;
            }
            Control::Time { t1, t2, r#gen: gen_no } => {
                w.put(&[T_TIME])?;
                w.put(&t1.to_le_bytes())?;
                w.put(&t2.to_le_bytes())?;
                w.put(&gen_no.to_le_bytes())?;
            }
            Control::BtSet { on } => w.put(&[T_BT_SET, u8::from(*on)])?,
            Control::BtState(s) => {
                let (state, reason) = match s {
                    BtState::Off => (0, 0),
                    BtState::On => (1, 0),
                    BtState::Refused(why) => (2, *why),
                };
                w.put(&[T_BT_STATE, state, reason])?;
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
            T_QUIESCE => Control::Quiesce { reason: QuiesceReason::from_u8(r.u8()?)?, token: r.u32()? },
            T_QUIESCE_ACK => Control::QuiesceAck { token: r.u32()? },
            T_ERROR => {
                let (code, channel) = (r.u16()?, r.u8()?);
                if channel != NO_CHANNEL && usize::from(channel) >= CHANNELS {
                    return None;
                }
                Control::Error { code, channel, detail: r.u32()? }
            }
            T_TIME_REQ => Control::TimeReq { t1: r.u64()? },
            T_TIME => {
                let (t1, t2, gen_no) = (r.u64()?, r.u64()?, r.u32()?);
                if gen_no == 0 {
                    return None;
                }
                Control::Time { t1, t2, r#gen: gen_no }
            }
            T_BT_SET => match r.u8()? {
                0 => Control::BtSet { on: false },
                1 => Control::BtSet { on: true },
                _ => return None,
            },
            T_BT_STATE => Control::BtState(match (r.u8()?, r.u8()?) {
                (0, 0) => BtState::Off,
                (1, 0) => BtState::On,
                (2, why) => BtState::Refused(why),
                _ => return None,
            }),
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
            credits: [1, 2, 3, 4, 5, 6, 7, 8],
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
        assert_eq!(Control::Quiesce { reason: QuiesceReason::Install, token: 1 }.encode(&mut b), Some(6));
        assert_eq!(Control::QuiesceAck { token: 1 }.encode(&mut b), Some(5));
        assert_eq!(Control::Error { code: 1, channel: NO_CHANNEL, detail: 2 }.encode(&mut b), Some(8));
        assert_eq!(Control::TimeReq { t1: 1 }.encode(&mut b), Some(9));
        assert_eq!(Control::Time { t1: 1, t2: 2, r#gen: 3 }.encode(&mut b), Some(21));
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

    #[test]
    fn minor_three_hello_carries_channel_seven_credit() {
        let mut b = [0u8; MAX_CONTROL];
        let h3 = Hello { minor: 3, ..hello() };
        assert_eq!(Control::Hello(h3).encode(&mut b), Some(35));
        assert_eq!(Control::decode(&b[..35]), Some(Control::Hello(h3)));
        assert_eq!(Control::HelloAck { hello: h3, echo: 1, session: 2 }.encode(&mut b), Some(41));
        assert_eq!(Control::decode(&b[..41]), Some(Control::HelloAck { hello: h3, echo: 1, session: 2 }));
        // a minor-2 HELLO has no slot for it: the credit reads back as 0, and the longer form is not accepted
        let h2 = Hello { minor: 2, ..hello() };
        assert_eq!(Control::Hello(h2).encode(&mut b), Some(33));
        assert_eq!(Control::decode(&b[..33]).map(|c| matches!(c, Control::Hello(h) if h.credits[7] == 0)), Some(true));
        Control::Hello(h3).encode(&mut b);
        b[1 + 1] = 2; // minor byte of the 35-byte form claims minor 2
        assert_eq!(Control::decode(&b[..35]), None);
    }

    #[test]
    fn new_messages_refuse_bad_fields() {
        assert!(Control::decode(&[T_QUIESCE, 0, 0, 0, 0, 0]).is_none(), "reason 0");
        assert!(Control::decode(&[T_QUIESCE, 3, 0, 0, 0, 0]).is_none(), "reason 3");
        assert!(Control::decode(&[T_QUIESCE, 1, 0, 0, 0]).is_none(), "truncated");
        assert!(Control::decode(&[T_QUIESCE_ACK, 0, 0, 0, 0, 0]).is_none(), "trailing");
        assert!(Control::decode(&[T_ERROR, 1, 0, 8, 0, 0, 0, 0]).is_none(), "channel 8");
        assert!(Control::decode(&[T_ERROR, 1, 0, 6, 0, 0, 0, 0]).is_some(), "channel 6 is a number, reported as is");
        assert!(Control::decode(&[T_ERROR, 9, 9, 0xFF, 0, 0, 0, 0]).is_some(), "unknown code");
    }

    #[test]
    fn time_messages_refuse_bad_fields() {
        let mut b = [0u8; MAX_CONTROL];
        let n = Control::Time { t1: 1, t2: 2, r#gen: 3 }.encode(&mut b).unwrap();
        assert!(Control::decode(&b[..n]).is_some());
        assert!(Control::decode(&b[..n - 1]).is_none(), "truncated");
        assert!(Control::decode(&[&b[..n], &[0]].concat()).is_none(), "trailing");
        let mut zero_gen = b;
        zero_gen[n - 4..n].copy_from_slice(&0u32.to_le_bytes());
        assert!(Control::decode(&zero_gen[..n]).is_none(), "generation 0 is never live");
        assert!(Control::decode(&[T_TIME_REQ, 0, 0, 0, 0, 0, 0, 0]).is_none(), "short t1");
    }

    #[test]
    fn bluetooth_messages_round_trip_and_refuse_bad_fields() {
        let mut b = [0u8; MAX_CONTROL];
        for (m, bytes) in [
            (Control::BtSet { on: true }, &[11u8, 1][..]),
            (Control::BtSet { on: false }, &[11, 0]),
            (Control::BtState(BtState::Off), &[12, 0, 0]),
            (Control::BtState(BtState::On), &[12, 1, 0]),
            (Control::BtState(BtState::Refused(bt_refusal::NO_MEMORY)), &[12, 2, 1]),
            // a reason that only a newer device knows
            (Control::BtState(BtState::Refused(200)), &[12, 2, 200]),
        ] {
            let n = m.encode(&mut b).unwrap();
            assert_eq!(&b[..n], bytes);
            assert_eq!(Control::decode(bytes), Some(m));
        }
        for bad in [&[11u8][..], &[11, 2], &[11, 1, 0], &[12, 0], &[12, 0, 1], &[12, 1, 4], &[12, 3, 0], &[12, 2, 1, 0]]
        {
            assert_eq!(Control::decode(bad), None, "{bad:?}");
        }
    }

    proptest! {
        #[test]
        fn time_messages_round_trip(t1 in any::<u64>(), t2 in any::<u64>(), gen_no in 1u32..) {
            for m in [Control::TimeReq { t1 }, Control::Time { t1, t2, r#gen: gen_no }] {
                let mut b = [0u8; MAX_CONTROL];
                let n = m.encode(&mut b).unwrap();
                prop_assert_eq!(Control::decode(&b[..n]), Some(m));
            }
        }

        #[test]
        fn new_messages_round_trip(token in any::<u32>(), code in any::<u16>(), detail in any::<u32>(), ch in 0u8..=7) {
            let channel = if ch == 7 { NO_CHANNEL } else { ch };
            for m in [
                Control::Quiesce { reason: QuiesceReason::Install, token },
                Control::Quiesce { reason: QuiesceReason::Reset, token },
                Control::QuiesceAck { token },
                Control::Error { code, channel, detail },
            ] {
                let mut b = [0u8; MAX_CONTROL];
                let n = m.encode(&mut b).unwrap();
                prop_assert_eq!(Control::decode(&b[..n]), Some(m));
            }
        }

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
