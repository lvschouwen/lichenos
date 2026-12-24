//! [`Link`] over the kernel's frame link service (`lichen_abi::svc::netlink`, #770): what net-svc runs on. The seam is one
//! IPC call (`Transport`), so the same code runs in the U-mode process (over IPC_CALL) and on the host (straight into
//! `kcore::netlinksvc`). Frames cross in parts of `CHUNK` bytes.

use lichen_abi::err;
use lichen_abi::msg::{decode, encode, MSG_MAX};
use lichen_abi::svc::netlink::{Reply, Request, CHUNK, FRAME_MAX, FRAME_MIN, TX_FRAMES};

use crate::dev::Link;
use crate::stack::{NetStack, REST_MS};

/// After a call the kernel did not answer: how soon to ask again, and how long it may go on until the link counts as lost. The
/// kernel's core is busy for some hundred ms while it erases flash or waits for a card, and the connections outlive that.
pub const ASK_AGAIN_MS: u64 = 50;
const SILENT_MS: u64 = 1_000;
/// Places in the kernel's queue that a socket's data does not take: an answer to a frame that came in (a neighbour's question, a
/// reset) cannot wait with a socket.
const SPARE: usize = 2;

/// One request/reply exchange with the service: request bytes in, reply bytes into `rep`, its length out, or the errno.
pub trait Transport {
    fn call(&mut self, req: &[u8], rep: &mut [u8; MSG_MAX]) -> Result<usize, isize>;
}

pub struct KernelLink<T: Transport> {
    t: T,
    txn: u32,
    up: bool,
    epoch: u16,
    mac: [u8; 6],
    /// Since when STATUS has had no answer.
    silent_ms: Option<u64>,
    /// Frames the kernel still takes, and frames it holds for us: from STATUS, counted on from there.
    room: usize,
    waiting: u8,
    /// A call since the last STATUS ran out of time: the rest of this look makes no more of them.
    stalled: bool,
    /// The next look must not wait for a signal: how soon it comes.
    again: Option<u64>,
    /// How often the epoch moved: link up or down transitions, seen or not.
    pub epoch_changes: u32,
}

impl<T: Transport> KernelLink<T> {
    pub const fn new(t: T) -> Self {
        KernelLink {
            t,
            txn: 0,
            up: false,
            epoch: 0,
            mac: [0; 6],
            silent_ms: None,
            room: 0,
            waiting: 0,
            stalled: false,
            again: None,
            epoch_changes: 0,
        }
    }

    fn call<'b>(&mut self, req: &Request<'_>, rep: &'b mut [u8; MSG_MAX]) -> Result<Reply<'b>, isize> {
        self.txn = self.txn.wrapping_add(1);
        let mut out = [0u8; MSG_MAX];
        let n = encode(req, self.txn, &mut out).map_err(|_| lichen_abi::err::EINVAL)?;
        let got = self.t.call(&out[..n], rep).inspect_err(|&e| {
            if e == err::ETIMEDOUT {
                self.stalled = true;
                self.again = Some(ASK_AGAIN_MS);
            }
        })?;
        let body = rep.get(..got).ok_or(lichen_abi::err::EPROTO)?;
        match decode::<Reply>(body) {
            Ok((h, Ok(r))) if h.txn == self.txn => Ok(r),
            _ => Err(lichen_abi::err::EPROTO),
        }
    }

