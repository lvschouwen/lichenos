//! The SD card and the fs service on core 0 (#630). `poll` runs once per serve pass: it claims the SDMMC host (once per
//! boot), powers the card (VO4), routes slot 0's pads and brings the card up one bounded step per pass
//! (`sdcard::Probe`), so the serve loop never waits through ACMD41. No card is a state, reported on the console and
//! by the service's CARD op, then probed again every `RETRY_MS`; it is never a fault.
//!
//! The service (`lichen_kcore::fssvc::FsIpc`, one instance per boot, `SVC`) mounts the volume at the first request
//! that needs it. Its device (`SdDev`) moves every block through `BOUNCE`, 512 bytes of kernel .bss checked by the DMA
//! map (internal RAM, never PSRAM: #121), as `TABLE`, the host's descriptor table (64 bytes). A volume that failed
//! for good (rev-630 L5) comes back here through `Medium::failed`: the card is probed again from CMD0, and the service
//! mounts anew.
//!
//! The router reaches the service through `FsHub`, a `Services` forwarder for the kernel's service table
//! (`kernel/src/ipc.rs`, whose `Svc` type the merge of #630 and #633 makes a two-service mux).
//!
//! The c6-dev image skips all of it: its `c6 sdio` command claims the same host for slot 1 (#722), and the host is
//! one claim per boot (sharing it between the two slots is #636's).
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw::{dma::KernelBuf, sdcard, sdmmc};
use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(feature = "fs-bench"))]
use lichen_kcore::fssvc::ByOrigin;
use lichen_kcore::fssvc::{BlockDevice, BlockError, CardState, FsIpc, Medium, MountToken};
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};

// Until kernel/src/ipc.rs's service mux reaches `FsHub` (the #630 + #633 merge), only the bench image calls the
// service; prod links the driver alone.
/// Files open at once over all apps (lichen-fs slots; v2 gave each app 4, #535).
#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
pub const FILES: usize = 4;
/// A card that is absent or failed is probed again this often.
const RETRY_MS: u64 = 2_000;

#[cfg(feature = "fs-bench")]
mod bench;

/// Who may do what on the card (`fssvc::ByOrigin`, deny by default): a process loaded from the kernel image gets the
/// whole card, anything else nothing; the bench image's three synthetic connections instead (`bench::Bench`).
#[cfg(not(feature = "fs-bench"))]
type Pol = ByOrigin<fn(u32) -> Option<lichen_abi::manifest::Origin>>;
#[cfg(feature = "fs-bench")]
type Pol = bench::Bench;
#[cfg(not(feature = "fs-bench"))]
const POLICY: Pol = ByOrigin(origin);

/// Where the kernel loaded process `pid` from, by its own books. Prod starts processes only through the process
/// manager, from images inside the kernel image (`reaper::IMAGES`, `Grant::builtin`: `Origin::System`), into core 1's
/// places `MAX_PROCS..MAX_PROCS + PLACED` (`grant::Pids::of_hart(1)`). Any other pid is unknown: refused. #634's
/// loader (SD apps) must replace this with the process's grant (`Grant::origin`) before an SD app can connect.
#[cfg(not(feature = "fs-bench"))]
fn origin(pid: u32) -> Option<lichen_abi::manifest::Origin> {
    use crate::sched::MAX_PROCS;
    let place = lichen_abi::kobj::pid_place(pid) as usize;
    let boot_app = (MAX_PROCS..MAX_PROCS + crate::reaper::PLACED).contains(&place);
    (pid != lichen_abi::kobj::PID_NONE && boot_app).then_some(lichen_abi::manifest::Origin::System)
}
#[cfg(feature = "fs-bench")]
const POLICY: Pol = bench::Bench;

#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
pub type Svc = FsIpc<'static, Sd, Pol, FILES>;

#[repr(C, align(64))]
struct Table([u8; sdmmc::TABLE_BYTES as usize]);
#[repr(C, align(64))]
struct Bounce([u8; sdcard::BLOCK as usize]);
const _: () = assert!(sdmmc::DMA_ALIGN == 64 && sdcard::BLOCK % sdmmc::DMA_ALIGN == 0);

static TABLE: Global<Table> = Global::new(Table([0; sdmmc::TABLE_BYTES as usize]));
static BOUNCE: Global<Bounce> = Global::new(Bounce([0; sdcard::BLOCK as usize]));
/// The one mount token: a mount borrows it until the service drops that mount (`Medium::attach`).
#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
static TOKEN: Global<MountToken> = Global::new(MountToken::new());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Not started, or waiting for `next` to probe again.
    Idle,
    Probing(sdcard::Probe),
    Up(sdcard::Card),
    /// The host could not be claimed or is dead: nothing more this boot.
    Off,
}

