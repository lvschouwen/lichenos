//! The resident side of the block service (#630): the shims the router, the serve loop and the supervisor call, and the one
//! KCOLD entry through which the card driver and the service logic (`prod::blkdrv`, cold code, #793) are reached. Nothing
//! here may be named like the cold modules: the linker globs of kernel/build.rs (`sdmmc`, `sdcard`, `blksvc`, `prod::blkdrv`)
//! must not match this module's functions, or a compiler that stopped inlining one would move it into KCOLD.
//!
//! The kernel window (#740) has no room for the driver otherwise: it is about 15 KB of text. The module exists only with the
//! `blk` feature (`prod/mod.rs`): prod's. Every other image has the stub and no card.
use super::blkdrv::{poll_driver, svc};
use super::entropydrv;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering::*};
use lichen_abi::err;
use lichen_abi::svc::id;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};

/// The pid of fs's running life (the supervisor's role for service `FS`); 0: none. Access is by this pid, never by a
/// process index, which a later process could take over.
pub(crate) static FS_PID: AtomicU32 = AtomicU32::new(0);

/// fs's running life had a sector transfer on a ready card (`BlkSvc::take_touched`, #831): the supervisor takes it
/// (`fs_touched`) before it counts that life's end, so a crash after the medium is a storage failure.
static FS_TOUCHED: AtomicBool = AtomicBool::new(false);

/// The sync-before-power-off handshake (#631), `kcore::blksvc::Shutdown` as a byte: 0 none, 1 wanted, 2 synced. The
/// power-off sets it, fs answers through the block service.
pub(super) static SHUTDOWN: AtomicU8 = AtomicU8::new(0);

/// Ask fs to flush. False: no fs runs, so there is nothing to wait for.
pub(super) fn sync_ask() -> bool {
    let _ = SHUTDOWN.compare_exchange(0, 1, AcqRel, Acquire);
    FS_PID.load(Acquire) != 0
}

/// fs has flushed.
pub(super) fn synced() -> bool {
    SHUTDOWN.load(Acquire) == 2
}

/// What a cold entry call asks.
const OP_CALL: u32 = 0;
const OP_CLOSED: u32 = 1;
const OP_POLL: u32 = 2;
/// The entropy service's call (#773) rides the same KCOLD entry: one more op, no second trampoline.
const OP_ENTROPY: u32 = 3;
/// The Ethernet frame link (#770) rides it too: a call and a closed connection, one more op each (c6-mgr images).
#[cfg(feature = "c6-mgr")]
const OP_NETLINK: u32 = 4;
#[cfg(feature = "c6-mgr")]
const OP_NETLINK_CLOSED: u32 = 5;
/// The radio service (#637) rides it as well.
#[cfg(feature = "c6-mgr")]
const OP_LORA: u32 = 6;
#[cfg(feature = "c6-mgr")]
const OP_LORA_CLOSED: u32 = 7;

crate::kcold_fn!(2, __kcold_entry_2, cold(op: u32, c: *const ConnInfo, buf: *mut [u8; MSG_MAX], len: usize, out: *mut SvcOut) -> () {
    // SAFETY: `ColdBlk` passes its own live arguments, valid for this call (null where the op has none); core 0 alone.
    unsafe {
        match op {
            OP_CALL => {
                *out = svc().call(id::BLK, &*c, &mut *buf, len, Moved::NONE, false);
                if svc().take_touched() {
                    FS_TOUCHED.store(true, Release);
                }
            }
            OP_CLOSED => svc().closed(id::BLK, &*c),
            OP_ENTROPY => *out = entropydrv::svc().call(id::ENTROPY, &*c, &mut *buf, len, Moved::NONE, false),
            #[cfg(feature = "c6-mgr")]
            OP_NETLINK => *out = crate::c6::cold::netlink::call(&*c, &mut *buf, len),
            #[cfg(feature = "c6-mgr")]
            OP_NETLINK_CLOSED => crate::c6::cold::netlink::closed(&*c),
            #[cfg(feature = "c6-mgr")]
            OP_LORA => *out = crate::c6::cold::lora::call(&*c, &mut *buf, len),
            #[cfg(feature = "c6-mgr")]
            OP_LORA_CLOSED => crate::c6::cold::lora::closed(&*c),
            _ => {
                poll_driver();
                entropydrv::poll();
            }
        }
    }
});

