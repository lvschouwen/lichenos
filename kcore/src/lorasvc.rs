//! The radio service's logic (#637, `svc::lora`): what the kernel's lora service keeps between the apps and the C6's link
//! channel 3. Pure state; the link driver feeds it what the C6 says (`on_rx`, `on_ack`, `on_done`, `on_status`) and takes
//! the frames to send (`next_tx`), and the router calls `handle` for each request. It never decides whether a frame may go
//! on air: that is the C6's airtime policy (`lichen_link::airtime`), enforced against this very process if it were hostile.
//!
//! - **Apps send class 0 only**, and only with `cap::LORA` (checked here from the kernel-attested caps; inside the SD ceiling, granted with the user's approval at install, and distinct from the raw `cap::RADIO_TX`). Bulk is the update service's.
//! - **Frames arrive in parts** (a message holds 240 bytes, a frame 255): one assembly per connection, a part out of order
//!   drops it, a dead connection's assembly is dropped (`release`).
//! - **An all-zero service is a fresh one** (a kcore test pins it): the kernel keeps it in a zeroed PSRAM block, so no field
//!   has a zero that is not valid (slots carry a `used` flag, enums are stored as their wire byte).
//! - **Bounded everywhere:** a small transmit queue (`TXQ`; full is `EBUSY`), a receive ring of the last `RXQ` frames with the
//!   loss counted per reader, the last `STATUSES` frame results kept for `TX_STATUS`.
//! - **A radio that is not ready answers with its state**, never with a stale frame: off is `ENODEV`, a fault `EIO`, and
//!   losing the link empties the transmit queue and fails what was pending.
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_abi::err;
use lichen_abi::manifest::permits;
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::id;
use lichen_abi::svc::lora::{op, Info, Prio, RadioState, Refusal, Reply, Request, TxState, CHUNK, FRAME_MAX};
use lichen_abi::wire::{WireEnum, WireError};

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

const NO_ASM: Assembly = Assembly { used: false, pid: 0, prio: 0, total: 0, got: 0, data: [0; FRAME_MAX] };
const NO_FRAME: Frame = Frame { seq: 0, rssi_dbm: 0, snr_q4: 0, len: 0, data: [0; FRAME_MAX] };

#[derive(Clone, Copy)]
struct Assembly {
    used: bool,
    pid: u32,
    /// `Prio` as its wire byte.
    prio: u8,
    total: u8,
    got: u8,
    data: [u8; FRAME_MAX],
}

/// A frame for the C6.
#[derive(Clone, Copy)]
pub struct TxOut {
    used: bool,
    /// The id the C6 echoes in TX_ACK and TX_DONE (the link's `seq`).
    pub id: u16,
    prio: u8,
    len: u8,
    data: [u8; FRAME_MAX],
}

const NO_TX: TxOut = TxOut { used: false, id: 0, prio: 0, len: 0, data: [0; FRAME_MAX] };

impl TxOut {
    pub fn prio(&self) -> Prio {
        Prio::from_u8(self.prio).unwrap_or(Prio::Advert)
    }

