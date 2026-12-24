//! System services (#782, ADR-001 sections 3, 5.1 and 6) and core apps (#787): the kernel starts each entry of its table from the
//! bundle in the booted slot, binds its service id to the endpoint it gave the process, and restarts it with backoff.
//!
//! - **Image path** (`load`): the 4 KiB bundle header ("LSYB") is checked first (erased or stale flash: no bundle, no
//!   services, never a fault), the image is read from the slot into a PSRAM staging block, its SHA-256 must equal the
//!   entry's (invariant 1), the ELF loads into a flat image at its system place as `Origin::System`, its manifest must
//!   equal the entry, and the process runs under the entry's grant only. Every restart reads and checks it again.
//! - **First start** (`boot`): before core 1 runs processes (`load_apps`), straight into its table; the endpoint is
//!   bound at once. A refusal there is not a boot failure (invariant 9): the supervisor schedules the retry like any end.
//! - **Restarts** (`poll`, once per serve round): `kcore::svcsup` says what is due; one OP_START per call, never a wait
//!   (invariant 12). "Not yet" (the place is not reaped, the heap block waits for the scrub, the flash is busy) defers
//!   the start without spending a restart.
//! - **Core apps** (`Role::CoreApp`, Home first) take the same paths at system origin as process 0-2 (its
//!   place in `procman::CORE_APPS`), with no endpoint to bind: up once installed (boot) or at core 1's plain start reply (`on_started`).
//!   Supervised like a service (`restart` in the entry), and in the health window: GOOD waits for them.
//! - **A load-ram boot has no slot** (no BootInfo): no services (ADR Q6). Prod's table is the gfx service alone (#803); the others come with #630.
use crate::global::Global;
use crate::kprintln;
use crate::reaper::{self, StartError};
use crate::sched::Kernel;
use boot_core::flash::FlashRead;
use core::sync::atomic::{AtomicU8, Ordering};
use lichen_abi::manifest::{Manifest, Origin};
use lichen_kcore::elf;
use lichen_kcore::health::{Gate, Health};
use lichen_kcore::life::LifeError;
use lichen_kcore::palloc::{Error, Kind, Life, Purpose, CACHED_BASE};
use lichen_kcore::svcsup::{is_core_key, retry_of, Ended, LoadFail, Retry, Start, Supervisor, CORE_KEY};
use lichen_kcore::sysimg::{self, SysImage, SysTable};

/// The staging block: the ELF file (`FILE_MAX`) then the flat image (one text window: S0's 256 KiB, fs
/// since #960, or a card app's group). The fs-svc ELF is about 300 KB with its symbol table now that it holds both engines (the
/// loaded image is about 107 KB, #840). A card app may be a group of up to four places (256 KiB, #639), so the image part is
/// 256 KiB: 384 KiB of file and 256 KiB of image make one 1 MiB block of PSRAM.
const FILE_MAX: usize = 384 * 1024;
const FLAT_MAX: usize = 256 * 1024;
const STAGE_LEN: usize = (FILE_MAX + FLAT_MAX).next_power_of_two();
/// Retry a start that was "not yet" after this many ms.
const DEFER_MS: u64 = 50;

struct Svc {
    sup: Supervisor,
    /// The health window for the boot's GOOD (#783, #791): `observe` after every poll, start and end.
    health: Gate,
    /// The "GOOD withheld" line was printed.
    withheld: bool,
    /// The "storage degraded" line was printed (#831).
    storage_noted: bool,
    table: SysTable<'static>,
    /// The flash offset of the booted slot's bundle, and the room the slot has for it.
    bundle: u32,
    room: u32,
    /// The staging block's U-less kernel address (cached alias), once allocated.
    stage: Option<usize>,
    /// The entry whose verified flat image the staging block holds (and its length), kept while a start is deferred so
    /// the retry does not read and hash it again; cleared when that start ends, so every restart checks the image anew.
    staged: Option<(u8, usize)>,
}

/// 1: the embedded table was refused (`may_confirm_good` says no), 2: and the marker line was printed.
static REFUSED: AtomicU8 = AtomicU8::new(0);

