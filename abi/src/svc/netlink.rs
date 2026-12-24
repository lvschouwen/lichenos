//! The network frame link (#770, `id::NETLINK`): the kernel's side of the C6's Ethernet channel (link channel 7), served to
//! the net system process only. The kernel owns the P4 <-> C6 link and its queues; net-svc owns the IP stack. A frame is up
//! to 1514 bytes and a message at most 240, so frames cross in parts of at most `CHUNK` bytes.
//!
//! Receive is pull: `RX_READ` returns a part of the frame at the head of the kernel's queue (EAGAIN when it is empty),
//! `RX_POP` drops the head once net-svc has all of it. Send is push: `TX_PART` parts of one frame in order, the last part
//! (offset + length = total) queues the frame to the link (EAGAIN when the transmit queue is full: the frame is dropped, IP
//! retransmits). A link that is down answers ENETDOWN to sends and an empty receive. `STATUS` carries an epoch that changes at
//! every link up and down, so net-svc notices a C6 reset it did not see go by.
//!
//! This is the first increment's path (no shared memory, no PMP window, about 7 calls for a full frame); a shared-memory ring
//! with signal-then-pull replaces it when the rate matters (#626).
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{Reader, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// Frame bytes one message carries.
pub const CHUNK: usize = 200;
/// Largest and smallest frame (Ethernet, no FCS).
pub const FRAME_MAX: usize = 1514;
pub const FRAME_MIN: usize = 14;

/// Frames the kernel holds for net-svc, and frames of net-svc it holds for the C6 (#986). A sender may have a whole receive
/// window of every connection under way, and what finds a full queue is lost: the sender then stands still until its timer
/// runs out, a second and more. 28 full frames are the 12 KB windows of three busy connections with room for the network's
/// chatter, 14 what two connections send at once; what more there is waits with its socket, since net-svc counts the
/// room (`STATUS`). The two and the frame being put together fill the 64 KiB block the kernel's
/// allocator makes of them (powers of two); 32 and 16 would take one of 128 KiB.
pub const RX_FRAMES: usize = 28;
pub const TX_FRAMES: usize = 14;

pub mod op {
    pub const STATUS: u16 = 1;
    pub const RX_READ: u16 = 2;
    pub const RX_POP: u16 = 3;
    pub const TX_PART: u16 = 4;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Status,
    /// The part of the head frame starting at `offset`.
    RxRead {
        offset: u16,
    },
    RxPop,
    /// One part of a frame of `total` bytes starting at `offset`.
    TxPart {
        total: u16,
        offset: u16,
        data: &'a [u8],
    },
}

impl Request<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Request::Status => op::STATUS,
            Request::RxRead { .. } => op::RX_READ,
            Request::RxPop => op::RX_POP,
            Request::TxPart { .. } => op::TX_PART,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Status | Request::RxPop => Ok(()),
            Request::RxRead { offset } => w.u16(offset),
            Request::TxPart { total, offset, data } => {
                part_ok(total, offset, data.len())?;
                w.u16(total)?;
                w.u16(offset)?;
                w.bytes(data, CHUNK)
            }
        }
    }
}

/// The part lies inside a legal frame and is not empty.
fn part_ok(total: u16, offset: u16, len: usize) -> WireResult<()> {
    let (t, o) = (usize::from(total), usize::from(offset));
    if (FRAME_MIN..=FRAME_MAX).contains(&t) && (1..=CHUNK).contains(&len) && o + len <= t {
        Ok(())
    } else {
        Err(WireError::BadValue)
    }
}

