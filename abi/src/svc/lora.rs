//! The radio service (#637, `id::LORA`): MeshCore frames to and from the LoRa radio, served by the kernel's lora service (cold code, no process of its own) over
//! the link's channel 3 (`lichen_link::lora`). Apps never touch the SX1262 or the C6: they hand the service a frame and a
//! priority, take the frames it heard, and read how much airtime is left.
//!
//! **The C6 decides.** This service is a courier: whether a frame may go on air (region cap, class, the radio being on,
//! airplane mode) is the C6's policy, enforced there against a hostile host. A frame the C6 refuses comes back as a
//! `TxStatus` with the reason; the service never retries by itself, and apps only ever send class 0 (ordinary mesh
//! traffic): the bulk class is for the update service.
//!
//! **Capabilities** (`manifest::op_needs`): `TX` needs `cap::LORA`, which an SD app may hold (inside `SD_CEILING`, granted
//! with the user's approval at install); the raw-radio `cap::RADIO_TX` is not involved. Receiving, `INFO` and `TX_STATUS`
//! need nothing. A refused op is `EPERM`.
//!
//! **Frames are at most 255 bytes and a message holds at most 240**, so a frame crosses in parts: `TX` carries the frame
//! `CHUNK` bytes at a time (offset and total on every part; the frame is complete when the parts cover the total in order,
//! then the service queues it and the last reply names it), `RX` returns one frame `CHUNK` bytes at a time (the caller asks
//! again with the next offset). One frame may be in assembly per connection; a part out of order drops it (`EINVAL`).
//!
//! **Receiving by sequence number.** Every heard frame gets a sequence number; `RX { after }` returns the first frame with a
//! higher one, and says how many were dropped before it when the queue overflowed. Several apps read the same frames each
//! with their own `after`. Nothing blocks: no frame is `EAGAIN`. Errors: `ENODEV` (no radio or it is off), `EAGAIN`,
//! `EINVAL`, `EPERM`, `EBUSY` (the transmit queue is full).
//!
//! **Radio parameters (#936).** `SET_PARAMS` (needs `cap::LORA_CONFIG`, its own capability: the preset is for every app and the next boot) asks the C6 for
//! another preset (carrier, bandwidth, spreading factor, coding rate, power); the C6 checks it against the band plan and the
//! allowed sets and refuses while a frame is queued or on air. The call only queues the request (`ParamsQueued`); the C6's
//! answer is read with `GET_PARAMS` (`pending` while it is out, then `last`). `SET_PARAMS` is `ENODEV` without the link,
//! `EAGAIN` until the C6 has said it knows parameters (a device that predates them never does: `GET_PARAMS` keeps saying
//! `known: false`) and `EBUSY` while an earlier request is out. The kernel saves a preset the C6 took and asks for it again at every boot.
//!
//! **The radio listens while somebody holds the service:** from a connection's first request until it closes (airplane mode
//! wins). `TX` right after the first request may answer `EAGAIN` while the radio is being turned on: ask again.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// A MeshCore frame on air.
pub const FRAME_MAX: usize = 255;
/// Frame bytes in one part.
pub const CHUNK: usize = 200;

pub mod op {
    pub const INFO: u16 = 1;
    pub const TX: u16 = 2;
    pub const RX: u16 = 3;
    pub const TX_STATUS: u16 = 4;
    /// Ask for other radio parameters (#936); append-only, an older kernel answers it as an unknown op.
    pub const SET_PARAMS: u16 = 5;
    /// The parameters in force and how the last request ended (#936).
    pub const GET_PARAMS: u16 = 6;
    pub const LAST: u16 = 6;
}

wire_enum! {
    /// Queue order on the C6, smaller first.
    pub enum Prio {
        Message = 1,
        Path = 2,
        Advert = 3,
    }
}

wire_enum! {
    /// Where the radio stands.
    pub enum RadioState {
        /// Off: airplane mode, switched off or not started.
        Off = 0,
        Ready = 1,
        Fault = 2,
    }
}

wire_enum! {
    /// Why the C6 did not send a frame (`lichen_link::lora::TxRefusal`).
    pub enum Refusal {
        Policy = 1,
        Airtime = 2,
        Busy = 3,
        Off = 4,
        TooLong = 5,
        /// Accepted, then not sent: the radio failed or the transmission was cut off.
        Failed = 6,
    }
}

wire_enum! {
    /// Why the C6 (or the kernel before it) kept the old parameters (`lichen_link::lora::ParamsRefusal`, plus the kernel's own).
    pub enum ParamsRefusal {
        /// The channel is not inside a band of the plan.
        Band = 1,
        /// A bandwidth, spreading factor, coding rate or power outside the allowed set.
        Range = 2,
        /// A frame is queued or on air: ask again.
        Busy = 3,
        /// The link to the C6 went down before it answered.
        Lost = 4,
    }
}

