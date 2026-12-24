//! A scripted kernel for host tests (feature `mock`; always built for the SDK's own tests). It keeps a real handle
//! table with kinds and rights, notifications, timers, shared memory, a program break and a clock, and routes IPC calls
//! on a service connection to a closure that plays the server. It enforces what the contract says the kernel enforces
//! (rights, reduce-only derivation, atomic handle moves, SVC_CONNECT's bit rules), so a wrapper that gets one wrong
//! fails here.
use crate::abi::rights::{self, Kind};
use crate::abi::{calls, err, kobj, msg, sys, version};
use crate::os::{Error, Io, Os, Received, Result};
use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::string::String;
use std::vec;
use std::vec::Vec;

/// What a server closure answers: the reply message and, optionally, a handle that comes with it.
pub struct Answer {
    pub bytes: Vec<u8>,
    pub handle: Option<u32>,
}
impl From<Vec<u8>> for Answer {
    fn from(bytes: Vec<u8>) -> Self {
        Answer { bytes, handle: None }
    }
}

type Server = Box<dyn FnMut(&MockOs, &[u8]) -> Answer>;

/// Object state; a duplicated handle clones it, and the shared parts are `Rc`s so both handles see one object.
#[derive(Clone)]
enum Data {
    Notify {
        bits: Rc<Cell<u32>>,
    },
    Timer {
        notify: u32,
        bits: u32,
        deadline: u64,
        period: u32,
        armed: bool,
    },
    Shm {
        buf: Rc<[Cell<u64>]>,
        len: usize,
        mapped: Rc<Cell<u32>>,
        revoked: Rc<Cell<bool>>,
    },
    /// `conn` names the connection (its first handle), so a duplicated handle is the same one; 0: not made by SVC_CONNECT.
    Endpoint {
        service: u16,
        conn: u32,
    },
}
/// The notification bit a client bound to a connection, and where its signal is (the router's `want` and `sent`): one
/// signal at most goes out until the client's next call, and one that came meanwhile goes out with that call.
struct Bound {
    service: u16,
    to: (u32, u32),
    want: bool,
    sent: bool,
}
struct Obj {
    kind: Kind,
    rights: u32,
    data: Data,
}

#[derive(Default)]
struct State {
    next: u32,
    objs: BTreeMap<u32, Obj>,
    closed: Vec<u32>,
    now_us: u64,
    features: u32,
    servers: BTreeMap<u16, Server>,
    /// connection -> the notification (handle number) and bit bound by SVC_CONNECT
    bound: BTreeMap<u32, Bound>,
    console: Vec<u8>,
    heap: Vec<u64>,
    brk: usize,
    heap_limit: usize,
    moved: Vec<(u32, u32)>,
    fail_ipc: Option<Error>,
    waits_take_time: bool,
    last_timeout: Option<u32>,
    /// The deadline of each IPC_CALL, in order.
    call_timeouts: Vec<u32>,
    /// The reply length of the last E2BIG.
    needed: usize,
    calls: Vec<usize>,
    /// Messages queued on an app's own endpoints (`inject`), by endpoint handle.
    queued: BTreeMap<u32, std::collections::VecDeque<Vec<u8>>>,
    /// EP_BIND: endpoint handle -> (notify handle, bit); `ep_sent`: signalled since the last receive.
    ep_bound: BTreeMap<u32, (u32, u32)>,
    ep_sent: std::collections::BTreeSet<u32>,
}

impl State {
    fn raise(&self, (notify, bit): (u32, u32)) {
        if let Some(Obj { data: Data::Notify { bits }, .. }) = self.objs.get(&notify) {
            bits.set(bits.get() | 1 << bit);
        }
    }
    /// Sends the signals that may go out now.
    fn flush_signals(&mut self) {
        let mut out = Vec::new();
        for b in self.bound.values_mut().filter(|b| b.want && !b.sent) {
            (b.want, b.sent) = (false, true);
            out.push(b.to);
        }
        out.into_iter().for_each(|to| self.raise(to));
    }
}

pub struct MockOs {
    st: RefCell<State>,
}

impl core::fmt::Debug for MockOs {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("MockOs")
    }
}

impl Default for MockOs {
    fn default() -> Self {
        Self::new()
    }
}

