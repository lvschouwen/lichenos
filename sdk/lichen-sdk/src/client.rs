//! The generic service client: connect, speak the right protocol version, one request and one decoded reply per call.
//! The typed clients (`fs`, `gfx`, `input`, `system`) are thin layers over `Client::call`.
//!
//! **A service that went away is found again, and a client can bound its calls** (#630): `set_timeout_us` changes the
//! deadline every call has (`default_timeout_us`, #824), so a hung or restarting service ends in `ETIMEDOUT` instead of a blocked app (`fs::Fs` does; a service whose
//! calls legitimately wait, such as the process manager's WAIT, keeps the default, no timeout). When a call ends with
//! `EPIPE` (the service ended), `ETIMEDOUT`, `EBADF` or `EREVOKED`, the connection is dropped (its handle closed, so the service sees the client go) and the *next* call connects again, bounded like any
//! call (SVC_CONNECT answers at once: `ENOENT` while the service is down or restarting). The failed call itself is not
//! retried: a WRITE or RENAME that may have happened must not happen twice, so the caller decides. What the old
//! connection held (open files, surfaces) is gone with it: the new one starts empty, and an old id answers EBADF.
//!
//! **A call that failed on the way leaves no wait hanging** (#876). A service signals once until the client's next call,
//! so a call that never got through (`EAGAIN`, or a lost connection) lets no further signal out, and a new connection is
//! not signalled before its first call. The client therefore raises its own bit after such a failure: the next wait ends
//! at once, the app pulls again, and that call connects and lets signals through. When connecting again is refused
//! (`ENOENT` while the service restarts, `ENOSPC`) nothing would ever raise the bit, and raising it at once would make the
//! app spin: a client with a retry timer (`retry_with`; `connect_with` of `gfx::Gfx` and `net::Net` gives it one) gets the bit after
//! `RETRY_US`. An app on a client without one sets a timer itself and never waits on the bit alone.
use crate::abi::calls;
use crate::abi::msg::{self, Kind, Payload, HEADER_LEN, MSG_MAX};
use crate::abi::wire::{Reader, WireError, WireResult, Writer};
use crate::abi::{svc, sys, version};
use crate::events::Hub;
use crate::handle::{Endpoint, Handle, Notify, Timer};
use crate::os::{Error, Os, Received, Result, Sys};

/// How long after a refused connect the retry timer raises the bit: the kernel starts an ended service again after 1 s
/// the first time.
pub const RETRY_US: u64 = 1_000_000;

/// Where the header has the protocol version (`msg`).
const VERSION_AT: usize = 2;

/// A connection to one service.
#[derive(Debug)]
pub struct Client<O: Os = Sys> {
    /// None while the connection is down (the service ended or a call timed out): `call` connects again first.
    ep: Option<Endpoint<O>>,
    os: O,
    service: u16,
    version: u8,
    txn: u32,
    timeout_us: u32,
    /// The notification and bit given to `connect`, bound again by a new connection.
    events: (u32, u32),
    retry: Option<Timer<O>>,
}

/// Whether a failed call means the connection is no use any more.
const fn lost(e: Error) -> bool {
    matches!(
        e.0,
        crate::abi::err::EPIPE | crate::abi::err::ETIMEDOUT | crate::abi::err::EBADF | crate::abi::err::EREVOKED
    )
}

/// How long a call to `service` may wait for its reply before it fails with `Error::TIMEDOUT` (#824): the longest an
/// answer from a healthy server takes, with room. A dead or restarting server fails faster (EPIPE, kernel side); this
/// bound is for one that took the call and never answers. `calls::TIMEOUT_FOREVER` is "no limit" (a child's WAIT).
pub const fn default_timeout_us(service: u16) -> u32 {
    use crate::abi::svc::id;
    match service {
        id::INPUT | id::AUDIO => 1_000_000,
        id::SYSTEM | id::GFX => 2_000_000,
        // a card transfer is bounded by the kernel at about 0.8 s and the service answers in order, but an SD card
        // mounts and reads slowly
        id::FS => 10_000_000,
        // a spawn loads and starts an image
        id::PROC => 5_000_000,
        _ => 5_000_000,
    }
}

