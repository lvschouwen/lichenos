//! The SD card and the block service on core 0 (#630). `poll` runs once per serve pass: it claims the SDMMC host (once per
//! boot), powers the card (VO4), routes slot 0's pads and brings the card up one bounded step per pass
//! (`sdcard::Probe`), so the serve loop never waits through ACMD41. No card is a state (`State::Absent`), probed again every
//! `RETRY_MS`; it is never a fault, and nothing in the boot or in GOOD waits for it.
//!
//! The block service (`lichen_kcore::blksvc`, one instance in the router's service table) answers the fs system process
//! only. Its transfers go through `BOUNCE`, 512 bytes of kernel .bss checked by the DMA map (internal RAM, never PSRAM:
//! #121), and `TABLE`, the host's descriptor table (64 bytes); `STAGE` is the sector the parts of one request build up
//! or are served from. A card that kept failing is `Failed` until fs asks for a reset (`Host::reprobe`): the card is
//! probed again from CMD0 and comes back as a new generation.
//!
//! One transfer is bounded by the host core's own deadlines (platform `sdmmc`: a command 50 ms, a data phase at least 250
//! ms, a busy wait 500 ms), so a card that stops answering stalls core 0's serve loop for at most about 0.8 s per
//! transfer, and the service gives the card up after `FAULT_LIMIT` such faults in a row.
//!
//! The c6-dev image skips all of it: its `c6 sdio` command claims the same host for slot 1 (#722), and the host is one
//! claim per boot (sharing it between the two slots is #636's).
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw::{dma::KernelBuf, sdcard, sdmmc};
use core::sync::atomic::{AtomicU32, Ordering::*};
use lichen_abi::err;
use lichen_abi::svc::blk::{Info, State, SECTOR};
use lichen_abi::svc::id;
use lichen_kcore::blksvc::{BlkSvc, Host, IoError};
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};

/// A card that is absent or failed to come up is probed again this often.
const RETRY_MS: u64 = 2_000;

#[repr(C, align(64))]
struct Table([u8; sdmmc::TABLE_BYTES as usize]);
#[repr(C, align(64))]
struct Bounce([u8; sdcard::BLOCK as usize]);
const _: () = assert!(
    sdmmc::DMA_ALIGN == 64 && sdcard::BLOCK.is_multiple_of(sdmmc::DMA_ALIGN) && sdcard::BLOCK as usize == SECTOR
);

static TABLE: Global<Table> = Global::new(Table([0; sdmmc::TABLE_BYTES as usize]));
static BOUNCE: Global<Bounce> = Global::new(Bounce([0; sdcard::BLOCK as usize]));
/// The sector the service stages (not DMA: the driver copies between it and `BOUNCE`).
static STAGE: Global<[u8; SECTOR]> = Global::new([0; SECTOR]);

/// The pid of fs's running life (the supervisor's role for service `FS`); 0: none. Access is by this pid, never by a
/// process index, which a later process could take over.
static FS_PID: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Not started, or waiting for `next` to probe again.
    Idle,
    Probing(sdcard::Probe),
    Up(sdcard::Card),
    /// The card kept failing transfers: nothing until fs asks for a reset.
    Failed,
    /// The host could not be claimed or is dead: nothing more this boot (reported as no card).
    Off,
}

/// How the last probe ended, for the state an idle driver reports.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    None,
    Absent,
    Unusable,
}

struct Driver {
    host: Option<sdmmc::Host<sdmmc::Mmio>>,
    bounce: Option<KernelBuf>,
    phase: Phase,
    last: Last,
    /// `timebase::now_us` at which the next step may run.
    next: u64,
    sectors: u64,
    write_protected: bool,
    /// Bumped each time a card comes up.
    generation: u32,
    /// The last failure logged, so a card that stays out is logged once, not every retry.
    logged: Option<sdcard::Error>,
}

/// In .bss until first use (`drv`): `Driver`'s const form is not all zero bytes, and a static of it would take 152 B of the
/// loaded image (#777's window edge).
static DRV: Global<core::mem::MaybeUninit<Driver>> = Global::new(core::mem::MaybeUninit::uninit());
static DRV_SET: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The driver's state. Core 0's serve loop only, outside any trap; every caller ends its borrow before the next (`poll`
/// does not call into the service, and the service's calls into `Board` are sequential).
fn drv() -> &'static mut Driver {
    // SAFETY: see above; the cell is written once, at the first use, before it is read.
    unsafe {
        let d = DRV.get();
        if !DRV_SET.load(Relaxed) {
            d.write(Driver {
                host: None,
                bounce: None,
                phase: Phase::Idle,
                last: Last::None,
                next: 0,
                sectors: 0,
                write_protected: false,
                generation: 0,
                logged: None,
            });
            DRV_SET.store(true, Relaxed);
        }
        d.assume_init_mut()
    }
}