    /// The station's MAC as the service last reported it (all zero: not known yet).
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// Reads the link state; call before each `NetStack::poll`. A changed epoch means the link went down and up (a C6 reset)
    /// even if `up` was never seen false: the caller's stack is told it is down for one poll. No answer leaves the link as it
    /// was for up to `SILENT_MS`; a kernel without the service answers at once, and then the link is down.
    pub fn refresh(&mut self, now_ms: u64) {
        (self.stalled, self.again) = (false, None);
        let mut b = [0u8; MSG_MAX];
        match self.call(&Request::Status, &mut b) {
            Ok(Reply::Status { link_up, epoch, mac, rx_queued, tx_queued, .. }) => {
                self.mac = mac;
                self.silent_ms = None;
                (self.room, self.waiting) = (TX_FRAMES.saturating_sub(tx_queued.into()), rx_queued);
                if epoch != self.epoch {
                    self.epoch = epoch;
                    self.epoch_changes = self.epoch_changes.wrapping_add(1);
                    // a reset the service did not see happen: show one down before the up
                    if self.up && link_up {
                        self.up = false;
                        self.again = Some(REST_MS);
                        return;
                    }
                }
                self.up = link_up;
            }
            // EAGAIN: the kernel had no room for the call, or for its queues yet
            Err(err::ETIMEDOUT | err::EAGAIN) => {
                self.again = Some(ASK_AGAIN_MS);
                let since = *self.silent_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) >= SILENT_MS {
                    self.up = false;
                }
            }
            _ => self.up = false,
        }
    }

    /// The call that reads failed with `e`. EAGAIN is also the answer when there was no room for the call itself: when a frame
    /// waits all the same, nothing will signal it again.
    fn unread(&mut self, e: isize, begun: bool) {
        if e == err::EAGAIN && (begun || self.waiting > 0) {
            self.again = Some(REST_MS);
        }
    }

    /// How soon to look again, whatever the stack's timers say: something is left that no signal will tell of.
    pub fn again_ms(&self) -> Option<u64> {
        self.again
    }
}

impl<T: Transport> NetStack<'_, KernelLink<T>> {
    /// How long the service's loop may sleep: the stack's own answer, or the link's when it has something left, or a client is
    /// still to be signalled (`owes`).
    pub fn loop_sleep_ms(&mut self, now_ms: u64, owes: bool) -> u64 {
        // what the link says goes before a timer that is due: it cannot be served before the kernel answers
        let link = if owes { Some(REST_MS) } else { self.dev.link.again_ms() };
        link.unwrap_or_else(|| self.sleep_ms(now_ms))
    }
}

impl<T: Transport> Link for KernelLink<T> {
    fn up(&self) -> bool {
        self.up
    }

    fn mtu(&self) -> usize {
        FRAME_MAX
    }

    fn ready(&mut self) -> bool {
        if self.stalled {
            return false;
        }
        let room = self.room > SPARE;
        if !room {
            // nothing signals that the queue has room again
            self.again = Some(REST_MS);
        }
        room
    }

    fn recv(&mut self, buf: &mut [u8]) -> Option<usize> {
        if self.stalled {
            return None;
        }
        let mut at = 0usize;
        let mut total = usize::MAX;
        while at < total {
            let mut b = [0u8; MSG_MAX];
            let (t, offset, data) = match self.call(&Request::RxRead { offset: at as u16 }, &mut b) {
                Ok(Reply::Rx { total, offset, data }) => (total, offset, data),
                // nothing queued (the usual), or the link failed mid-frame: the kernel keeps the frame for the next try
                Err(e) => {
                    self.unread(e, at > 0);
                    return None;
                }
                Ok(_) => return None,
            };
            let (t, o) = (usize::from(t), usize::from(offset));
            if o != at || t > buf.len() || !(FRAME_MIN..=FRAME_MAX).contains(&t) || o + data.len() > t {
                // a frame this end cannot take: drop it so the queue moves on
                let mut b2 = [0u8; MSG_MAX];
                let _ = self.call(&Request::RxPop, &mut b2);
                return None;
            }
            total = t;
            buf[o..o + data.len()].copy_from_slice(data);
            at += data.len();
        }
        let mut b = [0u8; MSG_MAX];
        let _ = self.call(&Request::RxPop, &mut b);
        self.waiting = self.waiting.saturating_sub(1);
        Some(total)
    }

    fn send(&mut self, frame: &[u8]) -> bool {
        if self.stalled || self.room == 0 || !(FRAME_MIN..=FRAME_MAX).contains(&frame.len()) {
            return false;
        }
        for (i, part) in frame.chunks(CHUNK).enumerate() {
            let mut b = [0u8; MSG_MAX];
            let r = Request::TxPart { total: frame.len() as u16, offset: (i * CHUNK) as u16, data: part };
            if !matches!(self.call(&r, &mut b), Ok(Reply::TxPart { .. })) {
                return false;
            }
        }
        self.room -= 1;
        true
    }
}