/// The protocol version both sides speak: our newest the server also has, or ENOTSUP when the ranges do not meet.
/// `server` is ABI_QUERY(SERVICE_VERSION)'s `min << 8 | cur`.
pub fn negotiate(ours: (u8, u8), server: (u8, u8)) -> Result<u8> {
    let v = ours.1.min(server.1);
    if v < ours.0 || v < server.0 {
        return Err(Error(crate::abi::err::ENOTSUP));
    }
    Ok(v)
}

impl<O: Os> Client<O> {
    /// Connects to `service` (`svc::id`). With `events` = (notification, bit) the service signals that bit when it has
    /// something to pull (signal then pull); None: calls only. The manifest must name the service, else EPERM.
    pub fn connect(os: O, service: u16, events: Option<(&Notify<O>, u32)>) -> Result<Self> {
        let ours = svc::versions(service).ok_or(Error::INVAL)?;
        let (notify, bit) = events.map_or((0, 0), |(n, b)| (n.handle().raw(), b));
        calls::svc_connect_args(notify, bit).map_err(Error)?;
        // a kernel without ABI_QUERY (or the SERVICE_VERSION selector) cannot tell: speak our newest
        let version = match os.abi_query(version::query::SERVICE_VERSION, service as usize) {
            Ok(v) => negotiate(ours, ((v >> 8) as u8, v as u8))?,
            Err(_) => ours.1,
        };
        let ep = Self::dial(os, service, notify, bit)?;
        Ok(Client {
            ep: Some(ep),
            os,
            service,
            version,
            txn: 0,
            timeout_us: default_timeout_us(service),
            events: (notify, bit),
            retry: None,
        })
    }
    /// Connects with a fresh bit of the hub and the retry timer on it (`retry_with`): what `Gfx` and `Net` do in their
    /// `connect_with`. Returns the bit too; a refused connect gives it back.
    pub(crate) fn connect_with(os: O, service: u16, hub: &mut Hub<O>) -> Result<(Self, u32)> {
        let bit = hub.alloc_bit()?;
        Client::connect(os, service, Some((hub.notify(), bit)))
            .and_then(|c| Ok((c.retry_with(Timer::new(hub.notify(), 1 << bit)?), bit)))
            .inspect_err(|_| hub.free_bit(bit))
    }
    /// Gives the client a timer on its own bit: after a refused connect the bit is raised `RETRY_US` later, so an app
    /// that waits on nothing else calls again.
    pub fn retry_with(mut self, timer: Timer<O>) -> Self {
        self.retry = Some(timer);
        self
    }
    /// The connect was refused: the retry timer ends the app's wait later.
    fn retry_later(&self) {
        if let (Some(t), Ok(now)) = (&self.retry, self.os.time_mono()) {
            // arming a timer the client owns does not fail, and the caller gets the connect's own error
            let _ = t.set(now.saturating_add(RETRY_US), 0);
        }
    }
    fn dial(os: O, service: u16, notify: u32, bit: u32) -> Result<Endpoint<O>> {
        let h = os.int(sys::SVC_CONNECT, [service as usize, notify as usize, bit as usize, 0])?;
        Ok(Endpoint(Handle::adopt(os, h as u32, crate::abi::rights::CONNECT)))
    }
    /// The deadline `call` uses, from `default_timeout_us` at connect.
    pub fn timeout_us(&self) -> u32 {
        self.timeout_us
    }
    /// Changes the deadline of every later `call` on this connection (`calls::TIMEOUT_FOREVER`: none).
    pub fn set_timeout_us(&mut self, us: u32) {
        self.timeout_us = us;
    }
    /// Whether there is a live connection (false after the service ended, until the next call connects again).
    pub fn is_connected(&self) -> bool {
        self.ep.is_some()
    }
    /// The live connection, connecting again first if it was lost.
    fn live(&mut self) -> Result<&Endpoint<O>> {
        if self.ep.is_none() {
            // the old handle is closed already (`call`), so its slot and its notification bit are free again
            self.ep = Some(Self::dial(self.os, self.service, self.events.0, self.events.1)?);
        }
        self.ep.as_ref().ok_or(Error::NOENT)
    }
    pub(crate) fn os(&self) -> O {
        self.os
    }
    pub fn service(&self) -> u16 {
        self.service
    }
    pub fn version(&self) -> u8 {
        self.version
    }
    pub fn endpoint(&self) -> Option<&Endpoint<O>> {
        self.ep.as_ref()
    }
    fn next_txn(&mut self) -> u32 {
        self.txn = self.txn.wrapping_add(1).max(1);
        self.txn
    }

