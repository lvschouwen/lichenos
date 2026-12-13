//! LoRa channel bodies (channel 3, minor 4, #637): the host asks the C6 to transmit a MeshCore frame at a class and
//! priority, the C6 says whether it took it and later what it cost in airtime, hands up the frames it hears, and reports
//! its airtime meter. The first payload byte is the kind; fields follow little endian, no padding, and a body must be
//! consumed exactly (trailing bytes are a refusal).
//!
//! | kind | name           | direction      | layout after the kind byte                                              |
//! |------|----------------|----------------|-------------------------------------------------------------------------|
//! | 1    | TX             | host to device | seq u16, class u8, prio u8, len u8 (1..=255), frame                     |
//! | 2    | AIRTIME_REQ    | host to device | nothing                                                                 |
//! | 3    | RADIO          | host to device | mode u8 (0 off, 1 receive)                                              |
//! | 0x81 | TX_ACK         | device to host | seq u16, status u8 (0 queued, else a [`TxRefusal`])                     |
//! | 0x82 | TX_DONE        | device to host | seq u16, airtime_us u32 (what the meter charged for the frame)          |
//! | 0x83 | RX             | device to host | rssi i16 (dBm), snr_q4 i8, len u8 (1..=255), frame                      |
//! | 0x84 | AIRTIME_STATUS | device to host | state u8, region_cap_pm u16, window_s u16, class 0 and class 1 (used_ms u32, left_ms u32 each) |
//!
//! **Who decides.** The device. A TX that is out of policy (a class or priority it does not know, a bulk class while bulk is
//! off, an empty or oversize frame) is refused `Policy`/`TooLong` whatever the host's own checks said; a frame that does not
//! fit the airtime left is refused `Airtime` before it is queued; a full queue is `Busy`; a radio that is off (airplane mode,
//! switched off) is `Off`. The host's guard is for the person; this one is for a hostile host.
//!
//! **A queued frame ends in one of two bodies:** TX_DONE when it went on air, or a second TX_ACK with the reason (`Off`,
//! `Failed`) when it was dropped, so the host's status for it never stays open.
//!
//! **Radio mode.** The device boots and resets into `Off`, goes back to `Off` when the session ends or the host is lost,
//! and refuses (and counts) every TX while `Off`; the host asserts the mode it wants in each session. TX is never a mode:
//! every transmission is its own TX request, bounded and metered. The device answers RADIO with AIRTIME_STATUS. A RADIO
//! body the device cannot read (an unknown mode) means `Off`.
//!
//! **Class and priority.** Class 0 is ordinary mesh traffic and is never starved by class 1, the bulk class that an OTA
//! transfer would use. Priority orders frames inside the device's queue (1 messages, 2 paths, 3 adverts: smaller first).
//! The device sends AIRTIME_STATUS on AIRTIME_REQ and after every TX_DONE.

// Every index below follows a length check on the same body (`rest.len() == ...`), and the fuzz tests run every kind.
#![allow(clippy::indexing_slicing)]

pub const L_TX: u8 = 1;
pub const L_AIRTIME_REQ: u8 = 2;
pub const L_RADIO: u8 = 3;
pub const L_TX_ACK: u8 = 0x81;
pub const L_TX_DONE: u8 = 0x82;
pub const L_RX: u8 = 0x83;
pub const L_AIRTIME_STATUS: u8 = 0x84;

/// A MeshCore frame is at most this long on air.
pub const FRAME_MAX: usize = 255;
/// The longest body (a TX or an RX with the longest frame).
pub const BODY_MAX: usize = 6 + FRAME_MAX;
pub const AIRTIME_STATUS_LEN: usize = 22;

/// What a frame is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Class {
    /// Ordinary mesh traffic: messages, adverts, paths.
    Mesh = 0,
    /// Bulk transfer (an OTA): limited to what is left after class 0's reserve.
    Bulk = 1,
}

impl Class {
    pub const fn from_u8(n: u8) -> Option<Class> {
        match n {
            0 => Some(Class::Mesh),
            1 => Some(Class::Bulk),
            _ => None,
        }
    }
}

