//! The network frame link on the IPC router (#770, `svc::id::NETLINK`, protocol `svc::netlink`): the kernel's queues
//! between the C6's Ethernet channel (link channel 7) and the net system process. Pure logic; the kernel's link driver feeds
//! it (`deliver`, `take_tx`, `set_link`) and the router calls `Services::call` for net-svc.
//!
//! - **Who:** only the net process (`Host::is_net`, the supervisor's role for the connection's pid): EPERM for anyone else
//!   before the request is looked at.
//! - **Bounded, tail drop:** `RX` frames queue from the C6 (the newest is dropped when full, counted), `TX` frames queue to it
//!   (a completed frame that finds the queue full is dropped and the call is EAGAIN). Nothing here blocks or grows.
//! - **Link loss:** `set_link(false)` empties both queues and abandons a half-sent frame; the epoch changes at every change,
//!   so a service that did not see the link go down still sees that it did.
//! - **Signal, then pull (#986):** the router's `poll` tells the connection of the last call once that something is new (a frame
//!   queued, the link or the MAC changed); net-svc then reads until the queue is empty. The router holds a further signal back
//!   until net-svc's next call, so a burst costs one wake.
//! - **Frames are untrusted bytes:** the kernel checks only the length (14..=1514); the IP stack judges the rest.
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_abi::err;
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::id;
use lichen_abi::svc::netlink::{Reply, Request, CHUNK, FRAME_MAX, FRAME_MIN};
use lichen_abi::wire::WireError;

/// Frames the kernel holds for net-svc, and frames of net-svc it holds for the C6 (#986). A sender may have a whole receive
/// window of every connection under way, and what finds a full queue is lost: the sender then stands still until its timer
/// runs out, a second and more. 28 full frames are the 12 KB windows of three busy connections with room for the network's
/// chatter, 14 what two connections send at once. The two and the frame being put together fill the 64 KiB block the kernel's
/// allocator makes of them (powers of two); 32 and 16 would take one of 128 KiB.
pub const RX_FRAMES: usize = 28;
pub const TX_FRAMES: usize = 14;
/// The block the queues are meant to fit.
pub const BLOCK: usize = 64 * 1024;

/// What the service needs to know of the machine.
pub trait Host {
    /// Is process `pid` (the connection's, kernel-attested) the net system service?
    fn is_net(&self, pid: u32) -> bool;
}

#[derive(Clone, Copy)]
struct Slot {
    len: u16,
    buf: [u8; FRAME_MAX],
}

impl Slot {
    const EMPTY: Slot = Slot { len: 0, buf: [0; FRAME_MAX] };
}

/// A fixed ring of frames.
struct Queue<const N: usize> {
    slots: [Slot; N],
    head: usize,
    count: usize,
}

impl<const N: usize> Queue<N> {
    const fn new() -> Self {
        Queue { slots: [Slot::EMPTY; N], head: 0, count: 0 }
    }
    fn push(&mut self, f: &[u8]) -> bool {
        if self.count == N {
            return false;
        }
        let i = (self.head + self.count) % N;
        self.slots[i].buf[..f.len()].copy_from_slice(f);
        self.slots[i].len = f.len() as u16;
        self.count += 1;
        true
    }
    fn front(&self) -> Option<&[u8]> {
        (self.count > 0).then(|| &self.slots[self.head].buf[..usize::from(self.slots[self.head].len)])
    }
    fn pop(&mut self) -> bool {
        if self.count == 0 {
            return false;
        }
        self.head = (self.head + 1) % N;
        self.count -= 1;
        true
    }
    fn clear(&mut self) {
        self.head = 0;
        self.count = 0;
    }
}

pub struct NetLinkSvc<H: Host, const RX: usize, const TX: usize> {
    host: H,
    rx: Queue<RX>,
    tx: Queue<TX>,
    /// The frame net-svc is sending, so far.
    staging: [u8; FRAME_MAX],
    staged: u16,
    staging_total: u16,
    up: bool,
    mac: [u8; 6],
    epoch: u16,
    rx_dropped: u32,
    tx_dropped: u32,
    /// The connection to signal, plus one; 0: none (an all-zero service is a fresh one).
    conn: u8,
    /// Something came or changed that this connection was not signalled for.
    news: bool,
}

impl<H: Host, const RX: usize, const TX: usize> NetLinkSvc<H, RX, TX> {
    /// Frames dropped for a full queue since boot: `(from the C6, to the C6)` (the sys-dev word `wifi net` prints them).
    pub const fn dropped(&self) -> (u32, u32) {
        (self.rx_dropped, self.tx_dropped)
    }