    /// Sends `req`, waits for the reply (at most the connection's deadline) and decodes it into `buf`'s borrow. An
    /// error reply is `Err`; a deadline that passes first is `Error::TIMEDOUT`; a reply that is not for this request
    /// (wrong transaction or op) or does not decode is EPROTO. A request of another service than the connection's is
    /// EINVAL and is not sent.
    #[inline(always)]
    pub fn call<'q, 'b, Rq: Payload<'q>, Rp: Payload<'b>>(
        &mut self,
        req: &Rq,
        buf: &'b mut [u8; MSG_MAX],
    ) -> Result<(Rp, Received)> {
        self.call_timeout(req, buf, self.timeout_us)
    }

    /// `call` with its own deadline in microseconds. The kernel withdraws a timed-out call and answers it ETIMEDOUT,
    /// dropping the server's later reply (its token dies), and the connection is dropped like after any lost call, so
    /// the next call never reads a stale answer; the transaction check in `check_reply` is the backstop.
    ///
    /// The generic part is only the two bodies, and it is inlined with `put`, `op` and `get` into the typed method that
    /// names the request (#973). There the op is known, so of a service's whole codec an app holds the layouts of the
    /// calls it makes. Everything else is `transact`, one copy in an app.
    #[inline(always)]
    pub fn call_timeout<'q, 'b, Rq: Payload<'q>, Rp: Payload<'b>>(
        &mut self,
        req: &Rq,
        buf: &'b mut [u8; MSG_MAX],
        timeout: u32,
    ) -> Result<(Rp, Received)> {
        let mut out = [0u8; MSG_MAX];
        let n = self.put_request::<Rq, Rp>(req, &mut out)?;
        let r = self.transact(&mut out, n, (Rq::SERVICE, req.op()), buf, timeout)?;
        match get_reply(buf, r.len, req.op()) {
            Ok(p) => Ok((p, r)),
            Err(e) => {
                // a reply we refuse must not strand the handle that came with it (32 per app)
                self.close_received(&r);
                Err(e.into())
            }
        }
    }

    /// The body of `req` behind the room for its header; returns its length.
    #[inline(always)]
    fn put_request<'q, 'b, Rq: Payload<'q>, Rp: Payload<'b>>(
        &self,
        req: &Rq,
        out: &mut [u8; MSG_MAX],
    ) -> Result<usize> {
        const {
            assert!(matches!((Rq::KIND, Rp::KIND), (Kind::Request, Kind::Reply)));
            assert!(Rq::SERVICE == Rp::SERVICE && Rq::VERSION_MIN == Rp::VERSION_MIN && Rq::VERSION == Rp::VERSION);
        }
        let mut w = Writer::new(&mut out[HEADER_LEN..]);
        req.put(self.version, &mut w)?;
        Ok(w.len())
    }

    /// The whole call but the bodies: the header before the `n` body bytes in `out`, the exchange, and the checks of the
    /// reply. After an Ok the reply is this request's, without an error, and only its body is still to be decoded.
    /// `service` is the one the request belongs to: on a connection to another one it is EINVAL and nothing is sent.
    #[inline(never)]
    fn transact(
        &mut self,
        out: &mut [u8; MSG_MAX],
        n: usize,
        (service, op): (u16, u16),
        buf: &mut [u8; MSG_MAX],
        timeout: u32,
    ) -> Result<Received> {
        if service != self.service {
            return Err(Error::INVAL);
        }
        let txn = self.next_txn();
        let version = self.version;
        let h = msg::Header { service, version, kind: Kind::Request, op, len: n as u16, txn, status: 0 };
        h.put(&mut Writer::new(out))?;
        let r = self.exchange(&out[..HEADER_LEN + n], buf, timeout)?;
        self.check_reply(buf, &r, txn, op).inspect_err(|_| self.close_received(&r))?;
        Ok(r)
    }

    /// `transact` for a reply that brings no handle: one that comes anyway is closed. Returns the reply's length. A service
    /// that did a part of a long request (EINPROGRESS) is asked again, until it is done: each part has the whole deadline,
    /// and other clients are served in between.
    #[inline(never)]
    fn transact_plain(
        &mut self,
        out: &mut [u8; MSG_MAX],
        n: usize,
        to: (u16, u16),
        buf: &mut [u8; MSG_MAX],
        timeout: u32,
    ) -> Result<usize> {
        loop {
            match self.transact(out, n, to, buf, timeout) {
                Err(Error::INPROGRESS) => {}
                r => {
                    let r = r?;
                    self.close_received(&r);
                    return Ok(r.len);
                }
            }
        }
    }

