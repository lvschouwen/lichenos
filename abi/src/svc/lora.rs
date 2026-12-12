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
    pub const LAST: u16 = 4;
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
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info(_) => op::INFO,
            Reply::TxMore | Reply::TxQueued { .. } => op::TX,
            Reply::Frame { .. } => op::RX,
            Reply::TxStatus(_) => op::TX_STATUS,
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
    fn only_transmitting_needs_a_capability() {
        use crate::manifest::{cap, op_needs, permits};
        for o in [op::INFO, op::RX, op::TX_STATUS] {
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