/// One serve pass of the driver: the next bring-up step when it is due.
fn poll_driver() {
    let d = drv();
    let now = crate::timebase::now_us();
    if now < d.next {
        return;
    }
    match d.phase {
        Phase::Idle => {
            if d.host.is_none() && !claim(d) {
                d.phase = Phase::Off;
                return;
            }
            d.phase = Phase::Probing(sdcard::Probe::new());
            step(d, now);
        }
        Phase::Probing(_) => step(d, now),
        Phase::Up(_) | Phase::Failed | Phase::Off => {}
    }
}

/// Claim the host on `TABLE`, check `BOUNCE` against the DMA map, power the card and route its pads. False (logged)
/// when any of it fails: the card stays off this boot.
fn claim(d: &mut Driver) -> bool {
    let map = crate::dma::map();
    // SAFETY: only the statics' addresses are taken; the DMA map checks both lie in kernel RAM outside every process.
    let (t, b) = unsafe { (TABLE.get() as *mut Table as u32, BOUNCE.get() as *mut Bounce as u32) };
    let (Ok(table), Ok(bounce)) =
        (map.buf(t, sdmmc::TABLE_BYTES, sdmmc::DMA_ALIGN), map.buf(b, sdcard::BLOCK, sdmmc::DMA_ALIGN))
    else {
        off(1);
        return false;
    };
    // SAFETY: core 0's serve loop, outside any trap handler; nothing else drives the SDMMC in this image (c6-dev,
    // whose `c6 sdio` claims it, never gets here).
    match unsafe { sdmmc::claim(table) } {
        Some(Ok(h)) => d.host = Some(h),
        Some(Err(e)) => {
            let _ = e;
            off(2);
            return false;
        }
        None => {
            off(3);
            return false;
        }
    }
    d.bounce = Some(bounce);
    if let Err(e) = sdcard::route_pins() {
        let _ = e;
        off(4);
        return false;
    }
    let mut wait = |us: u32| {
        let end = crate::timebase::now_us() + us as u64;
        while crate::timebase::now_us() < end {}
    };
    // SAFETY: core 0, once per boot (the host claim above succeeds once), before slot 0 carries a command to a
    // powered card.
    let switched = unsafe { sdcard::vo4::on(&mut wait) };
    let _ = switched;
    d.next = crate::timebase::now_us() + sdcard::POWER_UP_US as u64;
    true
}

/// One probe step, and what follows from it.
fn step(d: &mut Driver, now: u64) {
    let (Phase::Probing(mut p), Some(h)) = (d.phase, d.host.as_mut()) else { return };
    let s = p.step(h);
    match s {
        sdcard::Step::Wait(us) => {
            d.phase = Phase::Probing(p);
            d.next = now + us as u64;
        }
        sdcard::Step::Ready(c) => {
            d.phase = Phase::Up(c);
            d.logged = None;
            d.generation = d.generation.wrapping_add(1).max(1);
            d.sectors = c.sectors;
            d.write_protected = c.write_protected;
            // no log line: the read-only data of this line is not affordable in the loaded image, and fs-svc prints the card's
            // sectors, generation and write protection as it sees them
        }
        sdcard::Step::Failed(e) => {
            if h.is_dead() {
                off(10 + code(e));
                d.phase = Phase::Off;
                return;
            }
            if d.logged != Some(e) {
                match e {
                    sdcard::Error::Absent => kprintln!("blk: no card"),
                    _ => kprintln!("blk: unusable {}", code(e)),
                }
                d.logged = Some(e);
            }
            d.last = if e == sdcard::Error::Absent { Last::Absent } else { Last::Unusable };
            d.phase = Phase::Idle;
            d.next = now + RETRY_MS * 1000;
        }
    }
}

/// The card stays off this boot: one line, the reason a number (1 DMA buffer, 2 host init, 3 host claimed, 4 pads, 10 + `code` the
/// host died).
fn off(why: u32) {
    kprintln!("blk: off {why}");
}

/// A card error as a small number for the log (the error's own Debug text costs its variant names in the loaded image's
/// read-only data, which the window cannot spare): 1 no card, 2 unusable, 3 not ready, 4 status bits, 5 CSD, 6 range, 7 host.
fn code(e: sdcard::Error) -> u32 {
    match e {
        sdcard::Error::Absent => 1,
        sdcard::Error::Unusable => 2,
        sdcard::Error::NotReady => 3,
        sdcard::Error::Status(_) => 4,
        sdcard::Error::Csd => 5,
        sdcard::Error::Range => 6,
        sdcard::Error::Host(_) => 7,
    }
}

/// The machine behind the service (a zero-sized handle: the state is `DRV` and the statics).
pub struct Board;