    /// What `msg::decode` checks before the body, and that the reply answers this request.
    fn check_reply(&self, buf: &[u8; MSG_MAX], r: &Received, txn: u32, op: u16) -> Result<()> {
        let h = msg::Header::peek(buf.get(..r.len).ok_or(Error::PROTO)?)?;
        if h.service != self.service || h.kind != Kind::Reply {
            return Err(Error::PROTO);
        }
        if !svc::versions(self.service).is_some_and(|(min, cur)| (min..=cur).contains(&h.version)) {
            return Err(WireError::Version.into());
        }
        if h.txn != txn || h.op != op {
            return Err(Error::PROTO);
        }
        if h.status != 0 {
            return Err(Error(h.status as isize));
        }
        Ok(())
    }

    /// Sends the bytes and waits; what a lost service or a full endpoint does to the connection.
    fn exchange(&mut self, req: &[u8], buf: &mut [u8; MSG_MAX], timeout: u32) -> Result<Received> {
        let r = match self.live() {
            Ok(ep) => ep.call(req, &mut buf[..], timeout),
            Err(e) => {
                self.retry_later();
                return Err(e);
            }
        };
        if let Err(e) = r {
            if lost(e) {
                // dropping the endpoint closes the handle: the service hears the client go (PEER_CLOSED)
                self.ep = None;
            }
            let (notify, bit) = self.events;
            if notify != 0 && (lost(e) || e == Error::AGAIN) {
                // the app's next wait ends at once and it calls again; without its notification there is nobody to wake
                let _ = self.os.int(sys::NOTIFY_SIGNAL, [notify as usize, 1 << bit, 0, 0]);
            }
        }
        r
    }

    fn close_received(&self, r: &Received) {
        if r.handle != 0 {
            drop(Handle::adopt(self.os, r.handle, 0));
        }
    }

    /// `call` for a service whose replies carry no handle (every one but gfx's SURFACE_CREATE): a handle that comes
    /// anyway is closed, so a misbehaving server cannot fill the app's table.
    #[inline(always)]
    pub fn call_plain<'q, 'b, Rq: Payload<'q>, Rp: Payload<'b>>(
        &mut self,
        req: &Rq,
        buf: &'b mut [u8; MSG_MAX],
    ) -> Result<Rp> {
        self.call_plain_timeout(req, buf, self.timeout_us)
    }

    /// `call_plain` with its own deadline.
    #[inline(always)]
    pub fn call_plain_timeout<'q, 'b, Rq: Payload<'q>, Rp: Payload<'b>>(
        &mut self,
        req: &Rq,
        buf: &'b mut [u8; MSG_MAX],
        timeout: u32,
    ) -> Result<Rp> {
        let mut out = [0u8; MSG_MAX];
        let n = self.put_request::<Rq, Rp>(req, &mut out)?;
        let len = self.transact_plain(&mut out, n, (Rq::SERVICE, req.op()), buf, timeout)?;
        Ok(get_reply(buf, len, req.op())?)
    }
}

/// The body of a reply that `transact` checked: `len` bytes with the header, for a request `op`.
#[inline(always)]
fn get_reply<'b, Rp: Payload<'b>>(buf: &'b [u8; MSG_MAX], len: usize, op: u16) -> WireResult<Rp> {
    let mut r = Reader::new(buf.get(HEADER_LEN..len).ok_or(WireError::Header)?);
    let p = Rp::get(op, buf[VERSION_AT], &mut r)?;
    r.finish()?;
    Ok(p)
}

/// Scripted replies for host tests of a service client: with the SDK's `mock` feature, an app's own tests build the
/// answers a service would give (the SDK host shim).
#[cfg(any(test, feature = "mock"))]
pub mod testutil {
    use crate::abi::msg::{self, Header, Kind, Payload, MSG_MAX};
    use crate::mock::Answer;