// Uninitialised in .bss: an `Option<Svc>` is not all zero bytes (a niche in the supervisor's states), and a static of it
// would take 384 B of the loaded image (#792, the load-ram window's edge).
static SVC: Global<core::mem::MaybeUninit<Svc>> = Global::new(core::mem::MaybeUninit::uninit());
static SVC_SET: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Why an image did not become a running service this time.
enum Fail {
    /// Not yet: try again soon, no restart spent.
    Later,
    /// This start was refused (the reason is logged); the next restart may work.
    Refused,
    /// The image itself is refused by a deterministic check (range, place, ELF, manifest; `svcsup::retry_of`): the same
    /// bytes fail again, so the service is failed for this boot.
    Never,
}

fn now_ms() -> u64 {
    crate::timebase::now_us() / 1000
}

fn svc() -> Option<&'static mut Svc> {
    // SAFETY: core 0's thread context only (boot and the serve loop), no reference kept across a call here; the cell is
    // written (`set_svc`) before `SVC_SET` says it holds a value.
    SVC_SET.load(core::sync::atomic::Ordering::Relaxed).then(|| unsafe { SVC.get().assume_init_mut() })
}

fn set_svc(v: Svc) {
    // SAFETY: core 0 at boot, before any other use of SVC.
    unsafe { SVC.get().write(v) };
    SVC_SET.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// Core 0, before OP_PROCS: read the table, and start every service into core 1's table `k`.
pub(super) fn boot(k: &mut Kernel) {
    let Some(slot) = crate::bootstate::booted_slot() else {
        kprintln!("svc: none (no boot slot: load-ram)");
        return;
    };
    let table = match SysTable::parse(crate::sysimg_table::SYSTEM_IMAGES) {
        Ok(t) => t,
        Err(_) => {
            // fail closed (#791): a table that cannot be read cannot vouch for its services, so no GOOD. The error's Debug
            // text is left out: this image sits at the load-ram limit (#777), and the table is the build's own.
            kprintln!("svc: the image table is refused: no services, no GOOD");
            REFUSED.store(1, Ordering::Relaxed);
            return;
        }
    };
    if table.is_empty() {
        kprintln!("svc: none (empty table)");
        return;
    }
    let part = boot_core::layout::KERNEL_SLOTS[(slot & 1) as usize];
    let (bundle, room) = (part.offset + sysimg::BUNDLE_OFFSET, part.size.saturating_sub(sysimg::BUNDLE_OFFSET));
    super::plaunch::init(&table);
    let sup = Supervisor::new(&table);
    let health = Gate::new(Health::for_supervisor(&sup), now_ms);
    set_svc(Svc { sup, health, withheld: false, storage_noted: false, table, bundle, room, stage: None, staged: None });
    super::splash::begin();
    while let Some(s) = svc().and_then(|v| v.sup.next(now_ms())) {
        start_at_boot(k, s);
        super::splash::poll();
        // #917: the frame counter re-arms the scan-out ring (the engine clears each item it played); the services load
        // here for about 0.4 s with no serve pass, longer than the 32-item ring lasts (bench m352a: dead at the first
        // watch sample). Each load takes at most ~120 ms, well inside it.
        super::display::frames();
    }
}

/// The boot splash's view (#846): supervised table entry `i` in table order, with its name and state; `None` past the
/// last or without a table. Cold with the splash, its only caller.
#[cfg(all(feature = "blk", not(feature = "dev-wifi")))]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn progress(i: usize) -> Option<(&'static str, lichen_gfx::Prog)> {
    use lichen_gfx::Prog;
    let v = svc()?;
    let sup = &v.sup;
    let (_, key) = sup.services().nth(i)?;
    let name = sup.index_of_service(key).and_then(|i| sup.at_index(i)).and_then(|(_, e)| v.table.get(e));
    let p = if sup.failed(key) {
        Prog::Failed
    } else if sup.running(key) {
        Prog::Up
    } else {
        Prog::Wait
    };
    Some((name.map_or("?", |e| e.name), p))
}

fn entry(s: &Start) -> Option<SysImage<'static>> {
    svc()?.table.get(s.entry)
}