impl<'a> Request<'a> {
    fn get_body(o: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match o {
            op::STATUS => Request::Status,
            op::RX_READ => Request::RxRead { offset: r.u16()? },
            op::RX_POP => Request::RxPop,
            op::TX_PART => {
                let (total, offset) = (r.u16()?, r.u16()?);
                let data = r.bytes(CHUNK)?;
                part_ok(total, offset, data.len())?;
                Request::TxPart { total, offset, data }
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::NETLINK, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    /// `mac`: the station's address (all zero until the C6 has reported one); net-svc builds its interface from it.
    Status {
        link_up: bool,
        epoch: u16,
        mac: [u8; 6],
        rx_queued: u8,
        tx_queued: u8,
        rx_dropped: u32,
        tx_dropped: u32,
    },
    /// A part of the head frame: its `total` length and the bytes from `offset`.
    Rx {
        total: u16,
        offset: u16,
        data: &'a [u8],
    },
    Popped,
    /// `complete`: the frame was queued to the link.
    TxPart {
        complete: bool,
    },
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Status { .. } => op::STATUS,
            Reply::Rx { .. } => op::RX_READ,
            Reply::Popped => op::RX_POP,
            Reply::TxPart { .. } => op::TX_PART,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Status { link_up, epoch, mac, rx_queued, tx_queued, rx_dropped, tx_dropped } => {
                w.u8(u8::from(link_up))?;
                w.u16(epoch)?;
                w.raw(&mac)?;
                w.u8(rx_queued)?;
                w.u8(tx_queued)?;
                w.u32(rx_dropped)?;
                w.u32(tx_dropped)
            }
            Reply::Rx { total, offset, data } => {
                part_ok(total, offset, data.len())?;
                w.u16(total)?;
                w.u16(offset)?;
                w.bytes(data, CHUNK)
            }
            Reply::Popped => Ok(()),
            Reply::TxPart { complete } => w.u8(u8::from(complete)),
        }
    }
}

impl<'a> Reply<'a> {
    fn get_body(o: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match o {
            op::STATUS => Reply::Status {
                link_up: r.bool()?,
                epoch: r.u16()?,
                mac: <[u8; 6]>::try_from(r.raw(6)?).map_err(|_| WireError::Short)?,
                rx_queued: r.u8()?,
                tx_queued: r.u8()?,
                rx_dropped: r.u32()?,
                tx_dropped: r.u32()?,
            },
            op::RX_READ => {
                let (total, offset) = (r.u16()?, r.u16()?);
                let data = r.bytes(CHUNK)?;
                part_ok(total, offset, data.len())?;
                Reply::Rx { total, offset, data }
            }
            op::RX_POP => Reply::Popped,
            op::TX_PART => Reply::TxPart { complete: r.bool()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::NETLINK, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Status,
                Request::RxRead { offset: 1400 },
                Request::RxPop,
                Request::TxPart { total: 60, offset: 0, data: &[7; 60] },
                Request::TxPart { total: 1514, offset: 1400, data: &[1; 114] },
            ]
        );
        assert!((op::STATUS..=op::TX_PART).all(|o| ops[o as usize]));
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(
            Reply,
            &[
                Reply::Status {
                    link_up: true,
                    epoch: 9,
                    mac: [2, 0, 0, 0, 0, 5],
                    rx_queued: 3,
                    tx_queued: 0,
                    rx_dropped: 1,
                    tx_dropped: 2
                },
                Reply::Rx { total: 300, offset: 200, data: &[3; 100] },
                Reply::Popped,
                Reply::TxPart { complete: true },
                Reply::TxPart { complete: false },
            ]
        );
        assert!((op::STATUS..=op::TX_PART).all(|o| ops[o as usize]));
    }

    #[test]
    fn a_part_must_lie_inside_a_legal_frame() {
        let mut b = [0u8; 256];
        for (total, offset, len) in [(13, 0, 13), (1515, 0, 10), (60, 50, 20), (60, 0, 0), (1514, 0, CHUNK + 1)] {
            let data = [0u8; CHUNK + 1];
            let r = Request::TxPart { total, offset, data: &data[..len] };
            assert_eq!(r.put_body(&mut Writer::new(&mut b)), Err(WireError::BadValue), "{total} {offset} {len}");
        }
    }
}