impl MockOs {
    pub fn new() -> Self {
        let st = State { next: 1, features: version::feat::ALL, ..Default::default() };
        MockOs { st: RefCell::new(st) }
    }
    /// A kernel that only has the v1 base (no ABI_QUERY, no services).
    pub fn base_only() -> Self {
        let os = Self::new();
        os.st.borrow_mut().features = 0;
        os
    }
    /// Gives the program break `limit` bytes to grow into (SBRK beyond it is ENOMEM).
    pub fn with_heap(self, limit: usize) -> Self {
        {
            let mut s = self.st.borrow_mut();
            s.heap = vec![0; limit.div_ceil(8)];
            s.heap_limit = limit;
        }
        self
    }
    /// Registers a server for `service`; SVC_CONNECT to it then succeeds.
    pub fn serve(&self, service: u16, f: impl FnMut(&MockOs, &[u8]) -> Answer + 'static) {
        self.st.borrow_mut().servers.insert(service, Box::new(f));
    }
    /// The deadline (microseconds) each IPC_CALL carried, in order.
    pub fn call_timeouts(&self) -> Vec<u32> {
        self.st.borrow().call_timeouts.clone()
    }
    /// The server of `service` is gone (it ended): SVC_CONNECT to it answers ENOENT again and its clients' bits are
    /// raised, as the kernel's router does.
    pub fn unserve(&self, service: u16) {
        let mut s = self.st.borrow_mut();
        s.servers.remove(&service);
        for b in s.bound.values_mut().filter(|b| b.service == service) {
            (b.want, b.sent) = (true, false);
        }
        s.flush_signals();
    }
    /// The timeout the last IPC call carried (microseconds).
    pub fn last_timeout(&self) -> Option<u32> {
        self.st.borrow().last_timeout
    }
    pub fn is_open(&self, h: u32) -> bool {
        self.st.borrow().objs.contains_key(&h)
    }
    pub fn closed(&self) -> Vec<u32> {
        self.st.borrow().closed.clone()
    }
    pub fn open_count(&self) -> usize {
        self.st.borrow().objs.len()
    }
    pub fn console(&self) -> String {
        String::from_utf8_lossy(&self.st.borrow().console).into_owned()
    }
    /// (handle, rights) pairs the kernel moved out of this process, in order.
    pub fn moved(&self) -> Vec<(u32, u32)> {
        self.st.borrow().moved.clone()
    }
    /// The next IPC call fails with `e` before anything happens.
    pub fn fail_next_ipc(&self, e: Error) {
        self.st.borrow_mut().fail_ipc = Some(e);
    }
    pub fn syscalls(&self) -> Vec<usize> {
        self.st.borrow().calls.clone()
    }
    /// From here on a wait that finds nothing takes its time on the clock, as on a badge.
    pub fn waits_take_time(&self) {
        self.st.borrow_mut().waits_take_time = true;
    }
    /// Moves the clock on; timers whose deadline has passed signal their bits (a periodic one re-arms).
    pub fn advance(&self, us: u64) {
        let mut s = self.st.borrow_mut();
        s.now_us += us;
        let now = s.now_us;
        let mut fire = Vec::new();
        for o in s.objs.values_mut() {
            if let Data::Timer { notify, bits, deadline, period, armed } = &mut o.data
                && *armed
                && *deadline <= now
            {
                fire.push((*notify, *bits));
                if *period > 0 {
                    *deadline = now + *period as u64;
                } else {
                    *armed = false;
                }
            }
        }
        for (n, b) in fire {
            if let Some(Obj { data: Data::Notify { bits }, .. }) = s.objs.get(&n) {
                bits.set(bits.get() | b);
            }
        }
    }
    pub fn mapped_count(&self, h: u32) -> u32 {
        match self.st.borrow().objs.get(&h) {
            Some(Obj { data: Data::Shm { mapped, .. }, .. }) => mapped.get(),
            _ => 0,
        }
    }
    /// A shared-memory object as a service grants one: map, read and write; no dup, transfer or revoke.
    pub fn new_shm(&self, len: usize) -> u32 {
        self.new_shm_with(len, rights::READ | rights::WRITE | rights::MAP)
    }
    /// `new_shm` holding only `granted` rights.
    pub fn new_shm_with(&self, len: usize, granted: u32) -> u32 {
        let buf: Rc<[Cell<u64>]> = (0..len.div_ceil(8).max(1)).map(|_| Cell::new(0)).collect();
        let data = Data::Shm { buf, len, mapped: Rc::new(Cell::new(0)), revoked: Rc::default() };
        self.add(Kind::Shm, granted, data)
    }
    /// The memory behind a shared-memory object, for a fake service that keeps its side of it.
    pub(crate) fn shm_cells(&self, h: u32) -> Rc<[Cell<u64>]> {
        match &self.st.borrow().objs[&h].data {
            Data::Shm { buf, .. } => buf.clone(),
            _ => panic!("not shm"),
        }
    }
    /// Reads the bytes of a shared-memory object (what the "server" sees of the app's pixels).
    pub fn shm_bytes(&self, h: u32) -> Vec<u8> {
        match &self.st.borrow().objs[&h].data {
            Data::Shm { buf, len, .. } => {
                // SAFETY: a u64 slice viewed as bytes, `len` <= its size.
                unsafe { core::slice::from_raw_parts(buf.as_ptr() as *const u8, *len) }.to_vec()
            }
            _ => panic!("not shm"),
        }
    }
    /// The service signals its clients that it has events to pull (EP_SIGNAL, or a service in the kernel). As on the
    /// badge, a client gets one signal at most until its next call on that connection; a further one goes out with that
    /// call. A client that bound no bit hears nothing.
    pub fn signal_service(&self, service: u16) {
        let mut s = self.st.borrow_mut();
        s.bound.values_mut().filter(|b| b.service == service).for_each(|b| b.want = true);
        s.flush_signals();
    }
    /// A message arrives on the app's own endpoint `ep` (what a peer's send does): it queues, and a bound endpoint
    /// raises its bit, once until the next receive (the kernel's EP_BIND rule).
    pub fn inject(&self, ep: u32, msg: &[u8]) {
        let mut s = self.st.borrow_mut();
        s.queued.entry(ep).or_default().push_back(msg.to_vec());
        if let Some(&(n, bit)) = s.ep_bound.get(&ep)
            && s.ep_sent.insert(ep)
        {
            s.raise((n, bit));
        }
    }
    /// An endpoint to `service` without going through SVC_CONNECT, for handle-move tests.
    pub fn endpoint_to(&self, service: u16) -> crate::handle::Endpoint<&MockOs> {
        let h = self.add(Kind::Endpoint, rights::CONNECT, Data::Endpoint { service, conn: 0 });
        crate::handle::Endpoint(crate::handle::Handle::adopt(self, h, rights::CONNECT))
    }