/// Queue order inside the device, smaller first (the firmware's `sendPacket` priorities).
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
#[repr(u8)]
pub enum Prio {
    Message = 1,
    Path = 2,
    Advert = 3,
}

impl Prio {
    pub const fn from_u8(n: u8) -> Option<Prio> {
        match n {
            1 => Some(Prio::Message),
            2 => Some(Prio::Path),
            3 => Some(Prio::Advert),
            _ => None,
        }
    }
}

/// Why the device did not take a frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum TxRefusal {
    /// Out of policy: an unknown class or priority, bulk while it is off.
    Policy = 1,
    /// Not enough airtime left in this window for this frame.
    Airtime = 2,
    /// The transmit queue is full.
    Busy = 3,
    /// The radio is off (airplane mode, switched off, not started).
    Off = 4,
    /// An empty frame, or one over `FRAME_MAX`.
    TooLong = 5,
    /// Accepted, then not sent: the radio failed or the transmission was cut off.
    Failed = 6,
}

impl TxRefusal {
    pub const fn from_u8(n: u8) -> Option<TxRefusal> {
        match n {
            1 => Some(TxRefusal::Policy),
            2 => Some(TxRefusal::Airtime),
            3 => Some(TxRefusal::Busy),
            4 => Some(TxRefusal::Off),
            5 => Some(TxRefusal::TooLong),
            6 => Some(TxRefusal::Failed),
            _ => None,
        }
    }
}

/// Where the device's LoRa radio stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum RadioState {
    /// Off: airplane mode, switched off or not started; nothing is sent or heard.
    Off = 0,
    Ready = 1,
    /// The radio could not be brought up.
    Fault = 2,
}

impl RadioState {
    pub const fn from_u8(n: u8) -> Option<RadioState> {
        match n {
            0 => Some(RadioState::Off),
            1 => Some(RadioState::Ready),
            2 => Some(RadioState::Fault),
            _ => None,
        }
    }
}

/// One class's airtime in the current window.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ClassAirtime {
    pub used_ms: u32,
    pub left_ms: u32,
}

/// The device's meter, as reported.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AirtimeStatus {
    pub state: RadioState,
    /// The region's duty cycle cap in permille (100 = 10 %): what no setting can exceed.
    pub region_cap_pm: u16,
    /// The meter's window in seconds.
    pub window_s: u16,
    pub mesh: ClassAirtime,
    pub bulk: ClassAirtime,
}

/// Whether the radio may be used at all. There is no transmit mode.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum RadioMode {
    #[default]
    Off = 0,
    /// Receive; a TX request may be accepted.
    Rx = 1,
}

impl RadioMode {
    pub const fn from_u8(n: u8) -> Option<RadioMode> {
        match n {
            0 => Some(RadioMode::Off),
            1 => Some(RadioMode::Rx),
            _ => None,
        }
    }
}

/// What the host sends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Request<'a> {
    Tx { seq: u16, class: Class, prio: Prio, frame: &'a [u8] },
    AirtimeReq,
    Radio { mode: RadioMode },
}

/// What the device sends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event<'a> {
    TxAck { seq: u16, status: Result<(), TxRefusal> },
    TxDone { seq: u16, airtime_us: u32 },
    Rx { rssi_dbm: i16, snr_q4: i8, frame: &'a [u8] },
    Airtime(AirtimeStatus),
}

fn put(out: &mut [u8], at: usize, b: &[u8]) -> Option<usize> {
    let end = at.checked_add(b.len())?;
    out.get_mut(at..end)?.copy_from_slice(b);
    Some(end)
}

impl Request<'_> {
    /// Encodes into `out`; `None` if `out` is too small or the frame is empty or over `FRAME_MAX`.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        match *self {
            Request::AirtimeReq => put(out, 0, &[L_AIRTIME_REQ]),
            Request::Radio { mode } => put(out, 0, &[L_RADIO, mode as u8]),
            Request::Tx { seq, class, prio, frame } => {
                if frame.is_empty() || frame.len() > FRAME_MAX {
                    return None;
                }
                let [s0, s1] = seq.to_le_bytes();
                let n = put(out, 0, &[L_TX, s0, s1, class as u8, prio as u8, frame.len() as u8])?;
                put(out, n, frame)
            }
        }
    }
}

