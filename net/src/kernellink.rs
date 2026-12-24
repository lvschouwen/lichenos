//! [`Link`] over the kernel's frame link service (`lichen_abi::svc::netlink`, #770): what net-svc runs on. The seam is one
//! IPC call (`Transport`), so the same code runs in the U-mode process (over IPC_CALL) and on the host (straight into
//! `kcore::netlinksvc`). Frames cross in parts of `CHUNK` bytes.

use lichen_abi::err;
use lichen_abi::msg::{decode, encode, MSG_MAX};
use lichen_abi::svc::netlink::{Reply, Request, CHUNK, FRAME_MAX, FRAME_MIN};

use crate::dev::Link;
use crate::stack::{NetStack, REST_MS};

/// After a call the kernel did not answer in time: how soon to ask again, and how many such answers in a row make a lost link. The
/// kernel's core is busy for some hundred ms while it erases flash or waits for a card, and the connections outlive that.
pub const ASK_AGAIN_MS: u64 = 50;
const SILENT_MAX: u8 = 5;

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
    /// STATUS calls in a row without an answer.
    silent: u8,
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
            silent: 0,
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
    /// even if `up` was never seen false: the caller's stack is told it is down for one poll. No answer in time leaves the link as
    /// it was, up to `SILENT_MAX` times; a kernel without the service answers at once, and then the link is down.
    pub fn refresh(&mut self) {
        (self.stalled, self.again) = (false, None);
        let mut b = [0u8; MSG_MAX];
        match self.call(&Request::Status, &mut b) {
            Ok(Reply::Status { link_up, epoch, mac, .. }) => {
                self.mac = mac;
                self.silent = 0;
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
                self.silent = self.silent.saturating_add(1);
                if self.silent >= SILENT_MAX {
                    self.up = false;
                }
            }
            _ => self.up = false,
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

    fn ready(&self) -> bool {
        !self.stalled
    }

    fn recv(&mut self, buf: &mut [u8]) -> Option<usize> {
        if self.stalled {
            return None;
        }
        let mut at = 0usize;
        let mut total = usize::MAX;
        while at < total {
            let mut b = [0u8; MSG_MAX];
            let Ok(Reply::Rx { total: t, offset, data }) = self.call(&Request::RxRead { offset: at as u16 }, &mut b)
            else {
                // nothing queued (the usual), or the link failed mid-frame: the kernel keeps the frame for the next try
                return None;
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
        Some(total)
    }

    fn send(&mut self, frame: &[u8]) -> bool {
        if self.stalled || !(FRAME_MIN..=FRAME_MAX).contains(&frame.len()) {
            return false;
        }
        for (i, part) in frame.chunks(CHUNK).enumerate() {
            let mut b = [0u8; MSG_MAX];
            let r = Request::TxPart { total: frame.len() as u16, offset: (i * CHUNK) as u16, data: part };
            if !matches!(self.call(&r, &mut b), Ok(Reply::TxPart { .. })) {
                return false;
            }
        }
        true
    }
}