    fn add(&self, kind: Kind, rights: u32, data: Data) -> u32 {
        let mut s = self.st.borrow_mut();
        let h = s.next;
        s.next += 1;
        s.objs.insert(h, Obj { kind, rights, data });
        h
    }
    fn with<T>(&self, h: u32, need_kind: Option<Kind>, need: u32, f: impl FnOnce(&mut Obj) -> Result<T>) -> Result<T> {
        let mut s = self.st.borrow_mut();
        let o = s.objs.get_mut(&h).ok_or(Error::BADF)?;
        if need_kind.is_some_and(|k| k != o.kind) {
            return Err(Error::BADF);
        }
        if !rights::allows(o.rights, need) {
            return Err(Error::PERM);
        }
        f(o)
    }
    fn dispatch(&self, nr: usize, a: [usize; 6]) -> Result<(usize, usize)> {
        self.st.borrow_mut().calls.push(nr);
        let h = a[0] as u32;
        let need = |n: usize| calls::TABLE[n].handle.map_or(0, |x| x.needs);
        let ok = |v: usize| Ok((v, 0));
        match nr {
            sys::YIELD => ok(0),
            sys::ABI_QUERY => {
                let s = self.st.borrow();
                if s.features == 0 {
                    return Err(Error::NOSYS);
                }
                match a[0] {
                    version::query::VERSION => ok(crate::abi::ABI_VERSION as usize),
                    version::query::FEATURES => ok(s.features as usize),
                    version::query::MSG_MAX => ok(msg::MSG_MAX),
                    version::query::SERVICE_VERSION => match crate::abi::svc::versions(a[1] as u16) {
                        Some((min, cur)) => ok(msg::service_versions(min, cur) as usize),
                        None => Err(Error(err::ENOENT)),
                    },
                    _ => Err(Error::INVAL),
                }
            }
            sys::TIME_MONO => {
                let t = self.st.borrow().now_us;
                Ok((t as u32 as usize, (t >> 32) as usize))
            }
            sys::SLEEP => {
                self.advance(a[0] as u64);
                ok(0)
            }
            sys::SBRK => {
                let mut s = self.st.borrow_mut();
                let old = s.brk;
                let new = old as isize + a[0] as isize;
                if new < 0 || new as usize > s.heap_limit {
                    return Err(Error::NOMEM);
                }
                s.brk = new as usize;
                ok(s.heap.as_ptr() as usize + old)
            }
            sys::HANDLE_CLOSE => {
                let mut s = self.st.borrow_mut();
                let gone = s.objs.remove(&h).ok_or(Error::BADF)?;
                s.closed.push(h);
                // like the kernel: the last handle to a connection ends it, which frees its notification bit
                if let Data::Endpoint { conn, .. } = gone.data {
                    let same = |o: &Obj| matches!(o.data, Data::Endpoint { conn: other, .. } if other == conn);
                    if !s.objs.values().any(same) {
                        s.bound.remove(&conn);
                    }
                }
                ok(0)
            }
            sys::HANDLE_DUP => {
                let (kind, have, data) = self.with(h, None, rights::DUP, |o| Ok((o.kind, o.rights, o.data.clone())))?;
                let want = rights::derive(have, a[1] as u32, rights::DUP).map_err(Error)?;
                ok(self.add(kind, want, data) as usize)
            }
            sys::HANDLE_INFO => {
                let (k, r) = self.with(h, None, 0, |o| Ok((o.kind, o.rights)))?;
                ok(rights::info(k, r) as usize)
            }
            sys::NOTIFY_CREATE => {
                ok(self.add(Kind::Notify, Kind::Notify.create(), Data::Notify { bits: Rc::default() }) as usize)
            }
            sys::NOTIFY_SIGNAL => self.with(h, Some(Kind::Notify), need(nr), |o| {
                if let Data::Notify { bits } = &o.data {
                    bits.set(bits.get() | a[1] as u32 & calls::NOTIFY_BITS);
                }
                ok(0)
            }),
            sys::EVENT_WAIT => {
                let take = || {
                    self.with(h, Some(Kind::Notify), need(nr), |o| {
                        let Data::Notify { bits } = &o.data else { unreachable!() };
                        if bits.get() == 0 {
                            return Err(Error::TIMEDOUT);
                        }
                        ok(bits.take() as usize)
                    })
                };
                let r = take();
                if r != Err(Error::TIMEDOUT) || !self.st.borrow().waits_take_time {
                    return r;
                }
                self.advance(a[1] as u64);
                take()
            }
            sys::TIMER_CREATE => {
                self.with(h, Some(Kind::Notify), need(nr), |_| Ok(()))?;
                let t = Data::Timer { notify: h, bits: a[1] as u32, deadline: 0, period: 0, armed: false };
                ok(self.add(Kind::Timer, Kind::Timer.create(), t) as usize)
            }
            sys::TIMER_SET => self.with(h, Some(Kind::Timer), need(nr), |o| {
                if let Data::Timer { deadline, period, armed, .. } = &mut o.data {
                    (*deadline, *period, *armed) = ((a[2] as u64) << 32 | a[1] as u32 as u64, a[3] as u32, true);
                }
                ok(0)
            }),
            sys::TIMER_CANCEL => self.with(h, Some(Kind::Timer), need(nr), |o| {
                if let Data::Timer { armed, .. } = &mut o.data {
                    *armed = false;
                }
                ok(0)
            }),
            sys::SHM_CREATE => {
                let id = self.new_shm(a[0]);
                self.st.borrow_mut().objs.get_mut(&id).unwrap().rights = Kind::Shm.create();
                ok(id as usize)
            }
            sys::SHM_MAP => {
                let need = calls::shm_map_needs(a[1] as u32).map_err(Error)?;
                self.with(h, Some(Kind::Shm), need, |o| {
                    let Data::Shm { buf, mapped, revoked, len } = &o.data else { unreachable!() };
                    if revoked.get() {
                        return Err(Error::REVOKED);
                    }
                    mapped.set(mapped.get() + 1);
                    Ok((buf.as_ptr() as usize, *len))
                })
            }
            sys::SHM_UNMAP => self.with(h, Some(Kind::Shm), need(nr), |o| {
                let Data::Shm { mapped, .. } = &o.data else { unreachable!() };
                mapped.set(mapped.get().checked_sub(1).ok_or(Error::INVAL)?);
                ok(0)
            }),
            sys::SHM_REVOKE => self.with(h, Some(Kind::Shm), need(nr), |o| {
                let Data::Shm { revoked, .. } = &o.data else { unreachable!() };
                revoked.set(true);
                ok(0)
            }),
            sys::EP_CREATE => {
                ok(self.add(Kind::Endpoint, Kind::Endpoint.create(), Data::Endpoint { service: 0, conn: 0 }) as usize)
            }
            sys::SVC_CONNECT => self.connect(a[0] as u16, a[1] as u32, a[2] as u32),
            sys::EP_BIND => self.ep_bind(h, a[1] as u32, a[2] as u32),
            // an app is never the process behind a service
            sys::EP_SIGNAL => self.with(h, Some(Kind::Endpoint), need(nr), |_| Err(Error::PERM)),
            _ => Err(Error::NOSYS),
        }
    }
    fn ep_bind(&self, ep: u32, notify: u32, bit: u32) -> Result<(usize, usize)> {
        calls::svc_connect_args(notify, bit).map_err(Error)?;
        self.with(ep, Some(Kind::Endpoint), rights::RECV, |_| Ok(()))?;
        if notify == 0 {
            self.st.borrow_mut().ep_bound.remove(&ep);
            return Ok((0, 0));
        }
        self.with(notify, Some(Kind::Notify), rights::SIGNAL, |_| Ok(()))?;
        let mut s = self.st.borrow_mut();
        let others = s.ep_bound.iter().filter(|(e, _)| **e != ep).map(|(_, b)| *b);
        if s.bound.values().map(|b| b.to).chain(others).any(|b| b == (notify, bit)) {
            return Err(Error(err::EBUSY));
        }
        s.ep_bound.insert(ep, (notify, bit));
        // raised at the bind: a message may be queued already
        s.ep_sent.insert(ep);
        s.raise((notify, bit));
        Ok((0, 0))
    }
    fn connect(&self, service: u16, notify: u32, bit: u32) -> Result<(usize, usize)> {
        calls::svc_connect_args(notify, bit).map_err(Error)?;
        if notify != 0 {
            self.with(notify, Some(Kind::Notify), rights::SIGNAL, |_| Ok(()))?;
        }
        let mut s = self.st.borrow_mut();
        if !s.servers.contains_key(&service) {
            return Err(Error(err::ENOENT));
        }
        if notify != 0 && s.bound.values().any(|b| b.to == (notify, bit)) {
            return Err(Error(err::EBUSY));
        }
        let conn = s.next; // the handle `add` makes below
        if notify != 0 {
            s.bound.insert(conn, Bound { service, to: (notify, bit), want: false, sent: false });
        }
        drop(s);
        Ok((self.add(Kind::Endpoint, rights::CONNECT, Data::Endpoint { service, conn }) as usize, 0))
    }
}

