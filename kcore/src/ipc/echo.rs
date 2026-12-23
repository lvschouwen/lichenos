//! The echo test service (`svc::id::ECHO`, #625): enough ops to drive every router path from a real app. The first
//! request byte is the op (`lichen_abi::svc::echo`); the rest is the payload.
//!
//! - ECHO: the reply is the request, byte for byte; a moved handle comes back as a received handle (consumed, then
//!   delivered).
//! - HOLD: the call is held (a deferred reply) until a RELEASE from any connection answers it as ECHO would.
//! - RELEASE: answers every held call, then replies with the number released.
//! - SIGNAL: replies at once and asks the router to signal this connection's bit (signal then pull, decision 9).
//! - REFUSE: answers EINVAL; a moved handle goes back to the caller.
//! - STATS: replies with [closed connections u32, held calls u32, cancelled calls u32].
use super::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_abi::err;
use lichen_abi::svc::echo::op;
use lichen_abi::svc::id;

/// Calls the echo service holds at once (one per client place at most, so a small fixed list).
const HELD_MAX: usize = 16;

#[derive(Clone, Copy, Debug)]
struct Held {
    p: u8,
    len: u16,
    moved: Moved,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Echo {
    held: [Option<Held>; HELD_MAX],
    /// RELEASE asked for the held calls to be answered at the next poll.
    release: bool,
    /// Connections that asked for a signal.
    signals: u64,
    pub closed: u32,
    pub cancelled: u32,
}

impl Echo {
    pub const fn new() -> Self {
        Echo { held: [None; HELD_MAX], release: false, signals: 0, closed: 0, cancelled: 0 }
    }
    pub fn held(&self) -> u32 {
        self.held.iter().flatten().count() as u32
    }
    fn hold(&mut self, c: &ConnInfo, len: usize, moved: Moved) -> SvcOut {
        match self.held.iter_mut().find(|h| h.is_none()) {
            Some(slot) => {
                *slot = Some(Held { p: c.client, len: len as u16, moved });
                SvcOut::Hold
            }
            None => SvcOut::Fail(err::EBUSY),
        }
    }
    fn words(buf: &mut [u8; MSG_MAX], w: &[u32]) -> u32 {
        for (i, v) in w.iter().enumerate() {
            buf[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        (4 * w.len()) as u32
    }
}

impl Services for Echo {
    fn exists(&self, service: u16) -> bool {
        service == id::ECHO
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
        let echo = SvcOut::Reply { len: len as u32, give: moved };
        match buf.first().copied().filter(|_| len != 0) {
            None | Some(op::ECHO) => echo,
            Some(op::HOLD) if !oneway => self.hold(c, len, moved),
            Some(op::RELEASE) => {
                self.release = true;
                let n = self.held();
                SvcOut::Reply { len: Self::words(buf, &[n]), give: moved }
            }
            Some(op::SIGNAL) => {
                self.signals |= 1 << c.conn;
                echo
            }
            Some(op::REFUSE) => SvcOut::Fail(err::EINVAL),
            Some(op::STATS) => {
                SvcOut::Reply { len: Self::words(buf, &[self.closed, self.held(), self.cancelled]), give: moved }
            }
            _ => SvcOut::Fail(err::EINVAL),
        }
    }

    fn cancel(&mut self, _svc: u16, p: usize) -> Moved {
        for h in self.held.iter_mut() {
            if h.is_some_and(|x| x.p as usize == p) {
                self.cancelled += 1;
                return h.take().map_or(Moved::NONE, |x| x.moved);
            }
        }
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, _c: &ConnInfo) {
        self.closed += 1;
    }

    /// Echo only ever gives the caller's own handle back, which never comes here.
    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        if core::mem::take(&mut self.release) {
            for h in self.held.iter_mut() {
                if let Some(x) = h.take() {
                    each(id::ECHO, SvcEvent::Reply { p: x.p as usize, len: x.len as u32, give: x.moved });
                }
            }
        }
        let s = core::mem::take(&mut self.signals);
        for conn in 0..super::CONN_MAX as u8 {
            if s & 1 << conn != 0 {
                each(id::ECHO, SvcEvent::Signal { conn });
            }
        }
    }
}