/// One radio configuration: the carrier in kHz, the bandwidth in Hz, the spreading factor, the coding rate as its denominator
/// (5 is 4/5 ... 8 is 4/8) and the power in dBm. Wire: freq_khz u32, bw_hz u32, sf u8, cr u8, tx_dbm i8.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Params {
    pub freq_khz: u32,
    pub bw_hz: u32,
    pub sf: u8,
    pub cr: u8,
    pub tx_dbm: i8,
}

impl Params {
    fn put(&self, w: &mut Writer) -> WireResult<()> {
        w.u32(self.freq_khz)?;
        w.u32(self.bw_hz)?;
        w.u8(self.sf)?;
        w.u8(self.cr)?;
        w.i8(self.tx_dbm)
    }
    fn get(r: &mut Reader) -> WireResult<Self> {
        Ok(Params { freq_khz: r.u32()?, bw_hz: r.u32()?, sf: r.u8()?, cr: r.u8()?, tx_dbm: r.i8()? })
    }
}

/// How the last `SET_PARAMS` ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamsLast {
    /// Nothing was asked since the kernel started.
    None,
    /// The C6 took them: they are in force.
    Taken,
    Refused(ParamsRefusal),
}

/// `GET_PARAMS`' answer. Wire: known bool, pending bool, last u8 (0 none, 1 taken, 2 + refusal), the parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParamsInfo {
    /// The C6 reported its parameters in this session, so it knows `SET_PARAMS`; `params` is meaningful only then.
    pub known: bool,
    /// A request is out and not answered yet.
    pub pending: bool,
    pub last: ParamsLast,
    /// The parameters in force.
    pub params: Params,
}

/// Airtime of the ordinary mesh class in the current window, as the C6 reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub state: RadioState,
    /// The region's duty cycle cap, permille (100 = 10 %).
    pub region_cap_pm: u16,
    pub window_s: u16,
    pub used_ms: u32,
    pub left_ms: u32,
}

/// What became of a queued frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxState {
    /// Handed to the C6, no answer yet.
    Pending,
    /// On air; `airtime_us` is what the meter charged.
    Sent {
        airtime_us: u32,
    },
    Refused(Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Info,
    /// Part of a frame to send: `total` bytes in all, this part at offset `off`.
    Tx {
        prio: Prio,
        total: u8,
        off: u8,
        part: &'a [u8],
    },
    /// The first frame heard after `after`, from byte `off`.
    Rx {
        after: u32,
        off: u8,
    },
    TxStatus {
        id: u16,
    },
    SetParams(Params),
    GetParams,
}

fn part_ok(total: u8, off: u8, len: usize) -> WireResult<()> {
    let (total, off) = (usize::from(total), usize::from(off));
    if total == 0 || len == 0 || len > CHUNK || off + len > total {
        Err(WireError::BadValue)
    } else {
        Ok(())
    }
}

impl Request<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Info => op::INFO,
            Request::Tx { .. } => op::TX,
            Request::Rx { .. } => op::RX,
            Request::TxStatus { .. } => op::TX_STATUS,
            Request::SetParams(_) => op::SET_PARAMS,
            Request::GetParams => op::GET_PARAMS,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info => Ok(()),
            Request::Tx { prio, total, off, part } => {
                part_ok(total, off, part.len())?;
                prio.put(w)?;
                w.u8(total)?;
                w.u8(off)?;
                w.bytes(part, CHUNK)
            }
            Request::Rx { after, off } => {
                w.u32(after)?;
                w.u8(off)
            }
            Request::TxStatus { id } => w.u16(id),
            Request::SetParams(p) => p.put(w),
            Request::GetParams => Ok(()),
        }
    }
}

