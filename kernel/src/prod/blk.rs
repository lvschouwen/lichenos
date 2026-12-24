//! The resident side of the block service (#630): the shims the router, the serve loop and the supervisor call, and the one
//! KCOLD entry through which the card driver and the service logic (`prod::blkdrv`, cold code, #793) are reached. Nothing
//! here may be named like the cold modules: the linker globs of kernel/build.rs (`sdmmc`, `sdcard`, `blksvc`, `prod::blkdrv`)
//! must not match this module's functions, or a compiler that stopped inlining one would move it into KCOLD.
//!
//! The kernel window (#740) has no room for the driver otherwise: it is about 15 KB of text. The module exists only with the
//! `blk` feature (`prod/mod.rs`): prod's. Every other image has the stub and no card.
use super::blkdrv::{poll_driver, svc};
use super::{entropydrv, snddrv};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering::*};
use lichen_abi::err;
use lichen_abi::svc::id;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};

/// The pid of fs's running life (the supervisor's role for service `FS`); 0: none. Access is by this pid, never by a
/// process index, which a later process could take over.
pub(crate) static FS_PID: AtomicU32 = AtomicU32::new(0);
/// Its process index, for the allocator's book: whose data memory a run may name (#830). Counts only while `FS_PID` is set.
pub(super) static FS_INDEX: AtomicU8 = AtomicU8::new(0);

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

/// The card programs what it was sent, as far as the last look knows.
pub(super) fn programming() -> bool {
    CARD_BUSY.load(Relaxed)
}

/// The audio process: its pid (0: none runs) and process index (#874). The sound output serves this pid only and reads no
/// other process's memory; `process_ended` clears it.
pub(super) static AUDIO_PID: AtomicU32 = AtomicU32::new(0);
pub(super) static AUDIO_INDEX: AtomicU8 = AtomicU8::new(0);
/// The card programs what it was sent (`BlkSvc::busy`, #830), and whether this serve pass has looked at it already: the router
/// polls its services after every call as well, and each look is a command on the card's bus.
static CARD_BUSY: AtomicBool = AtomicBool::new(false);
static MAY_LOOK: AtomicBool = AtomicBool::new(false);

/// The connection the sound output wants signalled, plus one; 0: none.
static SND_SIGNAL: AtomicU8 = AtomicU8::new(0);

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

/// The sound output (#874): a call, a closed connection, and the end of the audio process (its index in `len`).
const OP_SND: u32 = 8;
const OP_SND_CLOSED: u32 = 9;
const OP_SND_ENDED: u32 = 10;
/// The sensor service (#771): a call, or with a null buffer the end of a connection.
const OP_SENSOR: u32 = 11;
/// The block service's held write (#830): the look at the card, whose answer goes to `out` as an `Option<SvcEvent>`, and the end of
/// the call that place `len` had held.
const OP_LOOK: u32 = 12;
const OP_CANCEL: u32 = 13;

