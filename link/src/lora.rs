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
//! | 4    | PARAMS         | host to device | [`RadioParams`]: freq_khz u32, bw_hz u32, sf u8, cr u8 (5..=8), tx_dbm i8 (#936)  |
//! | 0x81 | TX_ACK         | device to host | seq u16, status u8 (0 queued, else a [`TxRefusal`])                     |
//! | 0x82 | TX_DONE        | device to host | seq u16, airtime_us u32 (what the meter charged for the frame)          |
//! | 0x83 | RX             | device to host | rssi i16 (dBm), snr_q4 i8, len u8 (1..=255), frame                      |
//! | 0x84 | AIRTIME_STATUS | device to host | state u8, region_cap_pm u16, window_s u16, class 0 and class 1 (used_ms u32, left_ms u32 each) |
//! | 0x85 | PARAMS_STATUS  | device to host | status u8 (0 in force, else a [`ParamsRefusal`]), the [`RadioParams`] now in force (#936) |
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
//!
//! **Radio parameters (#936).** The device boots, and starts every session, with the mesh default ([`RadioParams::DEFAULT`]); the
//! host asks for another with PARAMS and the device answers PARAMS_STATUS with the parameters in force: the new ones when it
//! took them, the old ones and the reason when it did not. The device also sends PARAMS_STATUS once at the start of every
//! session, so a host learns that this device knows PARAMS (**an older device never sends it and drops PARAMS as an unknown
//! kind, so a host that has not seen a PARAMS_STATUS in the session does not send PARAMS**). The device checks every PARAMS
//! against the band plan ([`BANDS`]) and the allowed bandwidths, spreading factors, coding rates and powers, refuses while a
//! frame is queued or on air (`Busy`: their cost was charged at the old parameters), and charges every later frame at the
//! parameters in force. The meter is never reset by a change.

// Every index below follows a length check on the same body (`rest.len() == ...`), and the fuzz tests run every kind.
#![allow(clippy::indexing_slicing)]

pub const L_TX: u8 = 1;
pub const L_AIRTIME_REQ: u8 = 2;
pub const L_RADIO: u8 = 3;
pub const L_PARAMS: u8 = 4;
pub const L_TX_ACK: u8 = 0x81;
pub const L_TX_DONE: u8 = 0x82;
pub const L_RX: u8 = 0x83;
pub const L_AIRTIME_STATUS: u8 = 0x84;
pub const L_PARAMS_STATUS: u8 = 0x85;

/// A MeshCore frame is at most this long on air.
pub const FRAME_MAX: usize = 255;
/// The longest body (a TX or an RX with the longest frame).
pub const BODY_MAX: usize = 6 + FRAME_MAX;
pub const AIRTIME_STATUS_LEN: usize = 22;
/// The bytes of a [`RadioParams`] on the wire.
pub const PARAMS_LEN: usize = 11;

/// One radio configuration of the mesh (#936). The preamble (16 symbols), the sync word and the explicit header are the mesh's
/// and are not parameters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RadioParams {
    /// The carrier, in kHz (whole kHz: 869_618 is 869.618 MHz).
    pub freq_khz: u32,
    pub bw_hz: u32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate as the denominator: 5 is 4/5 ... 8 is 4/8.
    pub cr: u8,
    pub tx_dbm: i8,
}

impl RadioParams {
    /// What the mesh ran on before presets, and what every device boot and session starts with: 869.618 MHz, 62.5 kHz, SF7,
    /// CR 4/5, 22 dBm.
    pub const DEFAULT: RadioParams = RadioParams { freq_khz: 869_618, bw_hz: 62_500, sf: 7, cr: 5, tx_dbm: 22 };

    /// The airtime formula's view of these parameters (preamble 16, the coding rate as its `denominator - 4`).
    pub const fn airtime(&self) -> crate::airtime::LoraParams {
        crate::airtime::LoraParams {
            sf: self.sf,
            bw_hz: self.bw_hz,
            cr: self.cr.saturating_sub(4),
            preamble: crate::airtime::PREAMBLE,
        }
    }

    /// Whether these parameters may be used on air here; the device's check, which the host mirrors only to refuse early.
    pub fn check(&self) -> Result<(), ParamsRefusal> {
        if !ALLOWED_BW.contains(&self.bw_hz) || !(SF_MIN..=SF_MAX).contains(&self.sf) || !(5..=8).contains(&self.cr) {
            return Err(ParamsRefusal::Range);
        }
        if !(TX_DBM_MIN..=TX_DBM_MAX).contains(&self.tx_dbm) {
            return Err(ParamsRefusal::Range);
        }
        // the whole channel, not only its centre, inside one band
        let centre = u64::from(self.freq_khz).saturating_mul(1000);
        let half = u64::from(self.bw_hz) / 2;
        let (lo, hi) = (centre.saturating_sub(half), centre.saturating_add(half));
        if BANDS.iter().any(|b| lo >= u64::from(b.low_hz) && hi <= u64::from(b.high_hz)) {
            Ok(())
        } else {
            Err(ParamsRefusal::Band)
        }
    }