impl<'a> Request<'a> {
    fn get_body(o: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match o {
            op::INFO => Request::Info,
            op::TX => {
                let prio = Prio::get(r)?;
                let (total, off) = (r.u8()?, r.u8()?);
                let part = r.bytes(CHUNK)?;
                part_ok(total, off, part.len())?;
                Request::Tx { prio, total, off, part }
            }
            op::RX => Request::Rx { after: r.u32()?, off: r.u8()? },
            op::TX_STATUS => Request::TxStatus { id: r.u16()? },
            op::SET_PARAMS => Request::SetParams(Params::get(r)?),
            op::GET_PARAMS => Request::GetParams,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::LORA, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Info(Info),
    /// A part was taken, more are expected.
    TxMore,
    /// The frame is complete and queued: its id for `TX_STATUS`.
    TxQueued {
        id: u16,
    },
    /// Part of a heard frame: the frame's sequence number, its signal, and `lost` (frames dropped before it).
    Frame {
        seq: u32,
        lost: u32,
        rssi_dbm: i16,
        snr_q4: i8,
        total: u8,
        off: u8,
        part: &'a [u8],
    },
    TxStatus(TxState),
    /// `SET_PARAMS` was queued for the C6; read the outcome with `GET_PARAMS`.
    ParamsQueued,
    Params(ParamsInfo),
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info(_) => op::INFO,
            Reply::TxMore | Reply::TxQueued { .. } => op::TX,
            Reply::Frame { .. } => op::RX,
            Reply::TxStatus(_) => op::TX_STATUS,
            Reply::ParamsQueued => op::SET_PARAMS,
            Reply::Params(_) => op::GET_PARAMS,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info(i) => {
                i.state.put(w)?;
                w.u16(i.region_cap_pm)?;
                w.u16(i.window_s)?;
                w.u32(i.used_ms)?;
                w.u32(i.left_ms)
            }
            Reply::TxMore => w.bool(false),
            Reply::TxQueued { id } => {
                w.bool(true)?;
                w.u16(id)
            }
            Reply::Frame { seq, lost, rssi_dbm, snr_q4, total, off, part } => {
                part_ok(total, off, part.len())?;
                w.u32(seq)?;
                w.u32(lost)?;
                w.u16(rssi_dbm as u16)?;
                w.i8(snr_q4)?;
                w.u8(total)?;
                w.u8(off)?;
                w.bytes(part, CHUNK)
            }
            Reply::TxStatus(s) => match s {
                TxState::Pending => w.u8(0),
                TxState::Sent { airtime_us } => {
                    w.u8(1)?;
                    w.u32(airtime_us)
                }
                TxState::Refused(r) => {
                    w.u8(2)?;
                    r.put(w)
                }
            },
            Reply::ParamsQueued => Ok(()),
            Reply::Params(i) => {
                w.bool(i.known)?;
                w.bool(i.pending)?;
                w.u8(match i.last {
                    ParamsLast::None => 0,
                    ParamsLast::Taken => 1,
                    ParamsLast::Refused(r) => 2 + r as u8,
                })?;
                i.params.put(w)
            }
        }
    }
}