/// Why a body does not parse. The device answers a host TX it cannot parse with a refusal where it can name one; a body it
/// cannot even frame is dropped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bad {
    Empty,
    UnknownKind,
    /// Too short, or bytes left over.
    Length,
    /// A class, priority, state or status byte outside its set.
    Value,
}

impl<'a> Request<'a> {
    pub fn decode(body: &'a [u8]) -> Result<Request<'a>, Bad> {
        let (&kind, rest) = body.split_first().ok_or(Bad::Empty)?;
        match kind {
            L_AIRTIME_REQ if rest.is_empty() => Ok(Request::AirtimeReq),
            L_AIRTIME_REQ => Err(Bad::Length),
            L_RADIO => {
                let [mode] = rest else { return Err(Bad::Length) };
                Ok(Request::Radio { mode: RadioMode::from_u8(*mode).ok_or(Bad::Value)? })
            }
            L_TX => {
                let [s0, s1, class, prio, len, frame @ ..] = rest else { return Err(Bad::Length) };
                if frame.len() != usize::from(*len) {
                    return Err(Bad::Length);
                }
                if frame.is_empty() {
                    return Err(Bad::Value);
                }
                Ok(Request::Tx {
                    seq: u16::from_le_bytes([*s0, *s1]),
                    class: Class::from_u8(*class).ok_or(Bad::Value)?,
                    prio: Prio::from_u8(*prio).ok_or(Bad::Value)?,
                    frame,
                })
            }
            _ => Err(Bad::UnknownKind),
        }
    }
}

impl Event<'_> {
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        match *self {
            Event::TxAck { seq, status } => {
                let [s0, s1] = seq.to_le_bytes();
                put(out, 0, &[L_TX_ACK, s0, s1, status.err().map_or(0, |r| r as u8)])
            }
            Event::TxDone { seq, airtime_us } => {
                let [s0, s1] = seq.to_le_bytes();
                let n = put(out, 0, &[L_TX_DONE, s0, s1])?;
                put(out, n, &airtime_us.to_le_bytes())
            }
            Event::Rx { rssi_dbm, snr_q4, frame } => {
                if frame.is_empty() || frame.len() > FRAME_MAX {
                    return None;
                }
                let [r0, r1] = rssi_dbm.to_le_bytes();
                let n = put(out, 0, &[L_RX, r0, r1, snr_q4.to_le_bytes()[0], frame.len() as u8])?;
                put(out, n, frame)
            }
            Event::Airtime(a) => {
                let [c0, c1] = a.region_cap_pm.to_le_bytes();
                let [w0, w1] = a.window_s.to_le_bytes();
                let n = put(out, 0, &[L_AIRTIME_STATUS, a.state as u8, c0, c1, w0, w1])?;
                let n = put(out, n, &a.mesh.used_ms.to_le_bytes())?;
                let n = put(out, n, &a.mesh.left_ms.to_le_bytes())?;
                let n = put(out, n, &a.bulk.used_ms.to_le_bytes())?;
                put(out, n, &a.bulk.left_ms.to_le_bytes())
            }
        }
    }
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