impl Os for &MockOs {
    fn call(self, nr: usize, a: [usize; 6]) -> (isize, usize) {
        match self.dispatch(nr, a) {
            Ok((v, hi)) => (v as isize, hi),
            // like the kernel: the error in a0, a1 left as the caller passed it
            Err(e) => (e.0, a[1]),
        }
    }
    fn write(self, b: &[u8]) -> isize {
        self.st.borrow_mut().console.extend_from_slice(b);
        b.len() as isize
    }
    fn copy_out(self, nr: usize, out: &mut [u8]) -> isize {
        if nr == sys::MEMINFO {
            let s = self.st.borrow();
            let m = kobj::MemInfo {
                heap_start: 0,
                brk: s.brk as u32,
                heap_limit: s.heap_limit as u32,
                stack_reserve: 0,
                shm_mapped: 0,
                shm_quota: 0,
                psram_free: 0,
            };
            let mut b = [0u8; kobj::MemInfo::SIZE];
            m.encode(&mut b).unwrap();
            let n = kobj::copy_out_len(out.len(), b.len());
            out[..n].copy_from_slice(&b[..n]);
            return b.len() as isize;
        }
        if nr == sys::PROC_INFO {
            let p = kobj::ProcInfo {
                pid: 0x101,
                parent: 0,
                abi: crate::abi::ABI_VERSION,
                core: 1,
                name: kobj::ProcInfo::name_field("mock").unwrap(),
            };
            let mut b = [0u8; kobj::ProcInfo::SIZE];
            p.encode(&mut b).unwrap();
            let n = kobj::copy_out_len(out.len(), b.len());
            out[..n].copy_from_slice(&b[..n]);
            return b.len() as isize;
        }
        err::ENOSYS
    }
    fn ipc_raw(self, nr: usize, ep: u32, io: Io<'_>) -> (isize, Received) {
        let cap = io.recv.len();
        match self.ipc_mock(nr, ep, io) {
            Ok(r) => (0, r),
            // the kernel's E2BIG names the length needed in out_len (#752)
            Err(e) if e == Error::TOO_BIG => {
                (e.0, Received { len: self.st.borrow().needed.max(cap + 1), ..Received::default() })
            }
            Err(e) => (e.0, Received::default()),
        }
    }
}

