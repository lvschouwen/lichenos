//! The radio service's logic (#637, `svc::lora`): what the kernel's lora service keeps between the apps and the C6's link
//! channel 3. Pure state; the link driver feeds it what the C6 says (`on_rx`, `on_ack`, `on_done`, `on_status`) and takes
//! the frames to send (`next_tx`), and the router calls `handle` for each request. It never decides whether a frame may go
//! on air: that is the C6's airtime policy (`lichen_link::airtime`), enforced against this very process if it were hostile.
//!
//! - **Apps send class 0 only**, and only with `cap::LORA` (checked here from the kernel-attested caps; inside the SD ceiling, granted with the user's approval at install, and distinct from the raw `cap::RADIO_TX`). Bulk is the update service's.
//! - **Frames arrive in parts** (a message holds 240 bytes, a frame 255): one assembly per connection, a part out of order
//!   drops it, a dead connection's assembly is dropped (`release`).
//! - **Bounded everywhere:** a small transmit queue (`TXQ`; full is `EBUSY`), a receive ring of the last `RXQ` frames with the
//!   loss counted per reader, the last `STATUSES` frame results kept for `TX_STATUS`.
//! - **A radio that is not ready answers with its state**, never with a stale frame: off is `ENODEV`, a fault `EIO`, and
//!   losing the link empties the transmit queue and fails what was pending.
use lichen_abi::err;
use lichen_abi::manifest::permits;
use lichen_abi::svc::id;
use lichen_abi::svc::lora::{op, Info, Prio, RadioState, Refusal, Reply, Request, TxState, CHUNK, FRAME_MAX};

pub const RXQ: usize = 16;
pub const TXQ: usize = 4;
pub const STATUSES: usize = 16;
/// Connections that may be assembling a frame at once.
pub const ASSEMBLERS: usize = 4;

#[derive(Clone, Copy)]
struct Frame {
    seq: u32,
    rssi_dbm: i16,
    snr_q4: i8,
    len: u8,
    data: [u8; FRAME_MAX],
}

const NO_FRAME: Frame = Frame { seq: 0, rssi_dbm: 0, snr_q4: 0, len: 0, data: [0; FRAME_MAX] };

#[derive(Clone, Copy)]
struct Assembly {
    pid: u32,
    prio: Prio,
    total: u8,
    got: u8,
    data: [u8; FRAME_MAX],
}

/// A frame for the C6.
#[derive(Clone, Copy)]
pub struct TxOut {
    /// The id the C6 echoes in TX_ACK and TX_DONE (the link's `seq`).
    pub id: u16,
    pub prio: Prio,
    len: u8,
    data: [u8; FRAME_MAX],
}