    pub fn frame(&self) -> &[u8] {
        self.data.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

#[derive(Clone, Copy)]
struct Status {
    used: bool,
    id: u16,
    /// 0 pending, 1 sent (`airtime_us`), 2 refused (`refusal`).
    kind: u8,
    airtime_us: u32,
    refusal: u8,
}

const NO_STATUS: Status = Status { used: false, id: 0, kind: 0, airtime_us: 0, refusal: 0 };

impl Status {
    fn new(id: u16, state: TxState) -> Status {
        let (kind, airtime_us, refusal) = match state {
            TxState::Pending => (0, 0, 0),
            TxState::Sent { airtime_us } => (1, airtime_us, 0),
            TxState::Refused(r) => (2, 0, r as u8),
        };
        Status { used: true, id, kind, airtime_us, refusal }
    }
    fn state(&self) -> TxState {
        match self.kind {
            1 => TxState::Sent { airtime_us: self.airtime_us },
            2 => TxState::Refused(Refusal::from_u8(self.refusal).unwrap_or(Refusal::Policy)),
            _ => TxState::Pending,
        }
    }
}

pub struct LoraSvc {
    info: Info,
    rx: [Frame; RXQ],
    rx_count: usize,
    rx_head: usize,
    rx_seq: u32,
    asm: [Assembly; ASSEMBLERS],
    tx: [TxOut; TXQ],
    next_id: u16,
    statuses: [Status; STATUSES],
    status_next: usize,
    link_up: bool,
    /// The connections that hold the service (bit = connection slot, `ipc::CONN_MAX` of them, at most 32: see its assert): the radio receives only
    /// while there is one.
    holders: u32,
    airplane: bool,
    /// Receive was just wanted and the C6 has not reported since: a TX is `EAGAIN`, not `ENODEV`.
    awaiting: bool,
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
            asm: [NO_ASM; ASSEMBLERS],
            tx: [NO_TX; TXQ],
            next_id: 1,
            statuses: [NO_STATUS; STATUSES],
            status_next: 0,
            link_up: false,
            holders: 0,
            airplane: false,
            awaiting: false,
        }
    }

    // ---- the radio mode ----

    /// Whether the radio should receive (`Radio { mode: Rx }`): somebody holds the service and airplane mode is off.
    /// There is no transmit mode: a frame is its own request.
    pub fn wants_rx(&self) -> bool {
        self.holders != 0 && !self.airplane
    }

    /// Airplane mode. Nothing calls this yet: `radio.airplane` has no writer and no consumer in the kernel.
    pub fn set_airplane(&mut self, on: bool) {
        self.change_holding(|s| s.airplane = on);
    }

    /// A connection made a request: it holds the service until it closes.
    fn hold(&mut self, conn: u8) {
        self.change_holding(|s| s.holders |= 1u32.checked_shl(u32::from(conn)).unwrap_or(0));
    }

    fn drop_hold(&mut self, conn: u8) {
        self.change_holding(|s| s.holders &= !1u32.checked_shl(u32::from(conn)).unwrap_or(0));
    }

    fn change_holding(&mut self, f: impl FnOnce(&mut Self)) {
        let was = self.wants_rx();
        f(self);
        match (was, self.wants_rx()) {
            (false, true) => self.awaiting = true,
            // nothing is sent with the radio off: what had not left fails now
            (true, false) => {
                self.awaiting = false;
                self.fail_pending();
            }
            _ => {}
        }
    }

    // ---- the link side ----

    /// The link to the C6 came up or went down. Down: the radio is not available, queued frames are dropped and what was
    /// pending is marked refused `Off`.
    pub fn set_link(&mut self, up: bool) {
        if up && !self.link_up {
            // the C6 starts `Off` in every session: the kernel says again what is wanted
            self.awaiting = self.wants_rx();
        }
        self.link_up = up;
        if !up {
            self.info = OFF;
            self.awaiting = false;
            self.fail_pending();
        }
    }

    /// Everything queued or pending is refused `Off`: the radio is not available, and the C6 has no body that says a frame it
    /// dropped was dropped.
    fn fail_pending(&mut self) {
        {
            for i in 0..TXQ {
                if self.tx[i].used {
                    let id = self.tx[i].id;
                    self.tx[i] = NO_TX;
                    self.record(id, TxState::Refused(Refusal::Off));
                }
            }
            for s in self.statuses.iter_mut().filter(|s| s.used && s.state() == TxState::Pending) {
                *s = Status::new(s.id, TxState::Refused(Refusal::Off));
            }
        }
    }

    /// AIRTIME_STATUS from the C6 (mesh class).
    /// A radio that is not `Ready` (switched off, airplane mode, a fault) drops what it had accepted without saying which frames:
    /// what was queued here or pending is refused `Off`, so no status stays pending for ever.
    pub fn on_status(&mut self, info: Info) {
        self.info = info;
        if info.state != RadioState::Off || !self.wants_rx() {
            self.awaiting = false;
        }
        if info.state != RadioState::Ready {
            self.fail_pending();
        }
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
        self.tx.iter().filter(|t| t.used).min_by_key(|t| (t.prio, t.id))
    }