    pub const fn new(host: H) -> Self {
        NetLinkSvc {
            host,
            rx: Queue::new(),
            tx: Queue::new(),
            staging: [0; FRAME_MAX],
            staged: 0,
            staging_total: 0,
            up: false,
            mac: [0; 6],
            epoch: 0,
            rx_dropped: 0,
            tx_dropped: 0,
            conn: 0,
            news: false,
        }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// The link driver: the C6's station went up or down. Both queues and a half-sent frame go with a loss.
    pub fn set_link(&mut self, up: bool) {
        self.set_link_mac(up, self.mac);
    }

    /// `set_link` with the station's MAC (from the Wi-Fi channel's STATUS), kept across loss.
    pub fn set_link_mac(&mut self, up: bool, mac: [u8; 6]) {
        self.news |= mac != self.mac || up != self.up;
        self.mac = mac;
        if up == self.up {
            return;
        }
        self.up = up;
        self.epoch = self.epoch.wrapping_add(1);
        self.rx.clear();
        self.tx.clear();
        self.staged = 0;
    }

    /// The link driver: a frame arrived on channel 7. False: dropped (link down, bad length or queue full).
    pub fn deliver(&mut self, frame: &[u8]) -> bool {
        if !self.up || !(FRAME_MIN..=FRAME_MAX).contains(&frame.len()) {
            return false;
        }
        let ok = self.rx.push(frame);
        self.news |= ok;
        if !ok {
            self.rx_dropped = self.rx_dropped.wrapping_add(1);
        }
        ok
    }

    /// The link driver: the next frame to send on channel 7, if any. Call `tx_sent` once it is on its way.
    pub fn take_tx(&self) -> Option<&[u8]> {
        self.tx.front()
    }

    /// The connection to signal, if something is new that it was not told of; it counts as told from here on.
    pub fn take_news(&mut self) -> Option<u8> {
        let conn = self.conn.checked_sub(1).filter(|_| self.news)?;
        self.news = false;
        Some(conn)
    }

    pub fn tx_sent(&mut self) {
        self.tx.pop();
    }

    fn status(&self) -> Reply<'static> {
        Reply::Status {
            link_up: self.up,
            epoch: self.epoch,
            mac: self.mac,
            rx_queued: self.rx.count as u8,
            tx_queued: self.tx.count as u8,
            rx_dropped: self.rx_dropped,
            tx_dropped: self.tx_dropped,
        }
    }

    fn tx_part(&mut self, total: u16, offset: u16, data: &[u8]) -> Result<Reply<'static>, isize> {
        if !self.up {
            return Err(err::ENETDOWN);
        }
        if offset == 0 {
            self.staged = 0;
            self.staging_total = total;
        }
        // parts come in order, of one frame: anything else abandons the frame and is refused
        if self.staged != offset || self.staging_total != total {
            self.staged = 0;
            return Err(err::EINVAL);
        }
        let at = usize::from(offset);
        self.staging[at..at + data.len()].copy_from_slice(data);
        self.staged += data.len() as u16;
        if self.staged < total {
            return Ok(Reply::TxPart { complete: false });
        }
        self.staged = 0;
        if self.tx.push(&self.staging[..usize::from(total)]) {
            Ok(Reply::TxPart { complete: true })
        } else {
            self.tx_dropped = self.tx_dropped.wrapping_add(1);
            Err(err::EAGAIN)
        }
    }

    fn dispatch<'a>(&'a mut self, req: Request<'_>) -> Result<Reply<'a>, isize> {
        match req {
            Request::Status => Ok(self.status()),
            Request::RxRead { offset } => {
                let f = self.rx.front().ok_or(err::EAGAIN)?;
                let o = usize::from(offset);
                if o >= f.len() {
                    return Err(err::EINVAL);
                }
                let end = (o + CHUNK).min(f.len());
                Ok(Reply::Rx { total: f.len() as u16, offset, data: &f[o..end] })
            }
            Request::RxPop => {
                if self.rx.pop() {
                    Ok(Reply::Popped)
                } else {
                    Err(err::EAGAIN)
                }
            }
            Request::TxPart { total, offset, data } => self.tx_part(total, offset, data),
        }
    }
}

impl<H: Host, const RX: usize, const TX: usize> Services for NetLinkSvc<H, RX, TX> {
    fn exists(&self, service: u16) -> bool {
        service == id::NETLINK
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
        if !self.host.is_net(c.pid) {
            return SvcOut::Fail(err::EPERM);
        }
        self.conn = c.conn.wrapping_add(1);
        let Some(msg) = buf.get(..len) else { return SvcOut::Fail(err::EINVAL) };
        let (h, req) = match decode::<Request>(msg) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        // the request borrows `buf` and the reply goes into it: copy the one part that crosses (200 bytes at most)
        let mut part = [0u8; CHUNK];
        let req = match req {
            Request::TxPart { total, offset, data } => {
                part[..data.len()].copy_from_slice(data);
                Request::TxPart { total, offset, data: &part[..data.len()] }
            }
            r => r,
        };
        let rep = match self.dispatch(req) {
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
        // net-svc's connection ended: a half-sent frame is abandoned, and nobody is signalled until the next call. Told by the
        // connection, not the pid: an ended process is no longer the net process when its connection goes, and the number
        // may be another app's next.
        if self.conn == c.conn.wrapping_add(1) {
            self.conn = 0;
            self.staged = 0;
        }
    }

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        if let Some(conn) = self.take_news() {
            each(id::NETLINK, SvcEvent::Signal { conn });
        }
    }
}

#[cfg(test)]
mod tests;
