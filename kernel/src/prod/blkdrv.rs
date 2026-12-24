//! The SD card driver and the block service's machine, as cold code (#630, #793): core 0 only. `poll_driver` runs once per serve pass (the
//! resident shim `blk` asks for it through the KCOLD entry): it takes the SDMMC host (`sdhost`, shared with the C6's
//! slot 1), powers the card (VO4), routes slot 0's pads and brings the card up one bounded step per pass
//! (`sdcard::Probe`), so the serve loop never waits through ACMD41. No card is a state (`State::Absent`), probed again every
//! `RETRY_MS`; it is never a fault, and nothing in the boot or in GOOD waits for it.
//!
//! The block service (`lichen_kcore::blksvc`, one instance in the router's service table) answers the fs system process
//! only. Its transfers go through `BOUNCE`, one run of sectors (16 KB, #830) of kernel .bss checked by the DMA map (internal
//! RAM, never PSRAM: #121), and `sdhost`'s descriptor table; the parts of one request build up in its first sector or are
//! served from there. No check image has this module: their .bss has no room for the run. A card that kept failing is `Failed` until fs asks for a reset (`Host::reprobe`): the card is
//! probed again from CMD0 and comes back as a new generation.
//!
//! One transfer is bounded by the host core's own deadlines (platform `sdmmc`: a command 50 ms, a data phase at least 250
//! ms, a busy wait 500 ms), so a card that stops answering stalls core 0's serve loop for at most about 0.8 s per
//! transfer of one sector, and the service gives the card up after `FAULT_LIMIT` such faults in a row.
//!
//! The linker puts every function whose path names `sdmmc`, `sdcard`, `blksvc` or this module (`prod::blkdrv`) into KCOLD (kernel/build.rs);
//! the resident shims are in `prod::blk`, whose path matches none of those, so a compiler that stops inlining them cannot move them.
//!
//! The c6-dev image skips all of it: its `c6 sdio` command drives the same host's slot 1 (#722). The sharing rule is
//! `sdhost`'s.
// the #840 RAM disk image never runs the card driver: its code stays linked (cold) but unused
#![cfg_attr(feature = "sd-image", allow(dead_code, unused_imports))]

use crate::global::Global;
use crate::kprintln;
use crate::platform::hw::{dma::KernelBuf, sdcard, sdmmc};
use core::sync::atomic::Ordering::*;
use lichen_abi::svc::blk::{Info, State, SECTOR};
use lichen_kcore::blksvc::{BlkSvc, Host, IoError, Shutdown};

/// A card that is absent or failed to come up is probed again this often.
const RETRY_MS: u64 = 2_000;

/// The longest run of sectors one card command moves.
const RUN: usize = sdcard::RUN_MAX as usize;

#[repr(C, align(64))]
struct Bounce([[u8; SECTOR]; RUN]);
const _: () = assert!(
    sdmmc::DMA_ALIGN == 64 && sdcard::BLOCK.is_multiple_of(sdmmc::DMA_ALIGN) && sdcard::BLOCK as usize == SECTOR
);

/// What the card's DMA reads and writes. Nothing holds a reference into it while a transfer runs: `buffer`'s ends with the
/// service call that asked for it, and the transfers are calls of their own.
static BOUNCE: Global<Bounce> = Global::new(Bounce([[0; SECTOR]; RUN]));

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
    /// The card is powered and its pads routed. The host itself is `sdhost`'s, taken for each step (slot 0 is the
    /// card's), never kept: the C6's driver takes the same one between our steps.
    ready: bool,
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
                ready: false,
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
pub(super) fn poll_driver() {
    poll_card();
}

// the RAM disk image has no card: nothing is claimed, powered or probed
#[cfg(feature = "sd-image")]
use ramdisk::{info as card_info, poll as poll_card, read as card_read, write as card_write};

#[cfg(not(feature = "sd-image"))]
fn poll_card() {
    let d = drv();
    let now = crate::timebase::now_us();
    if now < d.next {
        return;
    }
    match d.phase {
        Phase::Idle => {
            d.phase = Phase::Probing(sdcard::Probe::new());
            if !d.ready {
                // the first claim switches the card's supply on: the probe waits for its ramp (`claim` sets `next`), it does
                // not start in this pass
                if !claim(d) {
                    d.phase = Phase::Off;
                }
                return;
            }
            step(d, now);
        }
        Phase::Probing(_) => step(d, now),
        Phase::Up(_) | Phase::Failed | Phase::Off => {}
    }
}