    /// A server's reply to the request with header `h`, in the version the request spoke.
    pub fn reply<'a, P: Payload<'a>>(h: &Header, p: &P, handle: Option<u32>) -> Answer {
        let mut out = [0u8; MSG_MAX];
        let n = msg::encode_at(p, h.version, h.txn, &mut out).expect("encodes");
        Answer { bytes: out[..n].to_vec(), handle }
    }
    /// An error reply (status `code`, empty payload).
    pub fn error(h: &Header, code: isize) -> Answer {
        let mut out = [0u8; MSG_MAX];
        let n = msg::encode_error(&Header { kind: Kind::Request, ..*h }, code, &mut out).unwrap();
        Answer { bytes: out[..n].to_vec(), handle: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::svc::{id, input, proc};
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;

    #[test]
    fn versions_must_meet() {
        assert_eq!(negotiate((1, 1), (1, 1)), Ok(1));
        assert_eq!(negotiate((1, 3), (1, 2)), Ok(2)); // the older server wins
        assert_eq!(negotiate((2, 3), (1, 1)), Err(Error(crate::abi::err::ENOTSUP)));
        assert_eq!(negotiate((1, 1), (2, 3)), Err(Error(crate::abi::err::ENOTSUP)));
    }

    #[test]
    fn a_call_round_trips_and_errors_surface() {
        let os = MockOs::new();
        let mut n = 0;
        os.serve(id::INPUT, move |_, bytes| {
            let (h, req) = msg::decode::<input::Request>(bytes).unwrap();
            n += 1;
            match req.unwrap() {
                input::Request::Focus => reply(&h, &input::Reply::Focus { granted: true }, None),
                input::Request::NextEvent if n == 2 => error(&h, crate::abi::err::EPERM),
                // a wrong op in the reply is a protocol error
                _ => reply(&h, &input::Reply::Unfocused, None),
            }
        });
        let mut c = Client::connect(&os, id::INPUT, None).unwrap();
        let mut buf = [0u8; MSG_MAX];
        let (rep, _) = c.call::<_, input::Reply>(&input::Request::Focus, &mut buf).unwrap();
        assert_eq!(rep, input::Reply::Focus { granted: true });
        let e = c.call::<_, input::Reply>(&input::Request::NextEvent, &mut buf).unwrap_err();
        assert_eq!(e, Error::PERM);
        let e = c.call::<_, input::Reply>(&input::Request::NextEvent, &mut buf).unwrap_err();
        assert_eq!(e, Error::PROTO);
    }

    #[test]
    fn a_handle_that_comes_with_a_refused_or_unwanted_reply_is_closed() {
        let os = MockOs::new();
        let mut n = 0;
        os.serve(id::INPUT, move |os, bytes| {
            let (h, _) = msg::decode::<input::Request>(bytes).unwrap();
            n += 1;
            let shm = Some(os.new_shm(8));
            match n {
                1 => reply(&h, &input::Reply::Unfocused, shm), // right op? no: a Focus request is answered below
                2 => crate::mock::Answer { handle: shm, ..error(&h, crate::abi::err::EPERM) },
                _ => reply(&h, &input::Reply::Focus { granted: true }, shm),
            }
        });
        let mut c = Client::connect(&os, id::INPUT, None).unwrap();
        let mut buf = [0u8; MSG_MAX];
        let base = os.open_count();
        // 1: the op of the reply is not the request's: protocol error, and the handle is closed
        assert!(c.call_plain::<_, input::Reply>(&input::Request::Focus, &mut buf).is_err());
        assert_eq!(os.open_count(), base);
        // 2: an error reply that carries a handle
        assert!(c.call_plain::<_, input::Reply>(&input::Request::Focus, &mut buf).is_err());
        assert_eq!(os.open_count(), base);
        // 3: a good reply with a handle nobody asked for
        assert!(c.call_plain::<_, input::Reply>(&input::Request::Focus, &mut buf).is_ok());
        assert_eq!(os.open_count(), base);
    }

    /// A long request done in parts (#968): the app makes one call, each part is a request of its own, and what the last one
    /// says is the answer.
    #[test]
    fn a_request_in_progress_is_asked_again_until_it_is_done() {
        use std::{cell::RefCell, rc::Rc, vec::Vec};
        for (last, want) in [(0, Ok(input::Reply::Focus { granted: true })), (crate::abi::err::EIO, Err(Error::IO))] {
            let os = MockOs::new();
            let seen = Rc::new(RefCell::new(Vec::new()));
            let log = seen.clone();
            os.serve(id::INPUT, move |_, bytes| {
                let (h, req) = msg::decode::<input::Request>(bytes).unwrap();
                assert_eq!(req, Ok(input::Request::Focus));
                log.borrow_mut().push(h.txn);
                match (log.borrow().len(), last) {
                    (1..=3, _) => error(&h, crate::abi::err::EINPROGRESS),
                    (_, 0) => reply(&h, &input::Reply::Focus { granted: true }, None),
                    (_, code) => error(&h, code),
                }
            });
            let mut c = Client::connect(&os, id::INPUT, None).unwrap();
            let mut buf = [0u8; MSG_MAX];
            assert_eq!(c.call_plain::<_, input::Reply>(&input::Request::Focus, &mut buf), want);
            let txns = seen.borrow();
            assert_eq!(txns.len(), 4);
            assert!(txns.windows(2).all(|t| t[0] != t[1]), "{txns:?}");
        }
    }

    #[test]
    fn connect_rules() {
        let os = MockOs::new();
        os.serve(id::INPUT, |_, _| std::vec::Vec::new().into());
        let hub = crate::events::Hub::new(&os).unwrap();
        // a bit beyond the 24 is refused before the kernel is asked
        assert_eq!(Client::connect(&os, id::INPUT, Some((hub.notify(), 24))).unwrap_err(), Error::INVAL);
        let _a = Client::connect(&os, id::INPUT, Some((hub.notify(), 0))).unwrap();
        // one bit names one connection
        assert_eq!(
            Client::connect(&os, id::INPUT, Some((hub.notify(), 0))).unwrap_err(),
            Error(crate::abi::err::EBUSY)
        );
        assert_eq!(Client::connect(&os, 99, None).unwrap_err(), Error::INVAL);
        // no server for the service: ENOENT from the kernel
        assert_eq!(Client::connect(&os, id::FS, None).unwrap_err(), Error::NOENT);
    }

    #[test]
    fn a_call_carries_the_services_deadline_and_a_timeout_surfaces() {
        use crate::abi::calls::TIMEOUT_FOREVER;
        let os = MockOs::new();
        os.serve(id::INPUT, |_, bytes| {
            let (h, _) = msg::decode::<input::Request>(bytes).unwrap();
            reply(&h, &input::Reply::Focus { granted: true }, None)
        });
        let mut c = Client::connect(&os, id::INPUT, None).unwrap();
        assert_eq!(c.timeout_us(), default_timeout_us(id::INPUT));
        assert_ne!(c.timeout_us(), TIMEOUT_FOREVER, "no service defaults to waiting forever");
        let mut buf = [0u8; MSG_MAX];
        c.call::<_, input::Reply>(&input::Request::Focus, &mut buf).unwrap();
        c.call_timeout::<_, input::Reply>(&input::Request::Focus, &mut buf, 123).unwrap();
        c.set_timeout_us(77);
        c.call_plain::<_, input::Reply>(&input::Request::Focus, &mut buf).unwrap();
        c.call_plain_timeout::<_, input::Reply>(&input::Request::Focus, &mut buf, TIMEOUT_FOREVER).unwrap();
        assert_eq!(os.call_timeouts(), [default_timeout_us(id::INPUT), 123, 77, TIMEOUT_FOREVER]);
        // the kernel answers a call whose deadline passed ETIMEDOUT
        os.fail_next_ipc(Error::TIMEDOUT);
        assert_eq!(c.call::<_, input::Reply>(&input::Request::Focus, &mut buf).unwrap_err(), Error::TIMEDOUT);
    }

    #[test]
    fn a_late_reply_after_a_timeout_is_not_taken_for_the_next_calls() {
        let os = MockOs::new();
        os.serve(id::INPUT, move |_, bytes| {
            let (h, _) = msg::decode::<input::Request>(bytes).unwrap();
            if h.txn == 2 {
                // call 1 timed out; its answer arrives now, in call 2's place: the old transaction (the kernel drops
                // such answers, so this is the backstop)
                let old = msg::Header { txn: 1, ..h };
                return reply(&old, &input::Reply::Focus { granted: false }, None);
            }
            reply(&h, &input::Reply::Focus { granted: true }, None)
        });
        let mut c = Client::connect(&os, id::INPUT, None).unwrap();
        let mut buf = [0u8; MSG_MAX];
        os.fail_next_ipc(Error::TIMEDOUT);
        assert_eq!(c.call::<_, input::Reply>(&input::Request::Focus, &mut buf).unwrap_err(), Error::TIMEDOUT);
        // call 2 gets the stale answer of call 1: refused, not returned as call 2's
        assert_eq!(c.call::<_, input::Reply>(&input::Request::Focus, &mut buf).unwrap_err(), Error::PROTO);
        // and call 3 is a clean round trip
        let (rep, _) = c.call::<_, input::Reply>(&input::Request::Focus, &mut buf).unwrap();
        assert_eq!(rep, input::Reply::Focus { granted: true });
    }

    #[test]
    fn a_call_sends_the_bytes_of_encode_and_takes_only_its_own_kind_of_reply() {
        let os = MockOs::new();
        os.serve(id::PROC, |_, bytes| {
            let (h, req) = msg::decode::<proc::Request>(bytes).unwrap();
            let mut want = [0u8; MSG_MAX];
            let n = msg::encode_at(&req.unwrap(), h.version, h.txn, &mut want).unwrap();
            assert_eq!(bytes, &want[..n]);
            let mut rep = reply(&h, &proc::Reply::Spawned { pid: 7 }, None);
            match h.txn {
                1 => {}
                2 => rep = reply(&h, &proc::Reply::KillSent, None),
                3 => rep.bytes[0] ^= 1,         // service
                4 => rep.bytes[VERSION_AT] = 9, // a version nobody speaks
                5 => drop(rep.bytes.pop()),     // shorter than its header says
                _ => rep.bytes.push(0),         // longer
            }
            rep
        });
        let mut c = Client::connect(&os, id::PROC, None).unwrap();
        let mut buf = [0u8; MSG_MAX];
        let req = proc::Request::Spawn { name: "clock", arg: 5 };
        assert_eq!(c.call_plain::<_, proc::Reply>(&req, &mut buf), Ok(proc::Reply::Spawned { pid: 7 }));
        for e in [Error::PROTO, Error::PROTO, Error::from(WireError::Version), Error::PROTO, Error::PROTO] {
            assert_eq!(c.call_plain::<_, proc::Reply>(&req, &mut buf), Err(e));
        }
    }

    #[test]
    fn call_closes_the_handle_of_a_refused_reply_and_hands_over_that_of_a_good_one() {
        let os = MockOs::new();
        os.serve(id::PROC, |os, bytes| {
            let (h, _) = msg::decode::<proc::Request>(bytes).unwrap();
            let shm = Some(os.new_shm(8));
            let mut rep = reply(&h, &proc::Reply::Spawned { pid: 7 }, shm);
            match h.txn {
                1 => rep = reply(&h, &proc::Reply::KillSent, shm), // another op
                2 => rep = crate::mock::Answer { handle: shm, ..error(&h, crate::abi::err::EPERM) },
                3 => {
                    // the right header, but a body of three bytes: refused by the decoder
                    rep.bytes.pop();
                    let len = (rep.bytes.len() - HEADER_LEN) as u16;
                    let short = msg::Header { kind: Kind::Reply, len, ..h };
                    short.put(&mut Writer::new(&mut rep.bytes[..HEADER_LEN])).unwrap();
                }
                _ => {}
            }
            rep
        });
        let mut c = Client::connect(&os, id::PROC, None).unwrap();
        let mut buf = [0u8; MSG_MAX];
        let base = os.open_count();
        let req = proc::Request::Spawn { name: "clock", arg: 5 };
        for _ in 0..3 {
            assert!(c.call::<_, proc::Reply>(&req, &mut buf).is_err());
            assert_eq!(os.open_count(), base);
        }
        let (rep, r) = c.call::<_, proc::Reply>(&req, &mut buf).unwrap();
        assert_eq!(rep, proc::Reply::Spawned { pid: 7 });
        assert!(r.handle != 0 && os.open_count() == base + 1, "the caller owns it");
    }

    #[test]
    fn a_request_on_the_connection_of_another_service_is_refused_before_it_is_sent() {
        let os = MockOs::new();
        os.serve(id::INPUT, |_, _| panic!("nothing is sent"));
        let mut c = Client::connect(&os, id::INPUT, None).unwrap();
        let mut buf = [0u8; MSG_MAX];
        let req = proc::Request::Kill { pid: 1 };
        assert_eq!(c.call_plain::<_, proc::Reply>(&req, &mut buf), Err(Error::INVAL));
        assert_eq!(c.call::<_, proc::Reply>(&req, &mut buf).unwrap_err(), Error::INVAL);
    }
}