impl Host for Board {
    fn is_fs(&self, pid: u32) -> bool {
        pid != 0 && pid == FS_PID.load(Acquire)
    }
    fn card(&self) -> Info {
        let d = drv();
        let state = match d.phase {
            Phase::Up(_) => State::Ready,
            Phase::Failed => State::Failed,
            Phase::Off => State::Absent,
            Phase::Probing(_) => State::Probing,
            Phase::Idle => match d.last {
                Last::None => State::Probing,
                Last::Absent => State::Absent,
                Last::Unusable => State::Failed,
            },
        };
        let up = state == State::Ready;
        Info {
            state,
            generation: d.generation,
            sectors: if up { d.sectors } else { 0 },
            read_only: up && d.write_protected,
        }
    }
    fn buffer(&mut self) -> &mut [u8; SECTOR] {
        // SAFETY: core 0's service call, one at a time; the reference ends with the call that asked for it.
        unsafe { STAGE.get() }
    }
    fn read(&mut self, lba: u64) -> Result<(), IoError> {
        let d = drv();
        let (Phase::Up(c), Some(h), Some(b)) = (d.phase, d.host.as_mut(), d.bounce.as_ref()) else {
            return Err(IoError::Fault);
        };
        // SAFETY: as `buffer`.
        sdcard::read_block(h, &c, lba, b, unsafe { STAGE.get() }).map_err(|_| IoError::Fault)
    }
    fn write(&mut self, lba: u64) -> Result<(), IoError> {
        let d = drv();
        let (Phase::Up(c), Some(h), Some(b)) = (d.phase, d.host.as_mut(), d.bounce.as_ref()) else {
            return Err(IoError::Fault);
        };
        // SAFETY: as `buffer`.
        sdcard::write_block(h, &c, lba, b, unsafe { STAGE.get() }).map_err(|_| IoError::Fault)
    }
    fn fail(&mut self) {
        let d = drv();
        if matches!(d.phase, Phase::Up(_)) {
            kprintln!("blk: card failed");
            d.phase = Phase::Failed;
        }
    }
    fn reprobe(&mut self) {
        let d = drv();
        if d.phase != Phase::Off {
            d.phase = Phase::Idle;
            d.last = Last::None;
            d.next = 0;
        }
    }
    fn now_ms(&self) -> u64 {
        crate::timebase::now_us() / 1000
    }
}

/// The block service's state: one instance, core 0's, in .bss (`BlkSvc::new` is all zero bytes or small data).
static SVC: Global<BlkSvc<Board>> = Global::new(BlkSvc::new(Board));

fn svc() -> &'static mut BlkSvc<Board> {
    // SAFETY: core 0's router and serve loop only, outside any trap; each entry takes the reference once and ends it.
    unsafe { SVC.get() }
}

// The card driver and the service logic are cold code (#793): in a slot-boot image the linker puts every function whose
// path names `sdmmc`, `sdcard`, `blksvc` or this module's `blk` into KCOLD (kernel/build.rs, `cold_globs`), and the
// resident side reaches it only through these three entries. The kernel window (#740) has no room for the driver
// otherwise: it is about 15 KB of text. The module exists only with the `blk` feature (`prod/mod.rs`): prod's. Every other image
// has the stub and no card.
/// What a cold entry call asks.
const OP_CALL: u32 = 0;
const OP_CLOSED: u32 = 1;
const OP_POLL: u32 = 2;

crate::kcold_fn!(2, __kcold_entry_2, cold(op: u32, c: *const ConnInfo, buf: *mut [u8; MSG_MAX], len: usize, out: *mut SvcOut) -> () {
    // SAFETY: `ColdBlk` passes its own live arguments, valid for this call (null where the op has none); core 0 alone.
    unsafe {
        match op {
            OP_CALL => *out = svc().call(id::BLK, &*c, &mut *buf, len, Moved::NONE, false),
            OP_CLOSED => svc().closed(id::BLK, &*c),
            _ => poll_driver(),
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
    }
    fn call(
        &mut self,
        _s: u16,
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
        let mut out = SvcOut::Fail(err::ENODEV);
        // not installed (a load-ram boot, a refused blob): no card to serve
        let _ = cold(OP_CALL, c, buf, len, &mut out);
        out
    }
    fn cancel(&mut self, _s: u16, _p: usize) -> Moved {
        Moved::NONE
    }
    fn closed(&mut self, _s: u16, c: &ConnInfo) {
        let _ = cold(OP_CLOSED, c, core::ptr::null_mut(), 0, core::ptr::null_mut());
    }
    fn rejected(&mut self, _s: u16, _give: Moved) {}
    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}

/// The fs service's process (pid `pid`) is bound and running.
pub(super) fn fs_started(pid: u32) {
    FS_PID.store(pid, Release);
}

/// fs ended: restarting, or for good. Its pid has no access any more; what it staged is dropped with its connection.
pub(super) fn fs_ended() {
    FS_PID.store(0, Release);
}