fn start_at_boot(k: &mut Kernel, s: Start) {
    let Some(e) = entry(&s) else { return };
    let r = load(&s, &e).and_then(|n| {
        let flat = &flat_buf(n)?[..n];
        if is_core_key(s.service) {
            // a core app has no endpoint to bind: it is up once it is installed
            return reaper::start_boot_coreapp(k, s.index, s.place, e.name, flat, e.grant())
                .map(|()| None)
                .map_err(|er| fail_of(&e, &er));
        }
        reaper::start_boot_service(k, s.index, s.place, e.name, flat, e.grant())
            .map(Some)
            .map_err(|er| fail_of(&e, &er))
    });
    match r {
        Ok(Some((ep, pid))) => {
            // a first start finds the id free; a bound one is logged and the process runs unbound until it ends
            bound(None, s.index, s.service, ep, pid, e.name);
        }
        Ok(None) => core_up(s.index, s.service, e.name),
        Err(f) => failed(&s, e.name, f),
    }
}

/// Core 0, every serve round: one due start, if any.
pub(super) fn poll(l: &mut crate::smp::Link) {
    let Some(v) = svc() else { return };
    note_medium(v);
    v.health.observe(&v.sup); // the cadence contract: every round, well inside POLL_PERIOD_MAX_MS
    note_degraded(v);
    if let Some(i) = super::plaunch::take_kill() {
        // a Kill of a launched app (or the end of a launch nobody waits for): its end comes back as OP_END
        let _ = reaper::kill(l, i);
    }
    super::sdapps::poll(l); // an app from the card (#634): ask for its image, or start the one that arrived
                            // a due start of the supervisor's, else the launch-only app a SPAWN booked (#841: the same image path, `load` and
                            // `start_coreapp`; one attempt, never a wait)
    let Some(s) = v.sup.next(now_ms()).or_else(launch_next) else { return };
    let Some(e) = entry(&s) else { return };
    // not yet when the place's last life is not reaped: no flash read, no hash (M1)
    if !reaper::place_free(s.index) {
        return failed(&s, e.name, Fail::Later);
    }
    let r = load(&s, &e).and_then(|n| {
        let flat = &flat_buf(n)?[..n];
        let start = if is_core_key(s.service) { reaper::start_coreapp } else { reaper::start_service };
        start(l, s.index, s.place, e.name, flat, e.grant()).map_err(|er| fail_of(&e, &er))
    });
    // Ok: core 1's reply (`on_service`, a core app's `on_started`) says whether it runs
    match r {
        Err(f) => failed(&s, e.name, f),
        // sent: a later start of any image reads and checks its own again (the staged one was this start's)
        Ok(()) => v.staged = None,
    }
}

/// "Not yet" or refused, for a start the reaper refused.
fn fail_of(e: &SysImage, er: &StartError) -> Fail {
    let later = matches!(
        er,
        StartError::Life(LifeError::Phase(_) | LifeError::Busy(_))
            | StartError::Alloc(Error::Dirty | Error::Busy | Error::InView)
    );
    if !later {
        kprintln!("svc: {} refused by the start path: {er:?}", e.name);
    }
    if later {
        Fail::Later
    } else {
        Fail::Refused
    }
}

/// The next launch booked for a launch-only app, as a start.
fn launch_next() -> Option<Start> {
    let go = super::plaunch::next_start(now_ms() as u32)?;
    Some(Start { index: go.index, entry: go.entry, place: go.place, service: lichen_kcore::svcsup::core_key(go.index) })
}

fn failed(s: &Start, name: &str, f: Fail) {
    let Some(v) = svc() else { return };
    if super::plaunch::owns(s.index) {
        // a launch-only app: "not yet" goes back to the book (bounded there), a refusal answers the SPAWN. The image it read
        // must not be taken for a verified one by a service's retry.
        if matches!(f, Fail::Later) {
            return super::plaunch::deferred(s.index, now_ms() as u32);
        }
        v.staged = None;
        return super::plaunch::refused(s.index, lichen_abi::err::EIO);
    }
    match f {
        // put off too often counts as a failed start (a place never reaped, a heap never scrubbed)
        Fail::Later if v.sup.defer(s.service, now_ms() + DEFER_MS) => {}
        Fail::Later => {
            kprintln!("svc: {name}: start put off too often: failed");
            v.staged = None;
            end(v.sup.start_failed(s.service, now_ms()), name)
        }
        Fail::Refused => {
            v.staged = None;
            end(v.sup.start_failed(s.service, now_ms()), name)
        }
        Fail::Never => {
            v.staged = None;
            end(v.sup.give_up(s.service), name)
        }
    }
}