crate::kcold_fn!(2, __kcold_entry_2, cold(op: u32, c: *const ConnInfo, buf: *mut [u8; MSG_MAX], len: usize, out: *mut SvcOut) -> () {
    // SAFETY: `ColdBlk` passes its own live arguments, valid for this call (null where the op has none); core 0 alone.
    unsafe {
        match op {
            OP_CALL => {
                *out = svc().call(id::BLK, &*c, &mut *buf, len, Moved::NONE, false);
                if svc().take_touched() {
                    FS_TOUCHED.store(true, Release);
                }
                CARD_BUSY.store(svc().busy(), Relaxed);
            }
            OP_LOOK => {
                svc().poll(&mut |_, e| *out.cast::<Option<SvcEvent>>() = Some(e));
                CARD_BUSY.store(svc().busy(), Relaxed);
            }
            OP_CANCEL => {
                svc().cancel(id::BLK, len);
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
            OP_SND => *out = snddrv::call(&*c, &mut *buf, len),
            OP_SND_CLOSED => snddrv::closed(&*c),
            OP_SND_ENDED => snddrv::ended(len),
            OP_SENSOR if buf.is_null() => super::sensors::closed(&*c),
            OP_SENSOR => *out = super::sensors::call(&*c, &mut *buf, len),
            _ => {
                poll_driver();
                entropydrv::poll();
                if let Some(conn) = snddrv::poll() {
                    SND_SIGNAL.store(conn + 1, Relaxed);
                }
            }
        }
    }
});

/// One serve pass: the card's next bring-up step when it is due (cold code; `NotReady` before the install: no card yet).
pub(super) fn poll() {
    MAY_LOOK.store(true, Relaxed);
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
            || service == id::SNDOUT
            || service == id::SENSOR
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
            id::SNDOUT => OP_SND,
            id::SENSOR => OP_SENSOR,
            id::NETLINK => OP_NETLINK,
            id::LORA => OP_LORA,
            _ => OP_CALL,
        };
        #[cfg(not(feature = "c6-mgr"))]
        let op = match s {
            id::ENTROPY => OP_ENTROPY,
            id::SNDOUT => OP_SND,
            id::SENSOR => OP_SENSOR,
            _ => OP_CALL,
        };
        let _ = cold(op, c, buf, len, &mut out);
        out
    }
    fn cancel(&mut self, s: u16, p: usize) -> Moved {
        if s == id::PROC {
            super::plaunch::cancel(p);
        } else if s == id::BLK {
            let _ = cold(OP_CANCEL, core::ptr::null(), core::ptr::null_mut(), p, core::ptr::null_mut());
        }
        Moved::NONE
    }
    fn closed(&mut self, s: u16, c: &ConnInfo) {
        if s == id::PROC {
            return;
        }
        if s == id::SENSOR {
            let _ = cold(OP_SENSOR, c, core::ptr::null_mut(), 0, core::ptr::null_mut());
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
        let op = if s == id::SNDOUT { OP_SND_CLOSED } else { OP_CLOSED };
        let _ = cold(op, c, core::ptr::null_mut(), 0, core::ptr::null_mut());
    }
    fn rejected(&mut self, _s: u16, _give: Moved) {}
    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        super::plaunch::poll(each);
        if CARD_BUSY.load(Relaxed) && MAY_LOOK.swap(false, Relaxed) {
            let mut e: Option<SvcEvent> = None;
            let _ = cold(OP_LOOK, core::ptr::null(), core::ptr::null_mut(), 0, (&raw mut e).cast());
            if let Some(e) = e {
                each(id::BLK, e);
            }
        }
        #[cfg(feature = "c6-mgr")]
        if let Some(conn) = crate::c6::cold::netlink::SIGNAL.swap(0, Relaxed).checked_sub(1) {
            each(id::NETLINK, SvcEvent::Signal { conn });
        }
        if let Some(conn) = SND_SIGNAL.swap(0, Relaxed).checked_sub(1) {
            each(id::SNDOUT, SvcEvent::Signal { conn });
        }
    }
}

/// The audio process (process `i`, pid `pid`) is bound and running: it, and only it, is served the sound output (#874).
pub(super) fn audio_started(i: usize, pid: u32) {
    AUDIO_INDEX.store(i as u8, Relaxed);
    AUDIO_PID.store(pid, Release);
}

/// Process `i` ended, whichever way. If it was the audio process, the sound output forgets its memory in this very step,
/// before its place can be given to anything else. The fs process loses the card and the right to name memory the same way.
pub(super) fn process_ended(i: usize) {
    if FS_INDEX.load(Relaxed) as usize == i {
        FS_PID.store(0, Release);
    }
    if AUDIO_PID.load(Acquire) != 0 && AUDIO_INDEX.load(Relaxed) as usize == i {
        AUDIO_PID.store(0, Release);
        let _ = cold(OP_SND_ENDED, core::ptr::null(), core::ptr::null_mut(), i, core::ptr::null_mut());
    }
}

/// The fs service's process (process `i`, pid `pid`) is bound and running.
pub(super) fn fs_started(i: usize, pid: u32) {
    FS_INDEX.store(i as u8, Relaxed);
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