impl<'a> Event<'a> {
    pub fn decode(body: &'a [u8]) -> Result<Event<'a>, Bad> {
        let (&kind, rest) = body.split_first().ok_or(Bad::Empty)?;
        match kind {
            L_TX_ACK => {
                let [s0, s1, st] = rest else { return Err(Bad::Length) };
                let status = match *st {
                    0 => Ok(()),
                    n => Err(TxRefusal::from_u8(n).ok_or(Bad::Value)?),
                };
                Ok(Event::TxAck { seq: u16::from_le_bytes([*s0, *s1]), status })
            }
            L_TX_DONE => {
                if rest.len() != 6 {
                    return Err(Bad::Length);
                }
                Ok(Event::TxDone { seq: u16::from_le_bytes([rest[0], rest[1]]), airtime_us: u32le(&rest[2..]) })
            }
            L_RX => {
                let [r0, r1, snr, len, frame @ ..] = rest else { return Err(Bad::Length) };
                if frame.len() != usize::from(*len) {
                    return Err(Bad::Length);
                }
                if frame.is_empty() {
                    return Err(Bad::Value);
                }
                Ok(Event::Rx { rssi_dbm: i16::from_le_bytes([*r0, *r1]), snr_q4: i8::from_le_bytes([*snr]), frame })
            }
            L_AIRTIME_STATUS => {
                if rest.len() != AIRTIME_STATUS_LEN - 1 {
                    return Err(Bad::Length);
                }
                Ok(Event::Airtime(AirtimeStatus {
                    state: RadioState::from_u8(rest[0]).ok_or(Bad::Value)?,
                    region_cap_pm: u16::from_le_bytes([rest[1], rest[2]]),
                    window_s: u16::from_le_bytes([rest[3], rest[4]]),
                    mesh: ClassAirtime { used_ms: u32le(&rest[5..]), left_ms: u32le(&rest[9..]) },
                    bulk: ClassAirtime { used_ms: u32le(&rest[13..]), left_ms: u32le(&rest[17..]) },
                }))
            }
            _ => Err(Bad::UnknownKind),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    fn enc_req(r: &Request) -> Vec<u8> {
        let mut b = [0u8; BODY_MAX];
        let n = r.encode(&mut b).unwrap();
        b[..n].to_vec()
    }
    fn enc_ev(e: &Event) -> Vec<u8> {
        let mut b = [0u8; BODY_MAX];
        let n = e.encode(&mut b).unwrap();
        b[..n].to_vec()
    }

    #[test]
    fn requests_round_trip_with_the_documented_layout() {
        let f = [1u8, 2, 3];
        let r = Request::Tx { seq: 0x0201, class: Class::Bulk, prio: Prio::Advert, frame: &f };
        assert_eq!(enc_req(&r), [1, 1, 2, 1, 3, 3, 1, 2, 3]);
        assert_eq!(Request::decode(&enc_req(&r)), Ok(r));
        assert_eq!(enc_req(&Request::AirtimeReq), [2]);
        assert_eq!(Request::decode(&[2]), Ok(Request::AirtimeReq));
        let big = [7u8; FRAME_MAX];
        let r = Request::Tx { seq: 1, class: Class::Mesh, prio: Prio::Message, frame: &big };
        assert_eq!(Request::decode(&enc_req(&r)), Ok(r));
    }

    #[test]
    fn events_round_trip_with_the_documented_layout() {
        let e = Event::TxAck { seq: 5, status: Err(TxRefusal::Airtime) };
        assert_eq!(enc_ev(&e), [0x81, 5, 0, 2]);
        assert_eq!(Event::decode(&enc_ev(&e)), Ok(e));
        let ok = Event::TxAck { seq: 5, status: Ok(()) };
        assert_eq!(enc_ev(&ok), [0x81, 5, 0, 0]);
        let d = Event::TxDone { seq: 9, airtime_us: 195_072 };
        assert_eq!(enc_ev(&d), [0x82, 9, 0, 0x00, 0xFA, 0x02, 0]);
        assert_eq!(Event::decode(&enc_ev(&d)), Ok(d));
        let f = [0x19u8, 0, 0xAA];
        let rx = Event::Rx { rssi_dbm: -97, snr_q4: -12, frame: &f };
        assert_eq!(enc_ev(&rx), [0x83, 0x9F, 0xFF, 0xF4, 3, 0x19, 0, 0xAA]);
        assert_eq!(Event::decode(&enc_ev(&rx)), Ok(rx));
        let a = Event::Airtime(AirtimeStatus {
            state: RadioState::Ready,
            region_cap_pm: 100,
            window_s: 3600,
            mesh: ClassAirtime { used_ms: 1200, left_ms: 34_800 },
            bulk: ClassAirtime { used_ms: 0, left_ms: 0 },
        });
        let b = enc_ev(&a);
        assert_eq!((b.len(), b[0]), (AIRTIME_STATUS_LEN, 0x84));
        assert_eq!(Event::decode(&b), Ok(a));
    }

    #[test]
    fn what_does_not_fit_the_layout_is_refused_whatever_the_kind() {
        assert_eq!(Request::decode(&[]), Err(Bad::Empty));
        assert_eq!(Request::decode(&[9]), Err(Bad::UnknownKind));
        assert_eq!(Request::decode(&[2, 0]), Err(Bad::Length), "AIRTIME_REQ has no body");
        // TX: short, a length that disagrees with the frame, trailing bytes, empty frame, bad class or priority
        assert_eq!(Request::decode(&[1, 0, 0, 0, 1]), Err(Bad::Length));
        assert_eq!(Request::decode(&[1, 0, 0, 0, 1, 3, 1, 2]), Err(Bad::Length));
        assert_eq!(Request::decode(&[1, 0, 0, 0, 1, 1, 1, 2]), Err(Bad::Length));
        assert_eq!(Request::decode(&[1, 0, 0, 0, 1, 0]), Err(Bad::Value));
        assert_eq!(Request::decode(&[1, 0, 0, 2, 1, 1, 9]), Err(Bad::Value));
        assert_eq!(Request::decode(&[1, 0, 0, 0, 0, 1, 9]), Err(Bad::Value));
        assert_eq!(Request::decode(&[1, 0, 0, 0, 4, 1, 9]), Err(Bad::Value));
        // events
        assert_eq!(Event::decode(&[0x81, 1, 0]), Err(Bad::Length));
        assert_eq!(Event::decode(&[0x81, 1, 0, 9]), Err(Bad::Value));
        assert_eq!(Event::decode(&[0x82, 1, 0, 0, 0, 0]), Err(Bad::Length));
        assert_eq!(Event::decode(&[0x83, 0, 0, 0, 0]), Err(Bad::Value));
        assert_eq!(Event::decode(&[0x83, 0, 0, 0, 2, 1]), Err(Bad::Length));
        assert_eq!(Event::decode(&[0x84]), Err(Bad::Length));
        let mut st = [0u8; AIRTIME_STATUS_LEN];
        st[0] = 0x84;
        st[1] = 7;
        assert_eq!(Event::decode(&st), Err(Bad::Value), "an unknown radio state");
        assert_eq!(Event::decode(&[0x01]), Err(Bad::UnknownKind), "a host kind from the device");
    }

    #[test]
    fn encoders_refuse_what_the_wire_cannot_carry() {
        let mut b = [0u8; 8];
        assert_eq!(Request::Tx { seq: 0, class: Class::Mesh, prio: Prio::Message, frame: &[] }.encode(&mut b), None);
        assert_eq!(
            Request::Tx { seq: 0, class: Class::Mesh, prio: Prio::Message, frame: &[0; FRAME_MAX + 1] }
                .encode(&mut [0u8; 400]),
            None
        );
        assert_eq!(
            Request::Tx { seq: 0, class: Class::Mesh, prio: Prio::Message, frame: &[0; 10] }.encode(&mut b),
            None
        );
        assert_eq!(Event::Rx { rssi_dbm: 0, snr_q4: 0, frame: &[] }.encode(&mut b), None);
    }

    #[test]
    fn no_byte_string_makes_the_decoders_panic() {
        let mut seed = 0x9E37_79B9u32;
        for _ in 0..20_000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (seed >> 24) as usize % 30;
            let b: Vec<u8> = (0..n)
                .map(|i| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if i == 0 {
                        [1, 2, 0x81, 0x82, 0x83, 0x84][(seed >> 16) as usize % 6]
                    } else {
                        (seed >> 16) as u8
                    }
                })
                .collect();
            let _ = Request::decode(&b);
            let _ = Event::decode(&b);
        }
    }

    #[test]
    fn a_decoded_message_encodes_back_to_the_same_bytes() {
        let mut seed = 7u32;
        for _ in 0..20_000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (seed >> 24) as usize % 12;
            let b: Vec<u8> = (0..n)
                .map(|i| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if i == 0 {
                        [1, 0x81, 0x83][(seed >> 16) as usize % 3]
                    } else {
                        (seed >> 18) as u8 % 4
                    }
                })
                .collect();
            if let Ok(r) = Request::decode(&b) {
                assert_eq!(enc_req(&r), b, "one encoding per request");
            }
            if let Ok(e) = Event::decode(&b) {
                assert_eq!(enc_ev(&e), b, "one encoding per event");
            }
        }
    }
}