/// Log how a start or a run ended. A service that was bound in the life that ended broke its calls in flight (EPIPE); one that
/// never bound had none. Either way a new connect finds nothing bound: ENOENT (the line says "EPIPE, then ENOENT" or "ENOENT").
fn end(e: Ended, name: &str) {
    let Some(v) = svc() else { return };
    v.health.observe(&v.sup);
    // the display service follows gfx: a restart closes its window, an end for good brings the diagnostics frame (#790)
    match e {
        Ended::Restarting(lichen_abi::svc::id::GFX) => super::dispsvc::gfx_ended(false),
        Ended::Failed { service: lichen_abi::svc::id::GFX, .. } => super::dispsvc::gfx_ended(true),
        // the block service follows fs: its pid has no access while fs is down, and a restart finds nothing staged (#630)
        Ended::Restarting(lichen_abi::svc::id::FS) | Ended::Failed { service: lichen_abi::svc::id::FS, .. } => {
            super::blk::fs_ended()
        }
        // the entropy source follows rng the same way: no access for a pid that ended (#773)
        Ended::Restarting(lichen_abi::svc::id::RNG) | Ended::Failed { service: lichen_abi::svc::id::RNG, .. } => {
            super::blk::rng_ended()
        }
        #[cfg(feature = "c6-mgr")]
        Ended::Restarting(lichen_abi::svc::id::NET) | Ended::Failed { service: lichen_abi::svc::id::NET, .. } => {
            super::blk::net_ended()
        }
        _ => {}
    }
    match e {
        Ended::Restarting(s) => {
            let (kind, id) = who(s);
            kprintln!("svc: {name} ({kind} {id}) is down, restart due in {} ms", v.sup.restart_in(s, now_ms()))
        }
        // a core app has no id and no endpoint: nothing to break
        Ended::Failed { service: s, .. } if is_core_key(s) => {
            kprintln!("svc: {name} (core app {}) failed for good", s - CORE_KEY)
        }
        Ended::Failed { service: s, bound } => {
            kprintln!("svc: {name} (service {s}) failed for good: {}ENOENT", if bound { "EPIPE, then " } else { "" })
        }
        Ended::Unknown => {}
    }
}

/// How the log names a supervised key: a service by its id, a core app by its process index.
fn who(key: u16) -> (&'static str, u16) {
    if is_core_key(key) {
        ("core app", key - CORE_KEY)
    } else {
        ("service", key)
    }
}

/// A core app is running (#787): no endpoint to bind, the supervisor and the health window hear of it.
fn core_up(index: usize, key: u16, name: &str) {
    if let Some(v) = svc() {
        v.staged = None;
        v.sup.started(key);
        v.health.observe(&v.sup);
    }
    kprintln!("svc: {name} up (core app, process {index})");
}

/// Core 0, from the control reply of a core app's OP_START that core 1 took (a refusal comes as `on_end`).
#[inline(never)]
pub(super) fn on_started(i: usize) {
    let Some(v) = svc() else { return };
    let Some((key, entry)) = v.sup.at_index(i).filter(|&(k, _)| is_core_key(k)) else { return };
    let name = v.table.get(entry).map_or("?", |e| e.name);
    if v.sup.is_starting(key) {
        core_up(i, key, name);
    }
}

/// Bind `service` to the endpoint the kernel gave process `index`. False: the id is still bound to an earlier life.
fn bound(l: Option<&mut crate::smp::Link>, index: usize, service: u16, ep: u32, pid: u32, name: &str) -> bool {
    let ok = match l {
        // a restart: an older binding of this id is a life that ended (the supervisor says this start is the live
        // one), so it is replaced
        Some(l) => crate::ipc::serve::bind_replacing(l, service, ep, index, pid),
        None => crate::ipc::serve::bind(service, ep, index, pid),
    };
    if ok {
        if service == lichen_abi::svc::id::GFX {
            super::dispsvc::gfx_started(pid);
        }
        if service == lichen_abi::svc::id::FS {
            super::blk::fs_started(index, pid);
        }
        if service == lichen_abi::svc::id::RNG {
            super::blk::rng_started(pid);
        }
        // its end is `blk::process_ended`, by process index: on every way out, before the supervisor hears of it (#874)
        if service == lichen_abi::svc::id::AUDIO {
            super::blk::audio_started(index, pid);
        }
        #[cfg(feature = "c6-mgr")]
        if service == lichen_abi::svc::id::NET {
            super::blk::net_started(pid);
        }
        if let Some(v) = svc() {
            v.staged = None;
            v.sup.started(service);
            v.health.observe(&v.sup);
        }
        kprintln!("svc: {name} up (service {service}, process {index})");
    } else {
        kprintln!("svc: {name}: service {service} cannot be bound");
    }
    ok
}