    /// The driver sent the frame `id` over the link: it leaves the queue (the C6 now owns it).
    pub fn took_tx(&mut self, id: u16) {
        for slot in self.tx.iter_mut().filter(|t| t.used && t.id == id) {
            *slot = NO_TX;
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
        if let Some(s) = self.statuses.iter_mut().find(|s| s.used && s.id == id) {
            *s = Status::new(id, state);
            return;
        }
        self.statuses[self.status_next] = Status::new(id, state);
        self.status_next = (self.status_next + 1) % STATUSES;
    }

    /// A connection ended: its half-assembled frame goes.
    pub fn release(&mut self, pid: u32) {
        for a in self.asm.iter_mut().filter(|a| a.used && a.pid == pid) {
            *a = NO_ASM;
        }
    }

    // ---- the apps' side ----

    fn ready(&self) -> Result<(), isize> {
        match self.info.state {
            RadioState::Ready => Ok(()),
            RadioState::Off if self.awaiting => Err(err::EAGAIN),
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
                let s = self.statuses.iter().find(|s| s.used && s.id == id).ok_or(err::ENOENT)?;
                Ok(Reply::TxStatus(s.state()))
            }
        }
    }

    fn tx_part(&mut self, pid: u32, prio: Prio, total: u8, off: u8, part: &[u8]) -> Result<Reply<'static>, isize> {
        self.ready()?;
        let i = match self.asm.iter().position(|a| a.used && a.pid == pid) {
            Some(i) => i,
            None => self.asm.iter().position(|a| !a.used).ok_or(err::EBUSY)?,
        };
        let mut a = match self.asm[i] {
            a if a.used && off != 0 => a,
            _ => Assembly { used: true, pid, prio: prio as u8, total, got: 0, data: [0; FRAME_MAX] },
        };
        // the part must continue exactly where the last one ended, in the same frame
        if a.total != total || a.prio != prio as u8 || a.got != off {
            self.asm[i] = NO_ASM;
            return Err(err::EINVAL);
        }
        a.data[usize::from(off)..usize::from(off) + part.len()].copy_from_slice(part);
        a.got = off + part.len() as u8;
        if a.got < a.total {
            self.asm[i] = a;
            return Ok(Reply::TxMore);
        }
        self.asm[i] = NO_ASM;
        let slot = self.tx.iter().position(|t| !t.used).ok_or(err::EBUSY)?;
        // a zeroed service starts at 0: ids are never 0
        let id = self.next_id.max(1);
        self.next_id = id.wrapping_add(1).max(1);
        self.tx[slot] = TxOut { used: true, id, prio: a.prio, len: a.total, data: a.data };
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

/// The router's side: decode, then `handle` with the connection's kernel-attested caps (`ConnInfo.caps`), then encode. A request
/// never reaches `handle` except through the decoder, which bounds every part's offset and length against its total.
impl Services for LoraSvc {
    fn exists(&self, service: u16) -> bool {
        service == id::LORA
    }

    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        let Some(msg) = buf.get(..len) else { return SvcOut::Fail(err::EINVAL) };
        let (h, req) = match decode::<Request>(msg) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        // listening needs no capability, so any well-formed request holds the service
        self.hold(c.conn);
        let rep = match self.handle(c.pid, c.caps, &req) {
            Ok(r) => r,
            Err(e) => return SvcOut::Fail(e),
        };
        match encode_at(&rep, h.version, h.txn, buf) {
            Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            Err(_) => SvcOut::Fail(err::EINVAL),
        }
    }

    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, c: &ConnInfo) {
        self.release(c.pid);
        self.drop_hold(c.conn);
    }

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}

#[cfg(test)]
mod tests;
