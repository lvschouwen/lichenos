//! The net system service (#770, ADR-001 option D): TCP/UDP sockets and DNS over IPv4 and IPv6 as a U-mode process the
//! kernel starts from the slot's bundle. The logic is `lichen_net` (smoltcp behind `KernelLink`, and `Server` for the socket
//! ABI, `svc::net`), host-tested end to end over the kernel's real frame service (`kcore::netlinksvc`); this file is the
//! machine glue: the IPC syscalls for the serve loop and for the calls to the kernel's frame service (`svc::netlink`).
//!
//! - **Memory.** Everything that scales lives in the heap block the manifest's `heap_max` earns (`manifest::service_heap_block`,
//!   256 KiB): the socket buffers, smoltcp's socket slots, the stack's state, and this process's stack, which moves to the
//!   bottom of the block (the 8 KiB data place is too small for smoltcp's): below the block nothing is granted, so a stack that
//!   runs over faults instead of writing over the sockets (#978). Nothing is allocated after
//!   start; a start that cannot get its block ends the process, and the supervisor's backoff takes it from there.
//! - **Frames** come only from the kernel's frame service, in parts through IPC; no MMIO, no DMA. The station MAC is the C6's own,
//!   as the frame service reports it; nothing is configured here.
//! - **Clients** are told apart by the kernel-attested pid and capabilities, never by anything in a message; a client that
//!   goes away (PEER_CLOSED) loses every socket.
//! - **Signals** (#766): when a socket, a lookup or the network changed, the service raises the bit the client bound to its
//!   connection (EP_SIGNAL); the client then asks. Which changes count is `lichen_net`'s `ready`.
//! - **One sleep** (#986): a request, a frame and a change of the link end it, and else the stack's next timer (`sleep_ms`, a second
//!   at most). An idle network wakes the service about once a second, and a frame is read when it is there.
//! - It stays up with no link, no frame service and no random service: requests are answered ENETDOWN until the stack exists,
//!   so the health window (#783) sees a running service whatever the radio does.
#![no_std]
#![no_main]

use abi::kobj::{recv, IpcDesc};
use abi::msg::{self, Header, MSG_MAX};
use abi::svc::system::{self, ClockState, SyncOutcome, TimeSource};
use abi::svc::{id, rng};
use core::cell::Cell;
use lichen_abi as abi;
use lichen_net::sntp::schedule::Outcome;
use lichen_net::sntp::Wall;
use lichen_net::{
    empty_slots, Aux, Class, Config, KernelLink, NetStack, Quota, Server, Slots, SyncEvent, TimeSync, Transport,
    V4Mode, IDLE_MS, REST_MS,
};

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

const CLASS: Class = Class::STANDARD;
/// Must equal build.rs's HEAP_MAX, the manifest's grant.
const HEAP_MAX: usize = CLASS.heap_grant(lichen_net::SERVICE_OVERHEAD);
const _: () = assert!(HEAP_MAX == 176_128 + 65_536, "build.rs and the class disagree");
/// The block the kernel gives for that grant: a power of two (`manifest::service_heap_block`).
const BLOCK: usize = HEAP_MAX.next_power_of_two();
/// This process's stack, at the bottom of the block.
const STACK: usize = 32 * 1024;
/// What each client may hold: sockets, buffer bytes (a TCP socket of the class costs 2 x its buffer), lookups.
const QUOTA: Quota = Quota { sockets: 4, bytes: 4 * (CLASS.tcp_rx + CLASS.tcp_tx) as u32, dns: 2 };

/// How long one call to the kernel's frame service may take (it answers at once from its queues).
const LINK_TIMEOUT_US: usize = 200_000;
/// The notification's bits: a request or a notice waits; the kernel has a frame, or the link changed.
const CLIENTS: usize = 0;
const LINK: usize = 1;
/// How long the loop stays in IPC_RECV after a request. An app that moves data asks again at once, and then a request costs
/// one system call and not three; a frame that comes meanwhile waits this long at most.
const LINGER_US: usize = 1_000;
/// IPC_REPLY attempts while core 1's mailbox to the router is full.
const REPLY_TRIES: usize = 8;