/// Core 0, from the control reply of a service's OP_START: bind its id.
pub(super) fn on_service(l: &mut crate::smp::Link, i: usize, ep: u32, pid: u32) {
    let Some(v) = svc() else { return };
    let Some((service, entry)) = v.sup.at_index(i).filter(|&(k, _)| !is_core_key(k)) else { return };
    let name = v.table.get(entry).map_or("?", |e| e.name);
    if v.sup.is_starting(service) {
        bound(Some(l), i, service, ep, pid, name);
    } else {
        // the process ended before its start reply reached core 0: its endpoint is dead and nothing may bind it. An
        // endpoint-matched unbind never touches a newer life's binding. (Never kill: that would end the next start.)
        kprintln!("svc: {name}: ended before its start reply: endpoint not bound");
        crate::ipc::serve::unbind(l, service, ep);
    }
}

/// Core 0, `health`: whether the boot's GOOD may be written now (#783). True without services (empty table, load-ram).
/// The one line it prints is the marker `tools/sysbundle.py gate-image` looks for: a kernel image with a `Service`
/// entry in its table must carry it (#791), and the stand-in `svc` of the images without services does not.
pub(super) fn may_confirm_good() -> bool {
    if REFUSED.load(Ordering::Relaxed) != 0 {
        if REFUSED.swap(2, Ordering::Relaxed) == 1 {
            kprintln!("svc.gate: GOOD withheld: table refused");
        }
        return false;
    }
    let Some(v) = svc() else { return true };
    let ok = v.health.may_confirm_good();
    if !ok && !v.withheld {
        v.withheld = true;
        kprintln!("svc.gate: GOOD withheld until services are up 10 s");
    }
    ok
}

/// Core 0, `health`, once the boot's GOOD is behind it (#863): Home and the other core apps are restarted from here on when
/// they end, and what ran well for a while has its restarts back (#965). Before it a Home that ends, or a service out of
/// restarts, withholds GOOD, as a bad image must.
pub(super) fn good_written() {
    if let Some(v) = svc() {
        v.sup.good_written();
        kprintln!("svc: GOOD is behind this boot, core apps restart when they end");
    }
}

/// Core 0, from the `svckill` dev command (#797): end the process behind service id `service`. Its end comes back as
/// OP_END and the supervisor schedules the restart like any other end.
#[cfg(feature = "svc-kill")]
pub(super) fn kill(l: &mut crate::smp::Link, service: u16) -> Result<(), lichen_kcore::svckill::Refusal> {
    use lichen_kcore::svckill::Refusal;
    let v = svc().ok_or(Refusal::NoServices)?;
    let i = v.sup.index_of_service(service).ok_or(Refusal::NoService)?;
    match reaper::kill(l, i) {
        Ok(_) => Ok(()),
        Err(StartError::Life(LifeError::Phase(_))) => Err(Refusal::NotRunning),
        Err(_) => Err(Refusal::KillFailed),
    }
}

/// Core 0: process `i` ended (any end), or core 1 refused its start.
pub(super) fn on_end(i: usize) {
    let Some(v) = svc() else { return };
    // a start that ends before its reply also drops the staged image: the next start reads and checks it anew
    v.staged = None;
    // ORDER MATTERS: before `sup.ended` below, which files a life without medium contact as a firmware fault for the boot. The life that touched the medium and then died is a storage failure (#831)
    note_medium(v);
    let e = v.sup.ended(i, now_ms());
    let name = name_of(v, i);
    end(e, name);
    if let Some(v) = svc() {
        note_degraded(v);
    }
}

/// fs's block transfers since the last look belong to fs's running life (#831).
fn note_medium(v: &mut Svc) {
    if super::blk::fs_touched() {
        v.sup.medium_reached(lichen_abi::svc::id::FS);
    }
}