/// Take the shared host (`sdhost`), check `BOUNCE` against the DMA map, power the card and route its pads. False
/// (logged) when any of it fails: the card stays off this boot.
fn claim(d: &mut Driver) -> bool {
    // SAFETY: only the static's address is taken; the DMA map checks it lies in kernel RAM outside every process.
    let b = unsafe { BOUNCE.get() as *mut Bounce as u32 };
    let Ok(bounce) = crate::dma::map().buf(b, (RUN * SECTOR) as u32, sdmmc::DMA_ALIGN) else {
        off(1);
        return false;
    };
    if let Err(why) = crate::sdhost::host() {
        off(why);
        return false;
    }
    d.bounce = Some(bounce);
    let mut wait = |us: u32| {
        let end = crate::timebase::now_us() + us as u64;
        while crate::timebase::now_us() < end {}
    };
    // The supply first (VO4 feeds slot 0's pads: `route_pins` is called after the power is on, as its contract says and as
    // IDF takes the LDO before the slot's pins).
    // SAFETY: core 0, once per boot (`ready` is set below and `claim` is not called again), before slot 0 carries a command to a powered card.
    let switched = unsafe { sdcard::vo4::on(&mut wait) };
    let _ = switched;
    if let Err(e) = sdcard::route_pins() {
        let _ = e;
        off(4);
        return false;
    }
    d.ready = true;
    d.next = crate::timebase::now_us() + sdcard::POWER_UP_US as u64;
    true
}