/// IPC syscalls take the descriptor by pointer in a1 (a0 for REPLY).
fn ipc(nr: usize, a0: usize, d: &mut IpcDesc, timeout: usize) -> isize {
    let mut raw = [0u8; IpcDesc::SIZE];
    if d.encode(&mut raw).is_err() {
        return abi::err::EINVAL;
    }
    let p = raw.as_mut_ptr() as usize;
    let r = if nr == abi::sys::IPC_REPLY { abi::syscall(nr, p, 0, 0) } else { abi::syscall(nr, a0, p, timeout) };
    d.decode_out(&raw);
    r
}

/// The calls to a kernel service by id: connected on first use and again after the connection died.
struct Wire {
    service: u16,
    /// The notification the service raises `LINK` of when it has something; 0: none.
    notify: usize,
    ep: Cell<usize>,
}

impl Wire {
    const fn new(service: u16) -> Self {
        Wire { service, notify: 0, ep: Cell::new(0) }
    }

    const fn signalled(service: u16, notify: usize) -> Self {
        Wire { service, notify, ep: Cell::new(0) }
    }

    fn call(&self, req: &[u8], rep: &mut [u8; MSG_MAX], timeout: usize) -> Result<usize, isize> {
        if self.ep.get() == 0 {
            let bit = if self.notify == 0 { 0 } else { LINK };
            let h = abi::syscall(abi::sys::SVC_CONNECT, self.service as usize, self.notify, bit);
            if h <= 0 {
                return Err(if h < 0 { h } else { abi::err::ENODEV });
            }
            self.ep.set(h as usize);
        }
        let mut d = IpcDesc {
            send_ptr: req.as_ptr() as u32,
            send_len: req.len() as u32,
            recv_ptr: rep.as_mut_ptr() as u32,
            recv_cap: rep.len() as u32,
            ..IpcDesc::default()
        };
        match ipc(abi::sys::IPC_CALL, self.ep.get(), &mut d, timeout) {
            0 => Ok(d.out_len as usize),
            // the service answered with an error: the connection is fine
            e if abi::err::is_code(e) && e != abi::err::EPIPE && e != abi::err::EBADF && e != abi::err::EREVOKED => {
                Err(e)
            }
            e => {
                // the connection is dead: drop it, connect again next time
                abi::handle_close(self.ep.get());
                self.ep.set(0);
                Err(e)
            }
        }
    }
}

/// Where the loop sleeps (#986): the clients' endpoint and the kernel's frame service are two bits of one notification
/// (EP_BIND, SVC_CONNECT), so a frame ends the sleep as a request does.
struct Inbox {
    recv: usize,
    notify: usize,
    /// The endpoint may hold something. It signals once until the next receive, so it is emptied before the sleep.
    maybe: bool,
    /// How long that receive may block: `LINGER_US` right after a request, else it only looks.
    linger: usize,
}

impl Inbox {
    /// Without a notification the service could not sleep: the process ends, and the supervisor starts it again.
    fn new(recv: usize) -> Self {
        let notify = abi::syscall(abi::sys::NOTIFY_CREATE, 0, 0, 0);
        if notify <= 0 || abi::syscall(abi::sys::EP_BIND, recv, notify as usize, CLIENTS) < 0 {
            abi::write("net-svc: nothing to wait on\n");
            abi::exit(abi::err::ENOMEM)
        }
        Inbox { recv, notify: notify as usize, maybe: true, linger: 0 }
    }

    /// True: a message or a notice is in `d`. False: a frame or a change of the link came, or `sleep_ms` passed.
    fn next(&mut self, d: &mut IpcDesc, sleep_ms: u64) -> bool {
        loop {
            if self.maybe {
                if ipc(abi::sys::IPC_RECV, self.recv, d, self.linger) == 0 {
                    self.linger = if d.out_flags & recv::PEER_CLOSED == 0 { LINGER_US } else { 0 };
                    return true;
                }
                (self.maybe, self.linger) = (false, 0);
            }
            let bits = match abi::syscall(abi::sys::EVENT_WAIT, self.notify, sleep_ms as usize * 1000, 0) {
                abi::err::ETIMEDOUT => 0,
                e if e < 0 => abi::exit(e),
                bits => bits as usize,
            };
            self.maybe = bits & 1 << CLIENTS != 0;
            // the frames first: what a client asks for may be in them
            if !self.maybe || bits & 1 << LINK != 0 {
                return false;
            }
        }
    }
}

struct Frames(Wire);

impl Transport for Frames {
    fn call(&mut self, req: &[u8], rep: &mut [u8; MSG_MAX]) -> Result<usize, isize> {
        self.0.call(req, rep, LINK_TIMEOUT_US)
    }
}