impl TxOut {
    pub fn frame(&self) -> &[u8] {
        self.data.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

#[derive(Clone, Copy)]
struct Status {
    id: u16,
    state: TxState,
}

pub struct LoraSvc {
    info: Info,
    rx: [Frame; RXQ],
    rx_count: usize,
    rx_head: usize,
    rx_seq: u32,
    asm: [Option<Assembly>; ASSEMBLERS],
    tx: [Option<TxOut>; TXQ],
    next_id: u16,
    statuses: [Option<Status>; STATUSES],
    status_next: usize,
    link_up: bool,
}

impl Default for LoraSvc {
    fn default() -> Self {
        LoraSvc::new()
    }
}

const OFF: Info = Info { state: RadioState::Off, region_cap_pm: 0, window_s: 0, used_ms: 0, left_ms: 0 };

impl LoraSvc {
    pub const fn new() -> Self {
        LoraSvc {
            info: OFF,
            rx: [NO_FRAME; RXQ],
            rx_count: 0,
            rx_head: 0,
            rx_seq: 0,
            asm: [None; ASSEMBLERS],
            tx: [None; TXQ],
            next_id: 1,
            statuses: [None; STATUSES],
            status_next: 0,
            link_up: false,
        }
    }

    // ---- the link side ----

    /// The link to the C6 came up or went down. Down: the radio is not available, queued frames are dropped and what was
    /// pending is marked refused `Off`.
    pub fn set_link(&mut self, up: bool) {
        self.link_up = up;
        if !up {
            self.info = OFF;
            for i in 0..TXQ {
                if let Some(t) = self.tx[i].take() {
                    self.record(t.id, TxState::Refused(Refusal::Off));
                }
            }
            for s in self.statuses.iter_mut().flatten() {
                if s.state == TxState::Pending {
                    s.state = TxState::Refused(Refusal::Off);
                }
            }
        }
    }

    /// AIRTIME_STATUS from the C6 (mesh class).
    pub fn on_status(&mut self, info: Info) {
        self.info = info;
    }

    /// A frame the C6 heard. The oldest is dropped when the ring is full.
    pub fn on_rx(&mut self, rssi_dbm: i16, snr_q4: i8, frame: &[u8]) -> bool {
        if frame.is_empty() || frame.len() > FRAME_MAX {
            return false;
        }
        self.rx_seq = self.rx_seq.wrapping_add(1);
        let mut f = Frame { seq: self.rx_seq, rssi_dbm, snr_q4, len: frame.len() as u8, data: [0; FRAME_MAX] };
        f.data[..frame.len()].copy_from_slice(frame);
        if self.rx_count == RXQ {
            self.rx_head = (self.rx_head + 1) % RXQ;
            self.rx_count -= 1;
        }
        self.rx[(self.rx_head + self.rx_count) % RXQ] = f;
        self.rx_count += 1;
        true
    }

    /// The next frame for the C6, if any (it stays queued until `took_tx`; one is in flight to the C6 at a time is the
    /// driver's choice).
    pub fn peek_tx(&self) -> Option<&TxOut> {
        self.tx.iter().flatten().min_by_key(|t| (t.prio as u8, t.id))
    }

    /// The driver sent the frame `id` over the link: it leaves the queue (the C6 now owns it).
    pub fn took_tx(&mut self, id: u16) {
        for slot in self.tx.iter_mut().filter(|s| s.is_some_and(|t| t.id == id)) {
            *slot = None;
        }
    }

    /// TX_ACK from the C6.
    pub fn on_ack(&mut self, id: u16, status: Result<(), Refusal>) {
        if let Err(r) = status {
            self.record(id, TxState::Refused(r));
        }
    }

    /// TX_DONE from the C6.
    pub fn on_done(&mut self, id: u16, airtime_us: u32) {
        self.record(id, TxState::Sent { airtime_us });
    }

    fn record(&mut self, id: u16, state: TxState) {
        if let Some(s) = self.statuses.iter_mut().flatten().find(|s| s.id == id) {
            s.state = state;
            return;
        }
        self.statuses[self.status_next] = Some(Status { id, state });
        self.status_next = (self.status_next + 1) % STATUSES;
    }

    /// A connection ended: its half-assembled frame goes.
    pub fn release(&mut self, pid: u32) {
        for a in self.asm.iter_mut().filter(|a| a.is_some_and(|a| a.pid == pid)) {
            *a = None;
        }
    }

    // ---- the apps' side ----

    fn ready(&self) -> Result<(), isize> {
        match self.info.state {
            RadioState::Ready => Ok(()),
            RadioState::Off => Err(err::ENODEV),
            RadioState::Fault => Err(err::EIO),
        }
    }

    /// One request from connection `pid` with the kernel-attested `out_caps`. `Err` is the errno of the reply.
    pub fn handle<'a>(&'a mut self, pid: u32, out_caps: u32, req: &Request<'_>) -> Result<Reply<'a>, isize> {
        let o = match req {
            Request::Info => op::INFO,
            Request::Tx { .. } => op::TX,
            Request::Rx { .. } => op::RX,
            Request::TxStatus { .. } => op::TX_STATUS,
        };
        permits(out_caps, id::LORA, o, None)?;
        match *req {
            Request::Info => Ok(Reply::Info(self.info)),
            Request::Tx { prio, total, off, part } => self.tx_part(pid, prio, total, off, part),
            Request::Rx { after, off } => self.rx_frame(after, off),
            Request::TxStatus { id } => {
                let s = self.statuses.iter().flatten().find(|s| s.id == id).ok_or(err::ENOENT)?;
                Ok(Reply::TxStatus(s.state))
            }
        }
    }

    fn tx_part(&mut self, pid: u32, prio: Prio, total: u8, off: u8, part: &[u8]) -> Result<Reply<'static>, isize> {
        self.ready()?;
        let i = match self.asm.iter().position(|a| a.is_some_and(|a| a.pid == pid)) {
            Some(i) => i,
            None => self.asm.iter().position(Option::is_none).ok_or(err::EBUSY)?,
        };
        let mut a = match self.asm[i] {
            Some(a) if off != 0 => a,
            _ => Assembly { pid, prio, total, got: 0, data: [0; FRAME_MAX] },
        };
        // the part must continue exactly where the last one ended, in the same frame
        if a.total != total || a.prio != prio || a.got != off {
            self.asm[i] = None;
            return Err(err::EINVAL);
        }
        a.data[usize::from(off)..usize::from(off) + part.len()].copy_from_slice(part);
        a.got = off + part.len() as u8;
        if a.got < a.total {
            self.asm[i] = Some(a);
            return Ok(Reply::TxMore);
        }
        self.asm[i] = None;
        let slot = self.tx.iter().position(Option::is_none).ok_or(err::EBUSY)?;
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.tx[slot] = Some(TxOut { id, prio: a.prio, len: a.total, data: a.data });
        self.record(id, TxState::Pending);
        Ok(Reply::TxQueued { id })
    }

    fn rx_frame(&self, after: u32, off: u8) -> Result<Reply<'_>, isize> {
        // the first frame heard after `after`, by wrapping order
        let f = (0..self.rx_count)
            .map(|i| &self.rx[(self.rx_head + i) % RXQ])
            .find(|f| f.seq.wrapping_sub(after).wrapping_sub(1) < u32::MAX / 2)
            .ok_or(err::EAGAIN)?;
        let (len, off) = (usize::from(f.len), usize::from(off));
        if off >= len {
            return Err(err::EINVAL);
        }
        let end = len.min(off + CHUNK);
        let lost = f.seq.wrapping_sub(after).wrapping_sub(1);
        Ok(Reply::Frame {
            seq: f.seq,
            lost,
            rssi_dbm: f.rssi_dbm,
            snr_q4: f.snr_q4,
            total: f.len,
            off: off as u8,
            part: &f.data[off..end],
        })
    }
}

#[cfg(test)]
mod tests;