struct Driver {
    host: Option<sdmmc::Host<sdmmc::Mmio>>,
    bounce: Option<KernelBuf>,
    phase: Phase,
    /// `timebase::now_us` at which the next step may run.
    next: u64,
    state: CardState,
    /// The last failure logged, so a card that stays out is logged once, not every retry.
    logged: Option<sdcard::Error>,
    /// Block transfers that failed in the device since boot (`Medium::faults`; out-of-range requests not counted).
    errors: u32,
}

static DRV: Global<Driver> = Global::new(Driver {
    host: None,
    bounce: None,
    phase: Phase::Idle,
    next: 0,
    state: CardState { present: false, sectors: 0, write_protected: false, generation: 0 },
    logged: None,
    errors: 0,
});

/// The driver's state. Core 0's serve loop only, outside any trap; every caller ends its borrow before the next
/// (`poll` does not call into the service, and the service's calls into `Sd` / `SdDev` are sequential).
fn drv() -> &'static mut Driver {
    // SAFETY: see above.
    unsafe { DRV.get() }
}

/// One serve pass: the next bring-up step when it is due.
pub(super) fn poll() {
    if cfg!(feature = "c6-dev") {
        return;
    }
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
        #[cfg(feature = "fs-bench")]
        Phase::Up(_) => bench::poll(),
        #[cfg(not(feature = "fs-bench"))]
        Phase::Up(_) => {}
        Phase::Off => {}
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
        kprintln!("fs: card off: a DMA buffer is outside kernel RAM");
        return false;
    };
    // SAFETY: core 0's serve loop, outside any trap handler; nothing else drives the SDMMC in this image (c6-dev,
    // whose `c6 sdio` claims it, never gets here).
    match unsafe { sdmmc::claim(table) } {
        Some(Ok(h)) => d.host = Some(h),
        Some(Err(e)) => {
            kprintln!("fs: card off: SDMMC host init failed ({e:?})");
            return false;
        }
        None => {
            kprintln!("fs: card off: the SDMMC host is claimed");
            return false;
        }
    }
    d.bounce = Some(bounce);
    // The pads first, then the card's power (VO4 feeds both): the bench's card-missing row probes in between.
    if let Err(e) = sdcard::route_pins() {
        kprintln!("fs: card off: slot 0 pads not routed ({e:?})");
        return false;
    }
    #[cfg(feature = "fs-bench")]
    if let Some(h) = d.host.as_mut() {
        let unpowered = !sdcard::vo4::is_rail(sdcard::vo4::word());
        bench::absent_row(unpowered.then(|| sdcard::Probe::new().step(h)));
    }
    let mut wait = |us: u32| {
        let end = crate::timebase::now_us() + us as u64;
        while crate::timebase::now_us() < end {}
    };
    // SAFETY: core 0, once per boot (the host claim above succeeds once), before slot 0 carries a command to a
    // powered card.
    let switched = unsafe { sdcard::vo4::on(&mut wait) };
    kprintln!("fs: slot 0 up (vo4={})", if switched { "switched_on" } else { "was_on" });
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
            let generation = d.state.generation.wrapping_add(1);
            d.state = CardState { present: true, sectors: c.sectors, write_protected: c.write_protected, generation };
            kprintln!(
                "fs: card up sectors={} mib={} hc={} width=4 hz={} wp={} rca={:#06x} step_us={took}",
                c.sectors,
                c.sectors / 2048,
                c.high_capacity as u8,
                c.hz,
                c.write_protected as u8,
                c.rca
            );
        }
        sdcard::Step::Failed(e) => {
            d.state.present = false;
            if h.is_dead() {
                kprintln!("fs: card off: the SDMMC host is dead ({e:?})");
                d.phase = Phase::Off;
                return;
            }
            if d.logged != Some(e) {
                match e {
                    sdcard::Error::Absent => {
                        kprintln!("fs: no card (slot 0 does not answer), retrying every {RETRY_MS} ms")
                    }
                    _ => kprintln!("fs: card not usable ({e:?}), retrying every {RETRY_MS} ms"),
                }
                d.logged = Some(e);
            }
            d.phase = Phase::Idle;
            d.next = now + RETRY_MS * 1000;
        }
    }
}