impl<'a> Reply<'a> {
    fn get_body(o: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match o {
            op::INFO => Reply::Info(Info {
                state: RadioState::get(r)?,
                region_cap_pm: r.u16()?,
                window_s: r.u16()?,
                used_ms: r.u32()?,
                left_ms: r.u32()?,
            }),
            op::TX => {
                if r.bool()? {
                    Reply::TxQueued { id: r.u16()? }
                } else {
                    Reply::TxMore
                }
            }
            op::RX => {
                let seq = r.u32()?;
                let lost = r.u32()?;
                let rssi_dbm = r.u16()? as i16;
                let snr_q4 = r.i8()?;
                let (total, off) = (r.u8()?, r.u8()?);
                let part = r.bytes(CHUNK)?;
                part_ok(total, off, part.len())?;
                Reply::Frame { seq, lost, rssi_dbm, snr_q4, total, off, part }
            }
            op::TX_STATUS => Reply::TxStatus(match r.u8()? {
                0 => TxState::Pending,
                1 => TxState::Sent { airtime_us: r.u32()? },
                2 => TxState::Refused(Refusal::get(r)?),
                _ => return Err(WireError::BadValue),
            }),
            op::SET_PARAMS => Reply::ParamsQueued,
            op::GET_PARAMS => {
                let (known, pending) = (r.bool()?, r.bool()?);
                let last = match r.u8()? {
                    0 => ParamsLast::None,
                    1 => ParamsLast::Taken,
                    n => ParamsLast::Refused(ParamsRefusal::from_u8(n - 2).ok_or(WireError::BadValue)?),
                };
                Reply::Params(ParamsInfo { known, pending, last, params: Params::get(r)? })
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::LORA, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    const FRAME: [u8; 5] = [1, 2, 3, 4, 5];

    #[test]
    fn fuzz_requests() {
        let long = [9u8; CHUNK];
        let ops = check_payload!(
            Request,
            &[
                Request::Info,
                Request::Tx { prio: Prio::Message, total: 5, off: 0, part: &FRAME },
                Request::Tx { prio: Prio::Advert, total: 255, off: 55, part: &long },
                Request::Tx { prio: Prio::Path, total: 255, off: 200, part: &long[..55] },
                Request::Rx { after: 0, off: 0 },
                Request::Rx { after: u32::MAX, off: 200 },
                Request::TxStatus { id: 7 },
                Request::SetParams(Params { freq_khz: 869_525, bw_hz: 250_000, sf: 11, cr: 5, tx_dbm: -2 }),
                Request::GetParams,
            ]
        );
        assert!((op::INFO..=op::LAST).all(|o| ops[o as usize]), "every op has a sample");
    }

    #[test]
    fn fuzz_replies() {
        let long = [7u8; CHUNK];
        let ops = check_payload!(
            Reply,
            &[
                Reply::Info(Info {
                    state: RadioState::Ready,
                    region_cap_pm: 100,
                    window_s: 3600,
                    used_ms: 12,
                    left_ms: 34
                }),
                Reply::Info(Info { state: RadioState::Off, region_cap_pm: 0, window_s: 0, used_ms: 0, left_ms: 0 }),
                Reply::TxMore,
                Reply::TxQueued { id: 0xABCD },
                Reply::Frame { seq: 1, lost: 0, rssi_dbm: -97, snr_q4: -12, total: 5, off: 0, part: &FRAME },
                Reply::Frame { seq: 9, lost: 4, rssi_dbm: -30, snr_q4: 40, total: 255, off: 55, part: &long },
                Reply::TxStatus(TxState::Pending),
                Reply::TxStatus(TxState::Sent { airtime_us: 211_456 }),
                Reply::TxStatus(TxState::Refused(Refusal::Airtime)),
                Reply::ParamsQueued,
                Reply::Params(ParamsInfo {
                    known: true,
                    pending: true,
                    last: ParamsLast::Refused(ParamsRefusal::Busy),
                    params: Params { freq_khz: 869_618, bw_hz: 62_500, sf: 7, cr: 5, tx_dbm: 22 },
                }),
                Reply::Params(ParamsInfo {
                    known: false,
                    pending: false,
                    last: ParamsLast::None,
                    params: Params::default()
                }),
                Reply::Params(ParamsInfo {
                    known: true,
                    pending: false,
                    last: ParamsLast::Taken,
                    params: Params::default()
                }),
            ]
        );
        assert!((op::INFO..=op::LAST).all(|o| ops[o as usize]));
    }

    #[test]
    fn a_part_must_lie_inside_the_frame_on_both_sides() {
        let mut buf = [0u8; 256];
        for (total, off, len) in [(0u8, 0u8, 1usize), (5, 0, 0), (5, 3, 3), (5, 5, 1), (255, 100, 201), (10, 0, 11)] {
            let part = [0u8; 201];
            let r = Request::Tx { prio: Prio::Message, total, off, part: &part[..len] };
            assert_eq!(r.put_body(&mut Writer::new(&mut buf)), Err(WireError::BadValue), "{total} {off} {len}");
        }
        // a part longer than CHUNK cannot even be written
        let big = [0u8; CHUNK + 1];
        assert!(Request::Tx { prio: Prio::Message, total: 255, off: 0, part: &big }
            .put_body(&mut Writer::new(&mut buf))
            .is_err());
    }

    #[test]
    fn only_transmitting_and_choosing_the_preset_need_a_capability() {
        use crate::manifest::{cap, op_needs, permits};
        assert_eq!(op_needs(id::LORA, op::SET_PARAMS), cap::LORA_CONFIG, "the preset has its own capability");
        assert_ne!(cap::LORA, cap::LORA_CONFIG);
        assert_eq!(
            permits(cap::LORA, id::LORA, op::SET_PARAMS, None),
            Err(crate::err::EPERM),
            "sending is not retuning"
        );
        assert_eq!(permits(cap::SD_CEILING, id::LORA, op::SET_PARAMS, None), Ok(()), "an SD app may hold it");
        assert_eq!(op_needs(id::LORA, op::GET_PARAMS), 0);
        for o in [op::INFO, op::RX, op::TX_STATUS, op::GET_PARAMS] {
            assert_eq!(op_needs(id::LORA, o), 0, "op {o}");
        }
        assert_eq!(op_needs(id::LORA, op::TX), cap::LORA);
        assert_eq!(permits(cap::SD_CEILING, id::LORA, op::TX, None), Ok(()), "an SD app may hold the lora cap");
        assert_eq!(permits(cap::NET | cap::SPAWN, id::LORA, op::TX, None), Err(crate::err::EPERM));
        assert_eq!(
            permits(cap::RADIO_TX, id::LORA, op::TX, None),
            Err(crate::err::EPERM),
            "the raw radio is not the lora cap"
        );
        assert_eq!(cap::SD_CEILING & cap::RADIO_TX, 0, "the raw radio stays outside the SD ceiling");
    }
}