/// One serve pass: the card's next bring-up step when it is due (cold code; `NotReady` before the install: no card yet).
pub(super) fn poll() {
    let _ = cold(OP_POLL, core::ptr::null(), core::ptr::null_mut(), 0, core::ptr::null_mut());
}

/// The block service for the router's table: a resident shell over the cold entries.
pub struct ColdBlk;

pub fn new() -> ColdBlk {
    ColdBlk
}

impl Services for ColdBlk {
    fn exists(&self, service: u16) -> bool {
        service == id::BLK
            || service == id::ENTROPY
            || (cfg!(feature = "c6-mgr") && (service == id::NETLINK || service == id::LORA))
            || (service == id::PROC && super::plaunch::exists())
    }
    fn call(
        &mut self,
        s: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        // the proc service shares this type (#841): one in-kernel service type, no extra nesting in the router
        if s == id::PROC {
            return super::plaunch::call(c, buf, len, moved, oneway);
        }
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        let mut out = SvcOut::Fail(err::ENODEV);
        // not installed (a load-ram boot, a refused blob): no card to serve
        #[cfg(feature = "c6-mgr")]
        let op = match s {
            id::ENTROPY => OP_ENTROPY,
            id::NETLINK => OP_NETLINK,
            id::LORA => OP_LORA,
            _ => OP_CALL,
        };
        #[cfg(not(feature = "c6-mgr"))]
        let op = if s == id::ENTROPY { OP_ENTROPY } else { OP_CALL };
        let _ = cold(op, c, buf, len, &mut out);
        out
    }
    fn cancel(&mut self, s: u16, p: usize) -> Moved {
        if s == id::PROC {
            super::plaunch::cancel(p);
        }
        Moved::NONE
    }
    fn closed(&mut self, s: u16, c: &ConnInfo) {
        if s == id::PROC {
            return;
        }
        #[cfg(feature = "c6-mgr")]
        if s == id::NETLINK {
            let _ = cold(OP_NETLINK_CLOSED, c, core::ptr::null_mut(), 0, core::ptr::null_mut());
            return;
        }
        #[cfg(feature = "c6-mgr")]
        if s == id::LORA {
            let _ = cold(OP_LORA_CLOSED, c, core::ptr::null_mut(), 0, core::ptr::null_mut());
            return;
        }
        let _ = cold(OP_CLOSED, c, core::ptr::null_mut(), 0, core::ptr::null_mut());
    }
    fn rejected(&mut self, _s: u16, _give: Moved) {}
    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        super::plaunch::poll(each);
    }
}

/// The fs service's process (pid `pid`) is bound and running.
pub(super) fn fs_started(pid: u32) {
    FS_PID.store(pid, Release);
}

/// fs ended: restarting, or for good. Its pid has no access any more; what it staged is dropped with its connection.
pub(super) fn fs_ended() {
    FS_PID.store(0, Release);
}

/// Whether fs reached the medium since the last call; clears it.
pub(super) fn fs_touched() -> bool {
    FS_TOUCHED.swap(false, AcqRel)
}

/// The rng system process (pid `pid`) is bound and running: it, and only it, may read the entropy source (#773).
pub(super) fn rng_started(pid: u32) {
    entropydrv::RNG_PID.store(pid, Release);
}

/// rng ended: its pid has no access any more.
pub(super) fn rng_ended() {
    entropydrv::RNG_PID.store(0, Release);
}

/// The net system process (pid `pid`) is bound and running: it, and only it, is served the frame link (#770).
#[cfg(feature = "c6-mgr")]
pub(super) fn net_started(pid: u32) {
    crate::c6::cold::netlink::NET_PID.store(pid, Release);
}

/// net ended: its pid has no access any more.
#[cfg(feature = "c6-mgr")]
pub(super) fn net_ended() {
    crate::c6::cold::netlink::NET_PID.store(0, Release);
}