fn now_ms() -> u64 {
    abi::time_mono().map_or(0, |us| us / 1000)
}

/// Eight bytes from the random service for the stack's sequence numbers and ephemeral ports; the clock when it has none yet
/// (a connect's initial sequence number is then guessable, which the log says once).
fn seed() -> u64 {
    let w = Wire::new(id::RNG);
    for _ in 0..20 {
        let mut b = [0u8; MSG_MAX];
        let mut req = [0u8; MSG_MAX];
        if let Ok(n) = msg::encode(&rng::Request::Bytes { len: 8 }, 1, &mut req)
            && let Ok(got) = w.call(&req[..n], &mut b, 500_000)
            && let Some((_, Ok(rng::Reply::Bytes { data }))) =
                b.get(..got).and_then(|m| msg::decode::<rng::Reply>(m).ok())
            && let Ok(a) = <[u8; 8]>::try_from(data)
        {
            return u64::from_le_bytes(a);
        }
        abi::yield_now();
    }
    abi::write("net-svc: no random seed yet, sequence numbers are weak\n");
    abi::time_mono().unwrap_or(1) ^ 0x9E37_79B9_7F4A_7C15
}

/// Eight random bytes from the random service for one SNTP request's nonce; `None` when it does not answer (nothing is sent then).
fn random_u64(w: &Wire) -> Option<u64> {
    let mut req = [0u8; MSG_MAX];
    let n = msg::encode(&rng::Request::Bytes { len: 8 }, 1, &mut req).ok()?;
    let mut b = [0u8; MSG_MAX];
    let got = w.call(&req[..n], &mut b, 500_000).ok()?;
    let r = match b.get(..got).and_then(|m| msg::decode::<rng::Reply>(m).ok()) {
        Some((_, Ok(rng::Reply::Bytes { data }))) => <[u8; 8]>::try_from(data).ok().map(u64::from_le_bytes),
        _ => None,
    };
    abi::wipe(&mut b);
    r
}

/// One request to the system service; its reply is decoded by `f` while the buffer lives.
fn system_call<T>(w: &Wire, r: &system::Request, f: impl FnOnce(system::Reply) -> Option<T>) -> Option<T> {
    let mut req = [0u8; MSG_MAX];
    let n = msg::encode(r, 1, &mut req).ok()?;
    let mut b = [0u8; MSG_MAX];
    let got = w.call(&req[..n], &mut b, 500_000).ok()?;
    match b.get(..got).and_then(|m| msg::decode::<system::Reply>(m).ok()) {
        Some((_, Ok(rep))) => f(rep),
        _ => None,
    }
}

/// The clock as the system service reads it.
fn wall(w: &Wire) -> Option<Wall> {
    system_call(w, &system::Request::TimeGet, |r| match r {
        system::Reply::Time(t) => {
            Some(Wall { known: t.state != ClockState::Unknown, utc_us: t.utc_us, uncertainty_us: t.uncertainty_us })
        }
        _ => None,
    })
}

fn set_clock(w: &Wire, utc_us: u64, uncertainty_us: u64) -> bool {
    let r = system::Request::TimeSet { utc_us, source: TimeSource::Network, uncertainty_us };
    system_call(w, &r, |r| matches!(r, system::Reply::TimeSet(_)).then_some(())).is_some()
}

/// Tells the system service how an attempt ended, for Status.
fn report(w: &Wire, o: Outcome) {
    let report = match o {
        Outcome::None => return,
        Outcome::Set => SyncOutcome::Set,
        Outcome::Kept => SyncOutcome::Kept,
        Outcome::NoNetwork => SyncOutcome::NoNetwork,
        Outcome::Failed => SyncOutcome::Failed,
        Outcome::Kod => SyncOutcome::Kod,
    };
    let _ = system_call(w, &system::Request::TimeSync { report }, |_| Some(()));
}

fn align_up(n: usize, to: usize) -> usize {
    n.div_ceil(to) * to
}

/// IPC_REPLY, tried again while core 1's mailbox to the router is full.
fn reply(r: &mut IpcDesc) {
    for _ in 0..REPLY_TRIES {
        if ipc(abi::sys::IPC_REPLY, 0, r, 0) != abi::err::EAGAIN {
            return;
        }
        abi::yield_now();
    }
}

// only until `app_main` moves to the stack in the heap block (tools/image_stack.py)
lichen_abi::stack!(1024);

