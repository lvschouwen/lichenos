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
use lichen_abi::svc::blk::{Info, State, SECTOR};
use lichen_kcore::blksvc::{BlkSvc, Host, IoError};

/// A card that is absent or failed to come up is probed again this often.
const RETRY_MS: u64 = 2_000;

#[repr(C, align(64))]
struct Table([u8; sdmmc::TABLE_BYTES as usize]);
#[repr(C, align(64))]
struct Bounce([u8; sdcard::BLOCK as usize]);
const _: () =
    assert!(sdmmc::DMA_ALIGN == 64 && sdcard::BLOCK % sdmmc::DMA_ALIGN == 0 && sdcard::BLOCK as usize == SECTOR);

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

static DRV: Global<Driver> = Global::new(Driver {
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

/// The driver's state. Core 0's serve loop only, outside any trap; every caller ends its borrow before the next (`poll`
/// does not call into the service, and the service's calls into `Board` are sequential).
fn drv() -> &'static mut Driver {
    // SAFETY: see above.
    unsafe { DRV.get() }
}

/// One serve pass: the next bring-up step when it is due.
pub(super) fn poll() {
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
        kprintln!("blk: card off: a DMA buffer is outside kernel RAM");
        return false;
    };
    // SAFETY: core 0's serve loop, outside any trap handler; nothing else drives the SDMMC in this image (c6-dev,
    // whose `c6 sdio` claims it, never gets here).
    match unsafe { sdmmc::claim(table) } {
        Some(Ok(h)) => d.host = Some(h),
        Some(Err(e)) => {
            kprintln!("blk: card off: SDMMC host init failed ({e:?})");
            return false;
        }
        None => {
            kprintln!("blk: card off: the SDMMC host is claimed");
            return false;
        }
    }
    d.bounce = Some(bounce);
    if let Err(e) = sdcard::route_pins() {
        kprintln!("blk: card off: slot 0 pads not routed ({e:?})");
        return false;
    }
    let mut wait = |us: u32| {
        let end = crate::timebase::now_us() + us as u64;
        while crate::timebase::now_us() < end {}
    };
    // SAFETY: core 0, once per boot (the host claim above succeeds once), before slot 0 carries a command to a
    // powered card.
    let switched = unsafe { sdcard::vo4::on(&mut wait) };
    kprintln!("blk: slot 0 up (vo4={})", if switched { "switched_on" } else { "was_on" });
    d.next = crate::timebase::now_us() + sdcard::POWER_UP_US as u64;
    true
}

/// One probe step, and what follows from it.
fn step(d: &mut Driver, now: u64) {
    let (Phase::Probing(mut p), Some(h)) = (d.phase, d.host.as_mut()) else { return };
    let t0 = crate::timebase::now_us();
    let s = p.step(h);
    let took = crate::timebase::now_us() - t0;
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
            kprintln!(
                "blk: card up sectors={} mib={} hc={} hz={} wp={} gen={} step_us={took}",
                c.sectors,
                c.sectors / 2048,
                c.high_capacity as u8,
                c.hz,
                c.write_protected as u8,
                d.generation
            );
        }
        sdcard::Step::Failed(e) => {
            if h.is_dead() {
                kprintln!("blk: card off: the SDMMC host is dead ({e:?})");
                d.phase = Phase::Off;
                return;
            }
            if d.logged != Some(e) {
                match e {
                    sdcard::Error::Absent => {
                        kprintln!("blk: no card (slot 0 does not answer), retrying every {RETRY_MS} ms")
                    }
                    _ => kprintln!("blk: card not usable ({e:?}), retrying every {RETRY_MS} ms"),
                }
                d.logged = Some(e);
            }
            d.last = if e == sdcard::Error::Absent { Last::Absent } else { Last::Unusable };
            d.phase = Phase::Idle;
            d.next = now + RETRY_MS * 1000;
        }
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
            kprintln!("blk: card failed after repeated transfer faults, fs may ask for a reset");
            d.phase = Phase::Failed;
        }
    }
    fn reprobe(&mut self) {
        let d = drv();
        kprintln!("blk: probing the card again (reset asked)");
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

/// The block service of this image.
pub type Blk = BlkSvc<Board>;

pub fn new() -> Blk {
    BlkSvc::new(Board)
}

/// The fs service's process (pid `pid`) is bound and running.
pub(super) fn fs_started(pid: u32) {
    FS_PID.store(pid, Release);
}

/// fs ended: restarting, or for good. Its pid has no access any more; what it staged is dropped with its connection.
pub(super) fn fs_ended() {
    FS_PID.store(0, Release);
}