    /// The bytes the kernel keeps a chosen preset as (the wire layout without its kind byte).
    pub fn to_saved(&self) -> [u8; PARAMS_LEN] {
        let mut b = [0u8; PARAMS_LEN];
        let _ = self.encode(&mut b, 0);
        b
    }

    /// A saved preset, as long as it is still one the band plan allows: damaged bytes, a wrong length or a preset from a plan
    /// that has since narrowed are `None`, and the mesh default is used.
    pub fn from_saved(b: &[u8]) -> Option<RadioParams> {
        let p = RadioParams::decode(b.try_into().ok()?);
        p.check().ok()?;
        Some(p)
    }

    fn encode(&self, out: &mut [u8], at: usize) -> Option<usize> {
        let n = put(out, at, &self.freq_khz.to_le_bytes())?;
        let n = put(out, n, &self.bw_hz.to_le_bytes())?;
        put(out, n, &[self.sf, self.cr, self.tx_dbm.to_le_bytes()[0]])
    }

    fn decode(b: &[u8; PARAMS_LEN]) -> RadioParams {
        RadioParams {
            freq_khz: u32le(b),
            bw_hz: u32le(&b[4..]),
            sf: b[8],
            cr: b[9],
            tx_dbm: i8::from_le_bytes([b[10]]),
        }
    }
}

/// A band the device may transmit in: the channel (centre plus and minus half the bandwidth) must lie inside it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Band {
    pub low_hz: u32,
    pub high_hz: u32,
}

/// The band plan: the one sub-band the airtime meter's cap is defined for (`airtime::REGION_CAP_PM`, 10 %: 869.4 to 869.65 MHz).
/// Every European MeshCore preset sits inside it. A band is added here together with its own cap and the meter that
/// applies it, not before: the meter has one cap.
pub const BANDS: [Band; 1] = [Band { low_hz: 869_400_000, high_hz: 869_650_000 }];
/// Bandwidths allowed: those that fit the sub-band.
pub const ALLOWED_BW: [u32; 3] = [62_500, 125_000, 250_000];
pub const SF_MIN: u8 = 7;
pub const SF_MAX: u8 = 12;
/// The SX1262's high power PA reaches 22 dBm; 2 is the lowest the badge uses.
pub const TX_DBM_MIN: i8 = 2;
pub const TX_DBM_MAX: i8 = 22;

/// Why the device kept the old parameters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum ParamsRefusal {
    /// The channel is not inside a band of the plan.
    Band = 1,
    /// A bandwidth, spreading factor, coding rate or power outside the allowed set.
    Range = 2,
    /// A frame is queued or on air: ask again when it is out.
    Busy = 3,
}

impl ParamsRefusal {
    pub const fn from_u8(n: u8) -> Option<ParamsRefusal> {
        match n {
            1 => Some(ParamsRefusal::Band),
            2 => Some(ParamsRefusal::Range),
            3 => Some(ParamsRefusal::Busy),
            _ => None,
        }
    }
}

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
    Tx {
        seq: u16,
        class: Class,
        prio: Prio,
        frame: &'a [u8],
    },
    AirtimeReq,
    Radio {
        mode: RadioMode,
    },
    /// Use these radio parameters (#936); the answer is `Event::Params`.
    Params(RadioParams),
}