impl MockOs {
    fn ipc_mock(&self, nr: usize, ep: u32, io: Io<'_>) -> Result<Received> {
        let Io { send, recv, moved, timeout, .. } = io;
        self.st.borrow_mut().last_timeout = Some(timeout);
        if nr == sys::IPC_CALL {
            self.st.borrow_mut().call_timeouts.push(timeout);
        }
        if let Some(e) = self.st.borrow_mut().fail_ipc.take() {
            return Err(e);
        }
        let ep_rights = self.with(ep, Some(Kind::Endpoint), 0, |o| Ok(o.rights))?;
        if !rights::allows(ep_rights, rights::SEND) {
            return Err(Error::PERM);
        }
        let (service, conn) = match self.st.borrow().objs[&ep].data {
            Data::Endpoint { service, conn } => (service, conn),
            _ => unreachable!(),
        };
        if let Some((h, want)) = moved {
            let have = self.with(h, None, 0, |o| Ok(o.rights))?;
            rights::derive(have, want, rights::TRANSFER).map_err(Error)?;
        }
        if nr == sys::IPC_RECV && service == 0 {
            // the app's own endpoint: the oldest injected message (the receive is the pull of its signal)
            let mut s = self.st.borrow_mut();
            s.ep_sent.remove(&ep);
            let Some(m) = s.queued.entry(ep).or_default().pop_front() else { return Err(Error::TIMEDOUT) };
            if m.len() > recv.len() {
                s.needed = m.len();
                s.queued.entry(ep).or_default().push_front(m);
                return Err(Error::TOO_BIG);
            }
            recv[..m.len()].copy_from_slice(&m);
            return Ok(Received { len: m.len(), ..Received::default() });
        }
        if nr == sys::IPC_RECV || nr == sys::IPC_REPLY {
            return Err(Error::AGAIN);
        }
        {
            // a call is the pull: the next signal may go out
            let mut s = self.st.borrow_mut();
            if let Some(b) = s.bound.get_mut(&conn) {
                b.sent = false;
            }
            s.flush_signals();
        }
        let mut server = self.st.borrow_mut().servers.remove(&service).ok_or(Error::BADF)?;
        let answer = if nr == sys::IPC_CALL { Some(server(self, send)) } else { None };
        self.st.borrow_mut().servers.insert(service, server);
        // the move happens only once the call succeeded; a too-small reply buffer is E2BIG and the handle stays
        let mut r = Received::default();
        if let Some(ans) = answer {
            if ans.bytes.len() > recv.len() {
                self.st.borrow_mut().needed = ans.bytes.len();
                return Err(Error::TOO_BIG);
            }
            recv[..ans.bytes.len()].copy_from_slice(&ans.bytes);
            r.len = ans.bytes.len();
            r.handle = ans.handle.unwrap_or(0);
        }
        if let Some((h, want)) = moved {
            let mut s = self.st.borrow_mut();
            s.objs.remove(&h);
            s.moved.push((h, want));
        }
        Ok(r)
    }
}