/// The card as the service sees it.
#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
pub struct Sd;
impl Medium<'static> for Sd {
    type Dev = SdDev;
    fn card(&self) -> CardState {
        drv().state
    }
    fn attach(&mut self) -> Option<(SdDev, &'static mut MountToken)> {
        if !matches!(drv().phase, Phase::Up(_)) {
            return None;
        }
        // SAFETY: the service calls `attach` only while nothing is mounted: the previous mount, which held the only
        // other reference to TOKEN, and every file of it were dropped before (the `Medium::attach` contract).
        Some((SdDev, unsafe { TOKEN.get() }))
    }
    fn faults(&self) -> u32 {
        drv().errors
    }
    fn failed(&mut self) {
        let d = drv();
        kprintln!("fs: volume dropped after repeated device faults ({} since boot), probing the card again", d.errors);
        d.state.present = false;
        if matches!(d.phase, Phase::Up(_)) {
            d.phase = Phase::Idle;
            d.next = 0;
        }
    }
}

/// The mounted card's blocks, one 512-byte transaction each through `BOUNCE`.
#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
pub struct SdDev;
impl SdDev {
    #[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
    fn each(
        buf_len: usize,
        mut f: impl FnMut(&mut Driver, usize) -> Result<(), sdcard::Error>,
    ) -> Result<(), BlockError> {
        let d = drv();
        if buf_len % sdcard::BLOCK as usize != 0 {
            return Err(BlockError::OutOfRange);
        }
        for i in 0..buf_len / sdcard::BLOCK as usize {
            match f(d, i) {
                Ok(()) => {}
                Err(sdcard::Error::Range) => return Err(BlockError::OutOfRange),
                Err(_) => {
                    d.errors = d.errors.wrapping_add(1);
                    return Err(BlockError::Io);
                }
            }
        }
        Ok(())
    }
}
impl BlockDevice for SdDev {
    fn sector_count(&self) -> u64 {
        match drv().phase {
            Phase::Up(c) => c.sectors,
            _ => 0,
        }
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        Self::each(buf.len(), |d, i| {
            let (Phase::Up(c), Some(h), Some(b)) = (d.phase, d.host.as_mut(), d.bounce.as_ref()) else {
                return Err(sdcard::Error::NotReady);
            };
            let at = i * sdcard::BLOCK as usize;
            let out = (&mut buf[at..at + sdcard::BLOCK as usize]).try_into().map_err(|_| sdcard::Error::Range)?;
            sdcard::read_block(h, &c, lba + i as u64, b, out)
        })
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if !self.writable() {
            return Err(BlockError::ReadOnly);
        }
        Self::each(buf.len(), |d, i| {
            let (Phase::Up(c), Some(h), Some(b)) = (d.phase, d.host.as_mut(), d.bounce.as_ref()) else {
                return Err(sdcard::Error::NotReady);
            };
            let at = i * sdcard::BLOCK as usize;
            let data = (&buf[at..at + sdcard::BLOCK as usize]).try_into().map_err(|_| sdcard::Error::Range)?;
            sdcard::write_block(h, &c, lba + i as u64, b, data)
        })
    }
    fn writable(&self) -> bool {
        matches!(drv().phase, Phase::Up(c) if !c.write_protected)
    }
}

/// The one service instance, in .bss until its first use (FsIpc's const form is not all zero bytes).
#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
static SVC: Global<core::mem::MaybeUninit<Svc>> = Global::new(core::mem::MaybeUninit::uninit());
#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
static SVC_READY: AtomicBool = AtomicBool::new(false);

/// The service. Core 0's serve loop only, outside any trap, one borrow at a time (the router's calls and the bench).
#[cfg_attr(not(feature = "fs-bench"), allow(dead_code))]
fn svc() -> &'static mut Svc {
    // SAFETY: see above; built in place once, at the first use (`FsIpc::init_at`: about 6 KB, never on the stack).
    unsafe {
        let s = SVC.get();
        if !SVC_READY.load(Ordering::Relaxed) {
            FsIpc::init_at(s.as_mut_ptr(), Sd, POLICY);
            SVC_READY.store(true, Ordering::Relaxed);
        }
        s.assume_init_mut()
    }
}

/// The fs service for the router's service table: forwards to `SVC`.
#[allow(dead_code)] // kernel/src/ipc.rs's service mux (the #630 + #633 merge) is its user
pub struct FsHub;
impl Services for FsHub {
    fn exists(&self, service: u16) -> bool {
        service == lichen_abi::svc::id::FS
    }
    fn call(&mut self, s: u16, c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize, m: Moved, oneway: bool) -> SvcOut {
        svc().call(s, c, buf, len, m, oneway)
    }
    fn cancel(&mut self, s: u16, p: usize) -> Moved {
        svc().cancel(s, p)
    }
    fn closed(&mut self, s: u16, c: &ConnInfo) {
        svc().closed(s, c)
    }
    fn rejected(&mut self, s: u16, give: Moved) {
        svc().rejected(s, give)
    }
    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        svc().poll(each)
    }
}