/// What the device sends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event<'a> {
    TxAck {
        seq: u16,
        status: Result<(), TxRefusal>,
    },
    TxDone {
        seq: u16,
        airtime_us: u32,
    },
    Rx {
        rssi_dbm: i16,
        snr_q4: i8,
        frame: &'a [u8],
    },
    Airtime(AirtimeStatus),
    /// The parameters in force, and whether the last PARAMS took (`Ok`) or why not.
    Params {
        status: Result<(), ParamsRefusal>,
        params: RadioParams,
    },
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
            Request::Params(p) => {
                let n = put(out, 0, &[L_PARAMS])?;
                p.encode(out, n)
            }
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
            L_PARAMS => {
                let b: &[u8; PARAMS_LEN] = rest.try_into().map_err(|_| Bad::Length)?;
                Ok(Request::Params(RadioParams::decode(b)))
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
            Event::Params { status, params } => {
                let n = put(out, 0, &[L_PARAMS_STATUS, status.err().map_or(0, |r| r as u8)])?;
                params.encode(out, n)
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
            L_PARAMS_STATUS => {
                let [st, p @ ..] = rest else { return Err(Bad::Length) };
                let p: &[u8; PARAMS_LEN] = p.try_into().map_err(|_| Bad::Length)?;
                let status = match *st {
                    0 => Ok(()),
                    n => Err(ParamsRefusal::from_u8(n).ok_or(Bad::Value)?),
                };
                Ok(Event::Params { status, params: RadioParams::decode(p) })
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
    fn radio_parameters_round_trip_with_the_documented_layout() {
        let p = RadioParams { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 8, tx_dbm: -3 };
        let b = enc_req(&Request::Params(p));
        // kind 4, 869525 = 0x000D_4495, 250000 = 0x0003_D090, sf, cr, power as a signed byte
        assert_eq!(b, [4, 0x95, 0x44, 0x0D, 0, 0x90, 0xD0, 0x03, 0, 11, 8, 0xFD]);
        assert_eq!(Request::decode(&b), Ok(Request::Params(p)));
        let e = Event::Params { status: Err(ParamsRefusal::Busy), params: RadioParams::DEFAULT };
        let b = enc_ev(&e);
        assert_eq!((b[0], b[1], b.len()), (0x85, 3, 2 + PARAMS_LEN));
        assert_eq!(Event::decode(&b), Ok(e));
        let ok = Event::Params { status: Ok(()), params: p };
        assert_eq!(Event::decode(&enc_ev(&ok)), Ok(ok));
        // the layout a body must have, exactly
        assert_eq!(Request::decode(&[4, 1, 2, 3]), Err(Bad::Length));
        assert_eq!(Request::decode(&[4; 13]), Err(Bad::Length), "trailing bytes");
        assert_eq!(Event::decode(&[0x85, 0, 1]), Err(Bad::Length));
        assert_eq!(Event::decode(&[0x85, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), Err(Bad::Value), "an unknown refusal");
    }

    #[test]
    fn a_saved_preset_comes_back_only_while_it_is_valid() {
        let p = RadioParams { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 5, tx_dbm: 14 };
        assert_eq!(RadioParams::from_saved(&p.to_saved()), Some(p));
        assert_eq!(RadioParams::from_saved(&p.to_saved()[..10]), None, "a short value");
        assert_eq!(RadioParams::from_saved(&[0; 12]), None, "a long one");
        assert_eq!(RadioParams::from_saved(&[0xFF; PARAMS_LEN]), None, "garbage");
        let out = RadioParams { freq_khz: 910_525, ..p };
        assert_eq!(RadioParams::from_saved(&out.to_saved()), None, "outside the plan today");
        assert_eq!(RadioParams::from_saved(&RadioParams::DEFAULT.to_saved()), Some(RadioParams::DEFAULT));
    }

    #[test]
    fn the_default_is_the_mesh_and_every_european_preset_is_inside_the_band_plan() {
        assert_eq!(RadioParams::DEFAULT.check(), Ok(()));
        assert_eq!(RadioParams::DEFAULT.airtime().sf, crate::airtime::MESH_PARAMS.sf);
        assert_eq!(RadioParams::DEFAULT.airtime().bw_hz, crate::airtime::MESH_PARAMS.bw_hz);
        assert_eq!(RadioParams::DEFAULT.airtime().cr, crate::airtime::MESH_PARAMS.cr);
        // MeshCore's suggested settings for the Netherlands, EU/UK, the Czech Republic, Switzerland and the old EU/UK entry
        for (f, bw, sf, cr) in
            [(869_618, 62_500, 7, 5), (869_618, 62_500, 8, 8), (869_432, 62_500, 7, 5), (869_525, 250_000, 11, 5)]
        {
            let p = RadioParams { freq_khz: f, bw_hz: bw, sf, cr, tx_dbm: 22 };
            assert_eq!(p.check(), Ok(()), "{p:?}");
        }
    }

    #[test]
    fn what_is_outside_the_plan_or_the_allowed_sets_is_refused_by_kind() {
        let d = RadioParams::DEFAULT;
        // another band: the USA, 868.1 (a 1 % sub-band), the edge of the sub-band with the channel over it
        for f in [910_525, 868_100, 869_300, 869_700, 0, u32::MAX] {
            assert_eq!(RadioParams { freq_khz: f, ..d }.check(), Err(ParamsRefusal::Band), "{f}");
        }
        // the channel's own width counts: 869.65 as a centre is out, and so is a wide channel at the edge
        assert_eq!(RadioParams { freq_khz: 869_650, ..d }.check(), Err(ParamsRefusal::Band));
        assert_eq!(RadioParams { freq_khz: 869_618, bw_hz: 125_000, ..d }.check(), Err(ParamsRefusal::Band));
        assert_eq!(RadioParams { freq_khz: 869_525, bw_hz: 250_000, ..d }.check(), Ok(()), "exactly the sub-band");
        for bad in [
            RadioParams { bw_hz: 500_000, ..d },
            RadioParams { bw_hz: 0, ..d },
            RadioParams { sf: 6, ..d },
            RadioParams { sf: 13, ..d },
            RadioParams { cr: 4, ..d },
            RadioParams { cr: 9, ..d },
            RadioParams { tx_dbm: 23, ..d },
            RadioParams { tx_dbm: 1, ..d },
        ] {
            assert_eq!(bad.check(), Err(ParamsRefusal::Range), "{bad:?}");
        }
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
                        [1, 2, 4, 0x81, 0x82, 0x83, 0x84, 0x85][(seed >> 16) as usize % 8]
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
                        [1, 0x81, 0x83, 4, 0x85][(seed >> 16) as usize % 5]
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