#[unsafe(no_mangle)]
pub extern "C" fn app_main(recv_handle: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("net-svc: up\n");
    // the whole block: the kernel hands out exactly BLOCK bytes (SBRK runs to its end), at its base
    let base = abi::sbrk(BLOCK as isize);
    if base < 0 {
        abi::write("net-svc: no heap block\n");
        return abi::err::ENOMEM;
    }
    let top = base as usize + STACK;
    // SAFETY: switches to a stack in the block's lowest STACK bytes, which `run` never touches as heap (it uses
    // [base + STACK, base + BLOCK)); the process has one thread and never returns here.
    unsafe {
        core::arch::asm!(
            "mv sp, {top}",
            "call {run}",
            top = in(reg) top,
            run = sym run,
            in("a0") base as usize,
            in("a1") recv_handle,
            options(noreturn)
        )
    }
}

/// Lays the stack out in the heap block and serves forever.
extern "C" fn run(base: usize, recv_handle: usize) -> ! {
    let seed = seed();
    let mut inbox = Inbox::new(recv_handle);
    let mut link = KernelLink::new(Frames(Wire::signalled(id::NETLINK, inbox.notify)));
    let mut server = Server::new(QUOTA);
    // the station's MAC comes with the first status; until then requests are answered ENETDOWN
    let mac = loop {
        link.refresh();
        if link.mac() != [0; 6] {
            break link.mac();
        }
        refuse_next(&mut inbox, &mut server);
    };
    let net = lay_out(base, link, mac, seed);
    if TimeSync::register(net).is_err() {
        abi::write("net-svc: no time sync slot\n");
    }
    abi::write("net-svc: stack up\n");
    serve_forever(net, &mut server, &mut inbox)
}