/// Storage went down for good after the medium was reached: the OS goes on and GOOD does not wait for it. One log line (the
/// Status app reads `storage_degraded`, #822).
fn note_degraded(v: &mut Svc) {
    if v.health.storage_degraded() && !v.storage_noted {
        v.storage_noted = true;
        kprintln!("svc.storage: degraded: fs failed for good after reaching the medium; GOOD does not wait for it");
    }
}

/// Whether storage is degraded this boot (#831): fs is out of restarts after it reached the medium.
pub(super) fn storage_degraded() -> bool {
    svc().is_some_and(|v| v.health.storage_degraded())
}

fn name_of(v: &Svc, i: usize) -> &'static str {
    v.sup.at_index(i).and_then(|(_, entry)| v.table.get(entry)).map_or("?", |e| e.name)
}

// ---- the image path ----

/// The flat-image part of the staging block, `n` bytes of it.
fn flat_buf(n: usize) -> Result<&'static mut [u8], Fail> {
    let addr = svc().and_then(|v| v.stage).ok_or(Fail::Refused)?;
    if n > FLAT_MAX {
        return Err(Fail::Refused);
    }
    // SAFETY: the staging block is a live kernel PSRAM block of STAGE_LEN bytes (`stage_block`), mapped while PSRAM is
    // up; core 0 alone uses it, one start at a time, and no other reference to this part is live.
    Ok(unsafe { core::slice::from_raw_parts_mut((addr + FILE_MAX) as *mut u8, FLAT_MAX) })
}

fn stage_block(v: &mut Svc) -> Result<usize, Fail> {
    if let Some(a) = v.stage {
        return Ok(a);
    }
    match crate::psram::alloc_kernel(Kind::Data, STAGE_LEN, Purpose::KernelData, Life::Service) {
        Ok((_, b)) => {
            v.stage = Some(CACHED_BASE + b.off);
            Ok(CACHED_BASE + b.off)
        }
        Err(Error::Dirty) => Err(Fail::Later),
        Err(_) => {
            kprintln!("svc: no staging block");
            Err(Fail::Refused)
        }
    }
}

/// Read, verify and flatten the image of `e` into the staging block; the flat length. Nothing here waits on a service.
fn load(s: &Start, e: &SysImage<'static>) -> Result<usize, Fail> {
    if let Some((_, n)) = svc().and_then(|v| v.staged).filter(|&(en, _)| en as usize == s.entry) {
        return Ok(n);
    }
    let (stage, bundle, room, images) = {
        let v = svc().ok_or(Fail::Refused)?;
        (stage_block(v)?, v.bundle, v.room, v.table.len())
    };
    // what retries and what is for good is `svcsup::retry_of`: a flash read error or a PSRAM bit flip fails a header or a
    // hash once, so those back off; range, place, ELF and manifest checks are deterministic
    // every failure goes through `fail`, which asks `retry_of`: the classification cannot be bypassed
    let fail = |kind: LoadFail, why: core::fmt::Arguments| {
        let (never, fail) = match retry_of(kind) {
            Retry::Backoff => ("", Fail::Refused),
            Retry::ForBoot => (", failed for this boot", Fail::Never),
        };
        kprintln!("svc: {}: {why}: not started{never}", e.name);
        fail
    };
    let mut f = crate::platform::hw::flash::SpiFlash::take().ok_or(Fail::Later)?;
    let mut head = [0u8; 12];
    f.read(bundle, &mut head).map_err(|_| fail(LoadFail::FlashRead, format_args!("bundle header unreadable")))?;
    let total = sysimg::bundle_len(&head, room, images)
        .ok_or_else(|| fail(LoadFail::NoBundle, format_args!("no bundle in the slot")))?;
    let end = e.offset.checked_add(e.length).filter(|&x| x <= total);
    if end.is_none() || e.length as usize > FILE_MAX {
        return Err(fail(LoadFail::OutsideBundle, format_args!("the image is outside the bundle")));
    }
    // SAFETY: the staging block's file part, live and used by core 0 alone, one start at a time.
    let file = unsafe { core::slice::from_raw_parts_mut(stage as *mut u8, e.length as usize) };
    f.read(bundle + e.offset, file).map_err(|_| fail(LoadFail::FlashRead, format_args!("flash read failed")))?;
    drop(f);
    let slot_len = e.slot().map_or(0, |sl| sl.len);
    let out = flat_buf(0).map_err(|_| fail(LoadFail::NoStaging, format_args!("no staging")))?;
    let out = &mut out[..slot_len.min(FLAT_MAX)];
    // the verify, ELF and manifest checks are cold code (KCOLD, #793): they run once per start
    let mut c = ColdLoad {
        entry: e,
        file: file.as_ptr(),
        file_len: file.len(),
        out: out.as_mut_ptr(),
        out_len: out.len(),
        image_len: 0,
        pc: 0,
        why: [0; 40],
        why_len: 0,
        #[cfg(feature = "blk")]
        want: core::ptr::null(),
        #[cfg(feature = "blk")]
        want_len: 0,
        #[cfg(feature = "blk")]
        place: 0,
        #[cfg(feature = "blk")]
        grant: core::mem::MaybeUninit::uninit(),
        #[cfg(feature = "blk")]
        moves: core::ptr::null(),
        #[cfg(feature = "blk")]
        moves_len: 0,
    };
    let code = load_cold(&mut c).map_err(|_| fail(LoadFail::ColdNotReady, format_args!("cold code not installed")))?;
    if let Err(kind) = lichen_kcore::svcsup::cold_result(code) {
        return Err(match kind {
            LoadFail::HashMismatch => fail(kind, format_args!("SHA-256 differs from the table")),
            LoadFail::NoPlace => fail(kind, format_args!("no such system place")),
            LoadFail::Manifest => fail(kind, format_args!("manifest differs from the table entry")),
            _ => {
                let why = core::str::from_utf8(&c.why[..c.why_len]).unwrap_or("?");
                fail(kind, format_args!("ELF refused ({why})"))
            }
        });
    }
    if c.pc != 0 {
        kprintln!("svc: {} loaded by cold code at {:#x}", e.name, c.pc);
    }
    let app_len = c.image_len;
    if let Some(v) = svc() {
        v.staged = Some((s.entry as u8, app_len));
    }
    Ok(app_len)
}