/// One probe step, and what follows from it.
fn step(d: &mut Driver, now: u64) {
    let (Phase::Probing(mut p), Ok(h)) = (d.phase, crate::sdhost::host()) else { return };
    let s = p.step(h);
    #[cfg(any(feature = "sd-fault-absent", feature = "sd-fault-init", feature = "sd-fault-read"))]
    let s = inject::probe(s);
    match s {
        sdcard::Step::Wait(us) => {
            d.phase = Phase::Probing(p);
            d.next = now + us as u64;
        }
        sdcard::Step::Ready(c) => {
            d.phase = Phase::Up(c);
            #[cfg(any(feature = "sd-fault-absent", feature = "sd-fault-init", feature = "sd-fault-read"))]
            inject::card_up();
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
pub(super) struct Board;

impl Host for Board {
    fn shutdown(&self) -> Shutdown {
        match super::blk::SHUTDOWN.load(Acquire) {
            0 => Shutdown::No,
            1 => Shutdown::Wanted,
            _ => Shutdown::Synced,
        }
    }
    fn synced(&mut self) {
        super::blk::SHUTDOWN.store(2, Release);
    }
    fn is_fs(&self, pid: u32) -> bool {
        pid != 0 && pid == super::blk::FS_PID.load(Acquire)
    }
    fn card(&self) -> Info {
        card_info()
    }
    fn buffer(&mut self) -> &mut [u8; SECTOR] {
        // SAFETY: core 0's service call, one at a time; the reference ends with the call that asked for it.
        unsafe { &mut BOUNCE.get().0[0] }
    }
    fn read(&mut self, lba: u64) -> Result<(), IoError> {
        card_read(lba)
    }
    fn write(&mut self, lba: u64) -> Result<(), IoError> {
        card_write(lba)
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
    fn jobs(&mut self) -> Option<(&mut lichen_kcore::ingress::Ingress, &mut [u8])> {
        let (q, staging) = super::jobs::slot();
        Some((q, staging))
    }
    fn job_report(&mut self, job: lichen_abi::svc::blk::Job, status: i32, text: &str) {
        super::jobs::report(job, status, text);
    }
    fn job_lost(&mut self, job: lichen_abi::svc::blk::Job) {
        super::jobs::lost(job);
    }
    /// The installed app behind `pid`, a process of core 1 (#634): the launch book's word, never the process's.
    fn whois(&mut self, pid: u32, out: &mut [u8; lichen_abi::svc::blk::APP_MAX]) -> Result<usize, isize> {
        // EAGAIN while an app starts there: fs passes it on, and the app asks again
        super::plaunch::identity_of(pid, out)
    }
}

/// `fs eject` / `fs insert` (sys-dev only, #863): the card is reported absent while set, as if it were out of the slot, so the
/// no-card screens run on a bench where it cannot come out. Each change is a new generation, as a real swap would be.
#[cfg(feature = "sys-dev")]
static EJECTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(all(feature = "sys-dev", not(any(feature = "sd-image", feature = "dev-bt"))))]
pub(super) fn set_ejected(on: bool) {
    if EJECTED.swap(on, Relaxed) != on {
        let d = drv();
        d.generation = d.generation.wrapping_add(1).max(1);
    }
}

#[cfg(all(feature = "sys-dev", feature = "sd-image"))]
pub(super) fn set_ejected(on: bool) {
    EJECTED.store(on, Relaxed);
}

#[cfg(not(feature = "sd-image"))]
fn card_info() -> Info {
    let d = drv();
    #[cfg(feature = "sys-dev")]
    if EJECTED.load(Relaxed) {
        return Info { state: State::Absent, generation: d.generation, sectors: 0, read_only: false };
    }
    let state = match d.phase {
        Phase::Up(_) => State::Ready,
        Phase::Failed => State::Failed,
        Phase::Off => State::Absent,
        Phase::Probing(_) => State::Probing,
        Phase::Idle => match d.last {
            Last::Absent => State::Absent,
            // a card that did not come up is probed again by the kernel itself every `RETRY_MS`: no reset of fs's would
            // do more, and `Failed` is the one state in which a reset is accepted and counted (rev-630d L1)
            Last::None | Last::Unusable => State::Probing,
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

#[cfg(not(feature = "sd-image"))]
fn card_read(lba: u64) -> Result<(), IoError> {
    let d = drv();
    let (Phase::Up(c), Ok(h), Some(b)) = (d.phase, crate::sdhost::host(), d.bounce.as_ref()) else {
        return Err(IoError::Fault);
    };
    #[cfg(any(feature = "sd-fault-absent", feature = "sd-fault-init", feature = "sd-fault-read"))]
    if inject::read_hangs() {
        return Err(IoError::Fault);
    }
    sdcard::read_run(h, &c, lba, 1, b).map_err(|_| IoError::Fault)
}

#[cfg(not(feature = "sd-image"))]
fn card_write(lba: u64) -> Result<(), IoError> {
    let d = drv();
    let (Phase::Up(c), Ok(h), Some(b)) = (d.phase, crate::sdhost::host(), d.bounce.as_ref()) else {
        return Err(IoError::Fault);
    };
    sdcard::write_run(h, &c, lba, 1, b).and_then(|()| sdcard::settle(h, &c)).map_err(|_| IoError::Fault)
}

/// The block service's state: one instance, core 0's, in .bss (`BlkSvc::new` is all zero bytes or small data).
static SVC: Global<BlkSvc<Board>> = Global::new(BlkSvc::new(Board));

pub(super) fn svc() -> &'static mut BlkSvc<Board> {
    // SAFETY: core 0's router and serve loop only, outside any trap; each entry takes the reference once and ends it.
    unsafe { SVC.get() }
}

/// The #831 bench fault injection: the decisions are `kcore::sdfault`'s (host-tested); this stalls like the host core's own
/// deadlines would and reports the faked outcome, so everything above the driver is the real thing. Bench images only.
#[cfg(any(feature = "sd-fault-absent", feature = "sd-fault-init", feature = "sd-fault-read"))]
mod inject {
    use super::{kprintln, sdcard, Global};
    use lichen_kcore::sdfault::{Injector, Mode, ProbeFault};

    const MODE: Mode = if cfg!(feature = "sd-fault-absent") {
        Mode::Absent
    } else if cfg!(feature = "sd-fault-init") {
        Mode::HangInit
    } else {
        Mode::HangRead
    };
    /// A command timeout (platform `sdmmc`: 50 ms) and a data phase that never ends (its 250 ms floor plus the busy wait).
    const CMD_STALL_US: u64 = 50_000;
    const READ_STALL_US: u64 = 800_000;
    static INJ: Global<Injector> = Global::new(Injector::new(MODE));

    fn stall(us: u64) {
        let end = crate::timebase::now_us() + us;
        while crate::timebase::now_us() < end {}
    }

    fn inj() -> &'static mut Injector {
        // SAFETY: core 0's serve loop only, like the driver; each caller ends its borrow before the next.
        unsafe { INJ.get() }
    }

    pub(super) fn probe(real: sdcard::Step) -> sdcard::Step {
        let Some(f) = inj().probe() else { return real };
        stall(CMD_STALL_US);
        kprintln!("sdfault-inject: probe faked");
        sdcard::Step::Failed(match f {
            ProbeFault::Absent => sdcard::Error::Absent,
            ProbeFault::NotReady => sdcard::Error::NotReady,
        })
    }

    pub(super) fn read_hangs() -> bool {
        let hang = inj().read_hangs();
        if hang {
            stall(READ_STALL_US);
            kprintln!("sdfault-inject: read hung");
        }
        hang
    }

    pub(super) fn card_up() {
        inj().card_up();
    }
}

/// The #840 bench image: the card is a zeroed RAM disk in kernel PSRAM, no card driver runs (nothing is claimed, powered or
/// probed), so the real boot, block service and fs service work over a medium that is not the owner's card. fs-svc's
/// `benchfmt` feature provisions it. Bench images only: check.sh keeps the marker text out of every other image.
#[cfg(feature = "sd-image")]
mod ramdisk {
    use super::{kprintln, IoError, SECTOR};
    use core::sync::atomic::{AtomicUsize, Ordering::*};
    use lichen_abi::svc::blk::{Info, State};
    use lichen_kcore::palloc::{Error, Kind, Life, Purpose, CACHED_BASE};

    /// 4 MiB: room for a 1 MiB LittleFS partition and a small FAT one.
    pub(super) const SECTORS: u64 = 8192;
    /// The disk's cached address once allocated; 0 before.
    static BASE: AtomicUsize = AtomicUsize::new(0);

    /// Allocates the disk (zeroed by the allocator) when PSRAM is up; one line when it is there.
    pub(super) fn poll() {
        if BASE.load(Relaxed) != 0 {
            return;
        }
        match crate::psram::alloc_kernel(Kind::Data, SECTORS as usize * SECTOR, Purpose::KernelData, Life::Service) {
            Ok((_, b)) => {
                BASE.store(CACHED_BASE + b.off, Release);
                kprintln!("sdimage-ram: {SECTORS} sectors");
            }
            Err(Error::Dirty) => {}
            Err(_) => kprintln!("sdimage-ram: no memory"),
        }
    }

    pub(super) fn info() -> Info {
        let up = BASE.load(Acquire) != 0;
        Info {
            state: if up { State::Ready } else { State::Probing },
            generation: 1,
            sectors: if up { SECTORS } else { 0 },
            read_only: false,
        }
    }

    fn at(lba: u64) -> Result<*mut u8, IoError> {
        let base = BASE.load(Acquire);
        if base == 0 || lba >= SECTORS {
            return Err(IoError::Fault);
        }
        Ok((base + lba as usize * SECTOR) as *mut u8)
    }

    /// The sector into the service's stage buffer.
    pub(super) fn read(lba: u64) -> Result<(), IoError> {
        let p = at(lba)?;
        // SAFETY: `at` checked the sector lies inside the live, kernel-owned disk block; core 0's service call alone, one
        // at a time, and the stage reference ends with the call.
        unsafe { &mut super::BOUNCE.get().0[0] }.copy_from_slice(unsafe { core::slice::from_raw_parts(p, SECTOR) });
        Ok(())
    }

    /// The stage buffer into the sector.
    pub(super) fn write(lba: u64) -> Result<(), IoError> {
        let p = at(lba)?;
        // SAFETY: as `read`.
        unsafe { core::slice::from_raw_parts_mut(p, SECTOR) }.copy_from_slice(unsafe { &super::BOUNCE.get().0[0] });
        Ok(())
    }
}
