//! The kernel's side of the Ethernet channel (#770, #870), as cold code: the frame link service for the net system process
//! (`lichen_kcore::netlinksvc`, ids in `svc::netlink`) and the glue that moves frames between it and the C6 link session.
//!
//! - **Memory:** the service's queues (`RX_FRAMES` received and `TX_FRAMES` transmit frames, 64 KiB) live in one kernel PSRAM block taken the
//!   first time net-svc is running, never in SRAM. The block is zeroed by the allocator, and an all-zero `NetLinkSvc` is a fresh
//!   one (a kcore test pins that).
//! - **Who:** only the net process (`NET_PID`, the supervisor's role for service `NET`), whatever a manifest says.
//! - **When it carries frames:** the C6 link is up, the C6 offered the Ethernet channel (an older image does not) and the station
//!   is associated (`wifi::station_up`). Anything else is "link down" to net-svc, with the station's MAC kept.
//! - **Pace:** the link is polled every 10 ms when idle; while frames move it is polled at every serve pass for `HOT_MS` more.
use crate::c6::cold::wifi;
use crate::kprintln;
use core::sync::atomic::{AtomicU32, AtomicU8, AtomicUsize, Ordering::Relaxed};
use lichen_abi::err;
use lichen_abi::svc::id;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcOut, MSG_MAX};
use lichen_kcore::netlinksvc::{Host, NetLinkSvc, BLOCK, RX_FRAMES, TX_FRAMES};
use lichen_kcore::palloc::{Error, Kind, Life, Purpose, CACHED_BASE};
use lichen_link_host::Session;

/// The pid of net-svc's running life (the supervisor's role for service `NET`); 0: none.
pub static NET_PID: AtomicU32 = AtomicU32::new(0);

/// How long the link keeps being polled at full speed after a frame moved.
const HOT_MS: u32 = 50;
/// When (ms, wrapping) the hot window ends.
static HOT_UNTIL: AtomicU32 = AtomicU32::new(0);
/// The PSRAM block's cached address, 0 until taken.
static PTR: AtomicUsize = AtomicUsize::new(0);
/// net-svc's connection, plus one, when it is to be signalled (#986): `pump` sets it, the router's next poll takes it
/// (`prod::blk`), so that a poll without news does not enter cold code. 0: none.
pub static SIGNAL: AtomicU8 = AtomicU8::new(0);

struct IsNet;

impl Host for IsNet {
    fn is_net(&self, pid: u32) -> bool {
        pid != 0 && pid == NET_PID.load(Relaxed)
    }
}

type Svc = NetLinkSvc<IsNet, RX_FRAMES, TX_FRAMES>;
// the allocator hands out powers of two: one frame more would take twice the memory
const _: () = assert!(core::mem::size_of::<Svc>() <= BLOCK);

/// The service, taking its block on the first call. None: PSRAM is not ready, or has no room (net-svc sees EAGAIN and asks again).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn svc() -> Option<&'static mut Svc> {
    let mut p = PTR.load(Relaxed);
    if p == 0 {
        let size = core::mem::size_of::<Svc>();
        match crate::psram::alloc_kernel(Kind::Data, size, Purpose::KernelData, Life::Service) {
            Ok((_, b)) => {
                p = CACHED_BASE + b.off;
                PTR.store(p, Relaxed);
                kprintln!("netlink: frame queues in PSRAM, {size} bytes");
            }
            Err(Error::Dirty | Error::NotReady) => return None,
            Err(_) => {
                kprintln!("netlink: no PSRAM block, net-svc has no link");
                return None;
            }
        }
    }
    // SAFETY: `p` is a kernel block of at least `size_of::<Svc>()` bytes, zeroed by the allocator and held by nothing else; an
    // all-zero `Svc` is a fresh one (kcore netlinksvc test `an_all_zero_service_is_a_fresh_one`), the type has no invalid zero
    // pattern, and core 0 alone calls in here (one reference at a time).
    Some(unsafe { &mut *(p as *mut Svc) })
}

/// The service's side of `ColdBlk::call` for id `NETLINK`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn call(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize) -> SvcOut {
    if NET_PID.load(Relaxed) == 0 || c.pid != NET_PID.load(Relaxed) {
        return SvcOut::Fail(err::EPERM);
    }
    match svc() {
        Some(s) => s.call(id::NETLINK, c, buf, len, Moved::NONE, false),
        None => SvcOut::Fail(err::EAGAIN),
    }
}

/// A connection to the service ended.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn closed(c: &ConnInfo) {
    if PTR.load(Relaxed) != 0
        && let Some(s) = svc()
    {
        s.closed(id::NETLINK, c);
        // the number may be another connection's before the router polls
        if SIGNAL.load(Relaxed) == c.conn.wrapping_add(1) {
            SIGNAL.store(0, Relaxed);
        }
    }
}

/// Frames dropped for a full queue: `(from the C6, to the C6)`; `None` before net-svc first took the queues.
#[cfg(feature = "dev-wifi")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn drops() -> Option<(u32, u32)> {
    if PTR.load(Relaxed) == 0 {
        return None;
    }
    svc().map(|s| s.dropped())
}

/// Whether the link should be polled at full speed now.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn hot(now_ms: u32) -> bool {
    HOT_UNTIL.load(Relaxed).wrapping_sub(now_ms) < (1 << 31)
}

/// One serve pass after the session's poll: the link state to the service, one frame each way, and a signal to net-svc for what
/// is new.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn pump(s: &mut Session, now_ms: u32) {
    if NET_PID.load(Relaxed) == 0 {
        return;
    }
    let Some(svc) = svc() else { return };
    let up = s.is_up() && s.net_on() && wifi::station_up();
    svc.set_link_mac(up, wifi::station_mac());
    if up && move_frames(s, svc) {
        HOT_UNTIL.store(now_ms.wrapping_add(HOT_MS), Relaxed);
    }
    if let Some(conn) = svc.take_news() {
        SIGNAL.store(conn + 1, Relaxed);
    }
}

/// One frame each way, if there is one: whether any moved.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn move_frames(s: &mut Session, svc: &mut Svc) -> bool {
    let mut moved = false;
    if let Some(f) = s.net_take() {
        // a full queue drops the frame (counted by the service): the slot and its credit are free either way
        svc.deliver(f);
        s.net_release();
        moved = true;
    }
    if let Some(f) = svc.take_tx()
        && s.net_send(f).is_ok()
    {
        svc.tx_sent();
        moved = true;
    }
    moved
}