/// A checked card image: the place it is linked for, its grant and flat bytes (in the staging block, until the next load).
#[cfg(feature = "blk")]
pub(super) struct Card<'a> {
    pub place: usize,
    pub grant: lichen_kcore::grant::Grant,
    pub image: &'static mut [u8],
    /// The checked table of words that move with it (`moves`, #756), in the file.
    pub moves: Option<&'a [u8]>,
}

/// Checks and flattens the app image `file`, installed as `id`, with the same cold code as a table image. `Err`:
/// `Ok(None)` no staging block yet (try again), else why it is refused (`svcsup::COLD_*`).
#[cfg(feature = "blk")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn load_card<'a>(file: &'a [u8], id: &str) -> Result<Card<'a>, Option<i32>> {
    let v = svc().ok_or(None)?;
    stage_block(v).map_err(|_| None)?;
    // the staging block is about to hold this image, not a service's verified one
    v.staged = None;
    let out = flat_buf(FLAT_MAX).map_err(|_| None)?;
    let mut c = ColdLoad {
        entry: core::ptr::null(),
        file: file.as_ptr(),
        file_len: file.len(),
        out: out.as_mut_ptr(),
        out_len: FLAT_MAX,
        image_len: 0,
        pc: 0,
        why: [0; 40],
        why_len: 0,
        want: id.as_ptr(),
        want_len: id.len(),
        place: 0,
        grant: core::mem::MaybeUninit::uninit(),
        moves: core::ptr::null(),
        moves_len: 0,
    };
    match load_cold(&mut c) {
        Ok(COLD_OK) => {
            // SAFETY: the cold code wrote the grant before it returned COLD_OK.
            let grant = unsafe { c.grant.assume_init() };
            // SAFETY: not null, it is the part of `file` that the cold code found and checked.
            let moves = (!c.moves.is_null()).then(|| unsafe { core::slice::from_raw_parts(c.moves, c.moves_len) });
            Ok(Card { place: c.place, grant, image: &mut out[..c.image_len], moves })
        }
        Ok(code) => Err(Some(code)),
        Err(_) => Err(None),
    }
}

// ---- the cold part of the image path (KCOLD, #793) ----