/// Builds the stack in the heap block. Not inlined, nor is `put`: what they move by value (25 KB together) must not stay in
/// the frame of `run`, below which the service works for the rest of its life.
#[inline(never)]
fn lay_out(
    base: usize,
    link: KernelLink<Frames>,
    mac: [u8; 6],
    seed: u64,
) -> &'static mut NetStack<'static, KernelLink<Frames>> {
    let class = CLASS;
    let slots_at = align_up(base + STACK, 16);
    let aux_at = align_up(slots_at + core::mem::size_of::<Slots<'static>>(), 16);
    let net_at = align_up(aux_at + core::mem::size_of::<Aux>(), 16);
    let arena_at = align_up(net_at + core::mem::size_of::<NetStack<'static, KernelLink<Frames>>>(), 16);
    assert!(arena_at + class.arena_bytes() <= base + BLOCK, "the class does not fit the block");
    let mut cfg = Config::new(mac, seed);
    // dev only (#770): `LICHEN_NET_V6_ONLY=1 ./build.sh esp32p4 sys-dev-net` leaves IPv4 off (no DHCPv4, no address), so a
    // bench can prove an IPv6-only network (DNS from RDNSS); build.sh refuses the variable for any other profile
    cfg.ipv4 = if option_env!("LICHEN_NET_V6_ONLY") == Some("1") { V4Mode::Off } else { V4Mode::Dhcp };
    // SAFETY: the regions are inside the heap block (checked above), aligned, disjoint and zeroed by the kernel; each
    // is written once before any reference to it exists and lives as long as the process (`run` never returns).
    unsafe {
        let slots = put(slots_at, empty_slots);
        let aux = put(aux_at, Aux::new);
        let arena = core::slice::from_raw_parts_mut(arena_at as *mut u8, class.arena_bytes());
        put(net_at, || match NetStack::new(link, cfg, class, arena, aux, &mut slots[..]) {
            Ok(s) => s,
            Err(_) => {
                abi::write("net-svc: stack does not fit\n");
                abi::exit(abi::err::ENOMEM)
            }
        })
    }
}

/// Writes what `make` makes at `at`.
///
/// # Safety
/// `at` is aligned for a `T`, and its bytes are this process's, valid for as long as it lives and used by nothing else.
#[inline(never)]
unsafe fn put<T>(at: usize, make: impl FnOnce() -> T) -> &'static mut T {
    let p = at as *mut T;
    // SAFETY: the caller's promise; the value is written before the one reference to it is made.
    unsafe {
        p.write(make());
        &mut *p
    }
}

/// Waits for a request, or for the kernel to know the station's address. With no stack yet every request is answered
/// ENETDOWN, and `server` remembers who asked: that client may wait for the signal that the network is there.
fn refuse_next(inbox: &mut Inbox, server: &mut Server) {
    let mut buf = [0u8; MSG_MAX];
    let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
    if inbox.next(&mut d, IDLE_MS) {
        if d.out_flags & recv::PEER_CLOSED != 0 {
            return server.forget(d.out_badge);
        }
        if d.out_handle != 0 {
            // as in `serve_forever`: a request carries no handle
            abi::handle_close(d.out_handle as usize);
        }
        server.heard(d.out_badge, d.out_pid);
        refuse(&d, &mut buf, abi::err::ENETDOWN);
    }
}

fn serve_forever(net: &mut NetStack<'static, KernelLink<Frames>>, server: &mut Server, inbox: &mut Inbox) -> ! {
    let mut buf = [0u8; MSG_MAX];
    let (rng_wire, sys_wire) = (Wire::new(id::RNG), Wire::new(id::SYSTEM));
    let mut sync = TimeSync::new();
    loop {
        let again = net.dev_link().refresh();
        net.poll(now_ms());
        // what the poll changed is told here, at one place in the loop: at most one call per client and pass (#766)
        server.signal(net, |badge| abi::syscall(abi::sys::EP_SIGNAL, inbox.recv, badge as usize, 0));
        if let Some(ev) = sync.poll(net, now_ms(), &mut || random_u64(&rng_wire), &mut || wall(&sys_wire)) {
            apply(&mut sync, &sys_wire, ev);
        }
        let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
        // soon again: the link was down unseen, or the kernel had no room to signal a client
        let sleep = if again || server.owes() { REST_MS } else { net.sleep_ms(now_ms()) };
        if !inbox.next(&mut d, sleep) {
            continue;
        }
        if d.out_flags & recv::PEER_CLOSED != 0 {
            server.closed(net, d.out_badge, d.out_pid);
            continue;
        }
        if d.out_handle != 0 {
            // a request carries no handle: close what came, so a client cannot fill this table
            abi::handle_close(d.out_handle as usize);
            server.heard(d.out_badge, d.out_pid);
            refuse(&d, &mut buf, abi::err::EINVAL);
            continue;
        }
        if d.out_reply == 0 {
            continue;
        }
        net.at(now_ms());
        let req_len = d.out_len as usize;
        let mut out = [0u8; MSG_MAX];
        let n = match buf.get(..req_len) {
            Some(req) => server.serve(net, d.out_badge, d.out_pid, d.out_caps, req, &mut out),
            None => None,
        };
        let n = n.unwrap_or_else(|| error(&mut out, &buf, req_len, abi::err::EPROTO));
        let mut r =
            IpcDesc { send_ptr: out.as_ptr() as u32, send_len: n as u32, reply: d.out_reply, ..IpcDesc::default() };
        reply(&mut r);
        // no payload outlives its answer
        abi::wipe(&mut out);
        abi::wipe(&mut buf);
    }
}

/// What the time sync decided: set the clock (the outcome is then reported as a success only if the call worked) or just
/// report how the attempt ended.
fn apply(sync: &mut TimeSync, sys: &Wire, ev: SyncEvent) {
    match ev {
        SyncEvent::Set { utc_us, uncertainty_us } => {
            if set_clock(sys, utc_us, uncertainty_us) {
                sync.applied(now_ms());
                report(sys, Outcome::Set);
                abi::write("net-svc: clock set from the network\n");
            } else if let SyncEvent::Done(o) = sync.failed_to_set(now_ms()) {
                report(sys, o);
            }
        }
        SyncEvent::Done(o) => report(sys, o),
    }
}

/// An error reply for the request in `req[..len]` into `out`; 0 when its header does not even parse.
fn error(out: &mut [u8; MSG_MAX], req: &[u8; MSG_MAX], len: usize, code: isize) -> usize {
    match req.get(..len).and_then(|m| Header::peek(m).ok()) {
        Some(h) => msg::encode_error(&h, code, out).unwrap_or(0),
        None => 0,
    }
}

fn refuse(d: &IpcDesc, buf: &mut [u8; MSG_MAX], code: isize) {
    if d.out_reply == 0 {
        return;
    }
    let mut out = [0u8; MSG_MAX];
    let n = error(&mut out, buf, d.out_len as usize, code);
    let mut r = IpcDesc { send_ptr: out.as_ptr() as u32, send_len: n as u32, reply: d.out_reply, ..IpcDesc::default() };
    reply(&mut r);
}