/// What the resident `load` hands the cold code, and gets back. Plain scalars and pointers: the entry is `extern "C"`.
#[repr(C)]
pub struct ColdLoad {
    entry: *const SysImage<'static>,
    file: *const u8,
    file_len: usize,
    out: *mut u8,
    out_len: usize,
    image_len: usize,
    /// An address inside the cold function while it ran (0 when it ran resident): the boot line that proves where it ran.
    pc: usize,
    /// The Debug text of an ELF refusal.
    why: [u8; 40],
    why_len: usize,
    /// A card image (`entry` null): the id it must name, and what the cold code found. Only the images with the card
    /// driver can have one; the others have no cold memory either, and no room for its checks (#658).
    #[cfg(feature = "blk")]
    want: *const u8,
    #[cfg(feature = "blk")]
    want_len: usize,
    #[cfg(feature = "blk")]
    place: usize,
    #[cfg(feature = "blk")]
    grant: core::mem::MaybeUninit<lichen_kcore::grant::Grant>,
    /// The table of `Card::moves`, null without one.
    #[cfg(feature = "blk")]
    moves: *const u8,
    #[cfg(feature = "blk")]
    moves_len: usize,
}

use lichen_kcore::svcsup::{COLD_ELF, COLD_HASH, COLD_MANIFEST, COLD_OK, COLD_PLACE};

/// Fixed buffer for `{:?}` of an error, truncated rather than failing.
struct Text<'a>(&'a mut [u8], usize);

impl core::fmt::Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.0.len() - self.1);
        self.0[self.1..self.1 + n].copy_from_slice(&s.as_bytes()[..n]);
        self.1 += n;
        Ok(())
    }
}

/// An app from the card (#634): admitted by `elf::load_installed`, the check a launch and an install share.
#[cfg(feature = "blk")]
#[inline(always)]
fn cold_card(c: &mut ColdLoad) -> i32 {
    // SAFETY: as `cold_load`; `want` is the caller's id of `want_len` bytes.
    let (file, out, want) = unsafe {
        (
            core::slice::from_raw_parts(c.file, c.file_len),
            core::slice::from_raw_parts_mut(c.out, c.out_len),
            core::slice::from_raw_parts(c.want, c.want_len),
        )
    };
    let (place, app) = match elf::load_installed(file, want, out) {
        Ok(a) => a,
        Err(elf::CardError::Place) => return COLD_PLACE,
        Err(elf::CardError::App(_)) => return COLD_ELF,
        Err(elf::CardError::Name) => return COLD_MANIFEST,
    };
    (c.place, c.image_len) = (place, app.image_len);
    if let Some(t) = app.moves {
        (c.moves, c.moves_len) = (t.as_ptr(), t.len());
    }
    c.grant.write(app.grant);
    COLD_OK
}

/// Verify the image bytes against the table, flatten the ELF, check its manifest against the entry.
#[inline(always)]
fn cold_load(c: &mut ColdLoad) -> i32 {
    #[cfg(feature = "blk")]
    if c.entry.is_null() {
        return cold_card(c);
    }
    // SAFETY: the resident caller built `c` from live slices (the staging block's file and flat parts, the table entry) that
    // stay valid and unaliased for this call; core 0 alone, one start at a time.
    let (e, file, out) = unsafe {
        (&*c.entry, core::slice::from_raw_parts(c.file, c.file_len), core::slice::from_raw_parts_mut(c.out, c.out_len))
    };
    #[cfg(all(target_arch = "riscv32", feature = "kcold"))]
    // SAFETY: reads the program counter, nothing else.
    unsafe {
        core::arch::asm!("auipc {0}, 0", out(reg) c.pc, options(nomem, nostack));
    }
    if e.verify_bytes(file).is_err() {
        return COLD_HASH;
    }
    let Some(slot) = e.slot() else { return COLD_PLACE };
    let app = match elf::load(file, &slot, Origin::System, out) {
        Ok(a) => a,
        Err(er) => {
            let mut t = Text(&mut c.why, 0);
            let _ = core::fmt::Write::write_fmt(&mut t, format_args!("{er:?}"));
            c.why_len = t.1;
            return COLD_ELF;
        }
    };
    let m: &Manifest = &app.manifest;
    if e.check_manifest(m).is_err() {
        return COLD_MANIFEST;
    }
    c.image_len = app.image_len;
    COLD_OK
}

crate::kcold_fn!(1, __kcold_entry_1, load_cold(c: *mut ColdLoad) -> i32 {
    // SAFETY: `load` passes the address of its own live `ColdLoad`.
    cold_load(unsafe { &mut *c })
});
