//! The reaper and core 0's side of the process lifecycle (#659 W2 A): PSRAM apps placed, started, killed and given
//! back. Core 0, thread context only (the PSRAM allocator's rule, `psram::with`); core 1's side is `loader::control`
//! and `sched::end_proc`. The state machine and the counters are `lichen_kcore::life` (host-tested).
//!
//! - **Start:** `prepare` checks the image against its link place (`life::link_slot`, `image::validate`,
//!   `image::psram_place`), sets the owner's quota, takes the two blocks at the place (`psram::alloc_at`: zeroed),
//!   copies the image in (`psram::load_image`: both ICaches synced), grants both blocks for hart 1 and builds the view
//!   from those grants (`psram::view`, #670). A grant above the default heap (#750, `lichen_kcore::heap`) adds a third
//!   block, the heap block, first-fit in the data band, to the quota, the grants and the view. Before OP_PROCS the
//!   result goes straight into core 1's table (`start_boot`), later through the hand-off cell and OP_START (`start`).
//!   A start that fails on core 0 gives its blocks back at once (they were never in a view).
//! - **End:** core 1 drops the process's view on its own hart (`pmp::view_dropped`) and reports the end (OP_END);
//!   `ended` books it, and `poll` retries `psram::release_owner` until hart 1 has published the drop with a verified
//!   PMP reload (#664). It frees every block of the owner, the heap block with the place's two, whatever the end
//!   (exit, fault, kill, a refused start). Only then is the place free again, so an owner id never carries two lives
//!   (review-664 F4).
//! - **Identity:** place = core 1 process index = palloc owner: one live instance per image (an app from the
//!   card may have been moved to its place before it comes here, `moves`, #756).
//! - **Groups (#749):** the image header's place len picks the group (`life::link_group`); the book holds the group's
//!   other places for the process's whole life, its quota is its two blocks (`life::quota`).
#![cfg_attr(feature = "check-a", allow(dead_code))]
use crate::global::Global;
use crate::loader::{self, Prepared, STACK_RESERVE};
use crate::platform;
use crate::psram;
use crate::sched::{Kernel, MAX_PROCS};
use crate::smp::{self, Link, Msg};
use lichen_kcore::grant::Grant;
use lichen_kcore::heap::{self, Heap};
use lichen_kcore::image::{psram_place, validate, LoadError, PlaceError, Slot};
use lichen_kcore::life::{self, Book, Counters, LifeError, Phase, Reap, Snap, CTL_OK};
use lichen_kcore::palloc::{Error, Kind, Life, Purpose};
use lichen_kcore::sched::End;

/// How long core 0 waits for room in the control queue; core 1 takes a request at every trap (1 ms tick).
const CTL_MS: u64 = 100;

#[derive(PartialEq, Eq, Debug)]
pub enum StartError {
    Life(LifeError),
    Place(PlaceError),
    Image(LoadError),
    Alloc(Error),
    /// The copy or the cache sync failed: the code must not run.
    Code,
    /// A heap grant over `heap::CAP` (#750), or a heap block outside its half of the band.
    Heap,
    /// #755: an SD app's heap grant over `SD_HEAP_MAX` (a system one's over `SYS_HEAP_MAX`, #917), or no room for an SD
    /// block in the SD half of the band. The system half is never used for it, so system apps keep their heap room
    /// whatever SD apps hold.
    HeapBudget,
}
impl From<LifeError> for StartError {
    fn from(e: LifeError) -> Self {
        StartError::Life(e)
    }
}
impl From<Error> for StartError {
    fn from(e: Error) -> Self {
        StartError::Alloc(e)
    }
}

// Uninitialised in .bss and written at its first use: `Book::new()` is not all zero bytes, so a plain static would take
// 276 B of the loaded image (#792: MAX_PROCS 16, the load-ram window's edge).
static BOOK: Global<core::mem::MaybeUninit<Book<MAX_PROCS>>> = Global::new(core::mem::MaybeUninit::uninit());
static BOOK_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Core 0's book. Halts off core 0 or inside a trap handler, like the allocator it drives.
fn book() -> &'static mut Book<MAX_PROCS> {
    if smp::hartid() != 0 || crate::global::in_trap() {
        platform::enter_fatal();
        crate::kprintln!("KERNEL: reaper used off core 0's thread context: halting");
        platform::exit(4);
    }
    // SAFETY: core 0 outside any trap handler (checked above), and no caller keeps the reference across a call here;
    // the cell is written at the first use, before the reference is made.
    unsafe {
        let b = BOOK.get();
        if !BOOK_READY.load(core::sync::atomic::Ordering::Relaxed) {
            b.write(Book::new());
            BOOK_READY.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        b.assume_init_mut()
    }
}

/// The group `img` asks for at place `i` (`life::group_for`, #749); `prepare` validates the whole header against it.
fn group(i: usize, img: &[u8]) -> Result<(Slot, u32), StartError> {
    life::group_for(i, img).map_err(|e| match e {
        life::GroupRefusal::Image(e) => StartError::Image(e),
        life::GroupRefusal::Life(e) => StartError::Life(e),
    })
}

/// Place, load and view `img` for place `i`, group `slot` (see the module doc). On an error nothing of it is left. Built
/// into the kernel image: the flash origin, no manifest yet (#634), so `Grant::builtin` and an in-place heap.
pub fn prepare(i: usize, slot: Slot, name: &'static str, img: &[u8]) -> Result<Prepared, StartError> {
    prepare_with(i, slot, name, img, Grant::builtin())
}

/// `prepare` with the grant the process runs under: a heap grant above the default gets a heap block (#750).
pub fn prepare_with(
    i: usize,
    slot: Slot,
    name: &'static str,
    img: &[u8],
    grant: Grant,
) -> Result<Prepared, StartError> {
    let place = psram_place(&slot, psram::EXEC_ARENA, psram::DATA_ARENA, &[]).map_err(StartError::Place)?;
    prepare_placed(i, slot, name, img, grant, place.blocks(), false)
}

/// Process `i`, a system service (ADR-001 section 6) placed in system place `place` of the system window
/// (`elf::system_blocks`), or, without `svc`, a core app (#787) placed at app place `place` (#814), under the grant its table entry gives. `img` is the flat image `elf::load`
/// made. A service gets the endpoint core 0 binds its id to; a core app has none.
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub fn prepare_system(
    i: usize,
    place: usize,
    name: &'static str,
    img: &[u8],
    grant: Grant,
    svc: bool,
) -> Result<Prepared, StartError> {
    if !svc {
        // a core app is linked for its app-window place 0-2 (#814: the system window is services only): the app path, at
        // system origin under its table grant
        let slot = lichen_kcore::life::link_slot(place).ok_or(StartError::Place(PlaceError::Window))?;
        let blocks = lichen_kcore::life::link_blocks(place).ok_or(StartError::Place(PlaceError::Window))?;
        return prepare_placed(i, slot, name, img, grant, blocks, false);
    }
    let slot = lichen_kcore::elf::system_slot(place).ok_or(StartError::Place(PlaceError::Window))?;
    let blocks = lichen_kcore::elf::system_blocks(place).ok_or(StartError::Place(PlaceError::Window))?;
    prepare_placed(i, slot, name, img, grant, blocks, svc)
}

/// `prepare_with` for the blocks `blocks` (the `alloc_at` requests: text, then data) the image is linked at.
fn prepare_placed(
    i: usize,
    slot: Slot,
    name: &'static str,
    img: &[u8],
    grant: Grant,
    blocks: [(Kind, usize, usize); 2],
    svc: bool,
) -> Result<Prepared, StartError> {
    let (entry, start) = validate(img, &slot).map_err(StartError::Image)?;
    let block = heap::block_len_for(grant.limits.heap_max, svc).map_err(|_| StartError::Heap)?;
    if !heap::origin_fits(grant.limits.heap_max, grant.origin) {
        return Err(StartError::HeapBudget);
    }
    // the quota is the blocks plus the heap block, exactly: a second heap block is over it; text and data are each
    // their own size class for a system place (#789)
    psram::set_quota(i, slot.len + slot.data_len + block.unwrap_or(0))?;
    let viewed = (|| {
        // the heap block first: a start it refuses (`Dirty`, its range waits for the scrub) takes nothing else
        let heaped = match block {
            Some(len) => Some(heap_block(i, len, &grant, svc)?),
            None => None,
        };
        let (hx, _) = psram::alloc_at(i, blocks[0].0, blocks[0].1, blocks[0].2)?;
        let (hd, _) = psram::alloc_at(i, blocks[1].0, blocks[1].1, blocks[1].2)?;
        if !psram::load_image(i, hx, img) {
            return Err(StartError::Code);
        }
        let (Some(gx), Some(gd)) = (psram::grant(i, hx, 1), psram::grant(i, hd, 1)) else {
            return Err(StartError::Alloc(Error::BadHandle));
        };
        let Some((hh, h)) = heaped else {
            let h = Heap::in_place(start, slot.data, slot.data_len, STACK_RESERVE);
            return Ok((psram::view(&[gx.region(), gd.region()], &[gx, gd], &mut None)?, h));
        };
        let gh = psram::grant(i, hh, 1).ok_or(StartError::Alloc(Error::BadHandle))?;
        Ok((psram::view(&[gx.region(), gd.region(), gh.region()], &[gx, gd, gh], &mut None)?, h))
    })();
    match viewed {
        Ok((view, heap)) => {
            let abi = lichen_kcore::image::header_abi(img).unwrap_or(0);
            Ok(Prepared { name, abi, grant, slot, entry, heap, image_len: img.len(), view, svc })
        }
        Err(e) => {
            // Never in a view: release_owner frees at once (no hart to wait for).
            if psram::release_owner(i).is_err() {
                crate::kprintln!("reaper: place {i} kept its blocks after a failed start");
            }
            Err(e)
        }
    }
}

/// Process `i`'s heap block of `len` bytes for `grant` (#750): first-fit in its origin's half of the band (#755: an SD
/// app that finds no room there is refused `HeapBudget`), zeroing at most one chunk now (`Dirty` otherwise, #750 L3:
/// retry the start). On an error the caller's reap frees it.
fn heap_block(
    i: usize,
    len: usize,
    grant: &Grant,
    svc: bool,
) -> Result<(lichen_kcore::palloc::Handle, Heap), StartError> {
    let (req, within) = (grant.limits.heap_max as usize, heap::band(grant.origin));
    let (hh, b) = match psram::alloc_scrubbed(i, Kind::Data, req, Purpose::AppHeap, Life::Process, within) {
        Err(Error::NoSpace) if grant.origin == lichen_abi::manifest::Origin::Sd => return Err(StartError::HeapBudget),
        r => r?,
    };
    if b.len != len
        || !heap::in_band_min(b.off, b.len, grant.origin, if svc { heap::SVC_BLOCK_MIN } else { heap::BLOCK_MIN })
    {
        return Err(StartError::Heap);
    }
    // the U range is the block's cached alias, the region its grant (and so the view) carries (`palloc::u_region`)
    Ok((hh, Heap::in_block(heap::u_base(b.off), b.len)))
}

/// Before OP_PROCS: start `img` as process `i` straight in core 1's table `k` (core 1 does not use it yet).
pub fn start_boot(
    k: &mut Kernel,
    i: usize,
    name: &'static str,
    img: &[u8],
    args: [usize; 4],
) -> Result<(), StartError> {
    let p = retrying(BOOT_WAIT_MS, || {
        let (slot, places_log2) = group(i, img)?;
        book().begin_group(i, places_log2)?;
        prepare(i, slot, name, img).inspect_err(|_| {
            let _ = book().start_failed(i);
        })
    })?;
    if loader::install(k, i, p, args).is_err() {
        // A free slot before core 1 ran: cannot happen. The view (hart 1's) cannot be dropped here on core 0.
        crate::kprintln!("KERNEL: core 1's slot {i} refused a boot start: halting");
        platform::exit(4);
    }
    book().started_at_boot(i)?;
    Ok(())
}

/// Before OP_PROCS: start the verified, flat service image `img` as process `i` at system place `place`, straight in
/// core 1's table `k`. Returns the endpoint id and pid core 0 binds the service id to (`ipc::serve::bind`).
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub fn start_boot_service(
    k: &mut Kernel,
    i: usize,
    place: usize,
    name: &'static str,
    img: &[u8],
    grant: Grant,
) -> Result<(u32, u32), StartError> {
    boot_system(k, i, place, name, img, grant, true)?;
    loader::receive_end(k, i).ok_or(StartError::Alloc(Error::BadHandle))
}

/// `start_boot_service` for a core app (#787): process `i` (0-2) at system place `place`, no endpoint.
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub fn start_boot_coreapp(
    k: &mut Kernel,
    i: usize,
    place: usize,
    name: &'static str,
    img: &[u8],
    grant: Grant,
) -> Result<(), StartError> {
    boot_system(k, i, place, name, img, grant, false)
}

fn boot_system(
    k: &mut Kernel,
    i: usize,
    place: usize,
    name: &'static str,
    img: &[u8],
    grant: Grant,
    svc: bool,
) -> Result<(), StartError> {
    let p = retrying(BOOT_WAIT_MS, || {
        book().begin_group(i, 0)?;
        prepare_system(i, place, name, img, grant, svc).inspect_err(|_| {
            let _ = book().start_failed(i);
        })
    })?;
    if loader::install(k, i, p, [0; 4]).is_err() {
        crate::kprintln!("KERNEL: core 1's slot {i} refused a boot start: halting");
        platform::exit(4);
    }
    book().started_at_boot(i)?;
    Ok(())
}

/// Whether place `i` is free to start a process: its last life is reaped.
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub fn place_free(i: usize) -> bool {
    book().phase(i) == Some(Phase::Free)
}

/// The place for the flat card image `img`, linked for place `own` (`moves::pick`, #756), and how many places it takes.
/// None when its header asks for no group of places.
#[cfg_attr(not(feature = "blk"), allow(dead_code))]
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn pick(own: usize, img: &[u8], can_move: bool) -> Option<(lichen_kcore::moves::Pick, usize)> {
    let (_, k) = life::group_for(own, img).ok()?;
    let book = book();
    Some((lichen_kcore::moves::pick(own, k, can_move, |i| book.held(i)), 1 << k))
}

/// An app from the card is still being cleaned up (`moves::cleaning`, #756).
#[cfg_attr(not(feature = "blk"), allow(dead_code))]
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn cleaning() -> bool {
    let book = book();
    lichen_kcore::moves::cleaning(|i| book.held(i))
}

/// On the running core 1: start service process `i` from a verified, flat image (prepared here, installed there at its
/// next trap, OP_START). The reply carries its endpoint and pid (`Event::Service`). One attempt, never a wait
/// (invariant 12): `LifeError::Busy` (the place is not reaped yet) and `Alloc(Dirty)` are "not yet" for the caller.
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub fn start_service(
    l: &mut Link,
    i: usize,
    place: usize,
    name: &'static str,
    img: &[u8],
    grant: Grant,
) -> Result<(), StartError> {
    start_system(l, i, place, name, img, grant, true)
}

/// `start_service` for a core app (#787): its reply is a plain `Event::Started(i, true)`, there is no endpoint.
#[cfg_attr(
    any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
    allow(dead_code)
)]
pub fn start_coreapp(
    l: &mut Link,
    i: usize,
    place: usize,
    name: &'static str,
    img: &[u8],
    grant: Grant,
) -> Result<(), StartError> {
    start_system(l, i, place, name, img, grant, false)
}

#[cfg_attr(not(feature = "blk"), allow(dead_code))]
/// Start an installed card app as process `i` (its first place) under its own grant, in the group its image header names
/// (#749, #639): the image is linked for place `i` or was moved there (`elf::load_installed` admitted it, #756), the
/// book holds the group's other places for its life, and a place of the group that is not free is `Busy` (a later try).
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn start_card(l: &mut Link, i: usize, name: &'static str, img: &[u8], grant: Grant) -> Result<(), StartError> {
    start_placed(l, i, name, img, [0; 4], grant)
}

fn start_system(
    l: &mut Link,
    i: usize,
    place: usize,
    name: &'static str,
    img: &[u8],
    grant: Grant,
    svc: bool,
) -> Result<(), StartError> {
    book().begin_group(i, 0)?;
    let p = prepare_system(i, place, name, img, grant, svc).inspect_err(|_| {
        let _ = book().start_failed(i);
    })?;
    send_start(l, i, p, [0; 4])
}

// prod calls this once its console has run/kill commands (#660-c, W3 D); the check-b lifecycle rows do now.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
/// Start `img` as process `i` on the running core 1: prepared here, installed there at its next trap (OP_START). The
/// outcome comes back as a control reply (`on_reply`).
///
/// One attempt: a heap block still waiting for the scrub comes back `Dirty` (rev-634i2 L4: the console path never
/// busy-waits core 0; the caller reports a retryable error). `start_waiting` retries.
pub fn start(l: &mut Link, i: usize, name: &'static str, img: &[u8], args: [usize; 4]) -> Result<(), StartError> {
    start_with(l, i, name, img, args, Grant::builtin())
}

/// `start`, retried after scrub passes while `Dirty` (`retrying`): for check builds, whose drivers may wait.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
pub fn start_waiting(
    l: &mut Link,
    i: usize,
    name: &'static str,
    img: &[u8],
    args: [usize; 4],
) -> Result<(), StartError> {
    retrying(CHECK_WAIT_MS, || start(l, i, name, img, args))
}

/// How long a launcher waits for the scrub passes of a heap block that is still dirty, from the scrub's own work: one
/// 32 KB pass per 1 ms tick (`SCRUB_PASS`, `SCRUB_GAP_US`) is 32 MB/s, so the largest heap grant (`HEAP_GRANT_MAX`,
/// 8 MiB) is 256 passes, about 260 ms, and a full queue of ranges ahead of it (the comment at `scrub_pass`: 16 MB in
/// about 0.5 s) adds about 520 ms. A check build's launcher waits `CHECK_WAIT_MS` (1 s, covers that sum); the boot
/// start, before core 1 runs and long before the RWDT handover, waits `BOOT_WAIT_MS` (2 s, twice it). The console path
/// never waits (`start`).
const CHECK_WAIT_MS: u64 = 1000;
const BOOT_WAIT_MS: u64 = 2000;

/// `attempt` again after a scrub pass while it fails `Dirty` (rev-750 L5, `procman::retry_dirty`): after boot every heap
/// page is dirty, so the first start of an app with a heap block is only too early, not refused. The pass is the one
/// `poll` runs, here run by the launcher itself (a start is retried only after a pass really ran, so the 1 ms pacing
/// holds) because core 0's serve loop is not turning while it waits: core 1's calls queue for at most `wait_ms`. It
/// gives up after that, with the `Dirty` error.
fn retrying<T>(wait_ms: u64, mut attempt: impl FnMut() -> Result<T, StartError>) -> Result<T, StartError> {
    let deadline = after(wait_ms);
    lichen_kcore::procman::retry_dirty(
        &mut attempt,
        |e| *e == StartError::Alloc(Error::Dirty),
        || {
            while !scrub_pass() {
                if crate::platform::hw::clint::mtime() >= deadline {
                    return false;
                }
            }
            true
        },
    )
}

// The check-b heap rows (#750) start the rogue with a heap grant; prod has no manifests yet (#634).
#[cfg_attr(not(feature = "check"), allow(dead_code))]
/// `start` under `grant` (`prepare_with`).
pub fn start_with(
    l: &mut Link,
    i: usize,
    name: &'static str,
    img: &[u8],
    args: [usize; 4],
    grant: Grant,
) -> Result<(), StartError> {
    start_bound(l, i, name, img, args, grant, None)
}

/// `start_with` for a role's process whose service id the kernel already bound to its endpoint (`bound`: id,
/// endpoint): when the start fails, the binding goes with it (rev-634i2 L2), so no client queues on an endpoint nothing will serve. A
/// start core 1 refuses later ends like any process end (`Router::ended` unbinds by place).
#[cfg_attr(not(feature = "check"), allow(dead_code))]
pub fn start_bound(
    l: &mut Link,
    i: usize,
    name: &'static str,
    img: &[u8],
    args: [usize; 4],
    grant: Grant,
    bound: Option<(u16, u32)>,
) -> Result<(), StartError> {
    let r = start_placed(l, i, name, img, args, grant);
    if let (Err(_), Some((service, ep))) = (&r, bound) {
        crate::ipc::serve::unbind(l, service, ep);
    }
    r
}

fn start_placed(
    l: &mut Link,
    i: usize,
    name: &'static str,
    img: &[u8],
    args: [usize; 4],
    grant: Grant,
) -> Result<(), StartError> {
    let (slot, places_log2) = group(i, img)?;
    book().begin_group(i, places_log2)?;
    let p = prepare_with(i, slot, name, img, grant).inspect_err(|_| {
        let _ = book().start_failed(i);
    })?;
    send_start(l, i, p, args)
}

/// Hand `p` to core 1 and ask it to install it (OP_START); the reply books the start.
fn send_start(l: &mut Link, i: usize, p: Prepared, args: [usize; 4]) -> Result<(), StartError> {
    // From here the view must reach core 1: it was built for hart 1, and only hart 1 can drop it.
    if loader::post(i, p).is_err() {
        crate::kprintln!("KERNEL: hand-off cell {i} taken while its place was free: halting");
        platform::exit(4);
    }
    let a = [i as u32, args[0] as u32, args[1] as u32, args[2] as u32, args[3] as u32, 0];
    let seq = l.next_seq();
    // Only the reply to this request books the start (review-659-2c M1: a late reply of the last life must not).
    book().sent(i, seq)?;
    if !l.ctl_send(Msg { op: smp::OP_START, seq, a }, after(CTL_MS)) {
        crate::kprintln!("KERNEL: core 1 takes no control request: halting");
        platform::exit(5);
    }
    Ok(())
}

// prod calls this once its console has run/kill commands (#660-c, W3 D); the check-b lifecycle rows do now.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
/// Ask core 1 to end process `i`. Ok(false): a kill is already on its way. The end comes as OP_END.
pub fn kill(l: &mut Link, i: usize) -> Result<bool, StartError> {
    if !book().kill(i)? {
        return Ok(false);
    }
    ctl(l, smp::OP_KILL, i);
    Ok(true)
}

// prod calls this once its console has run/kill commands (#660-c, W3 D); the check-b lifecycle rows do now.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
/// Ask core 1 for process `i`'s snapshot (the reply: `Event::Snap`, whose message carries the returned seq).
pub fn snap(l: &mut Link, i: usize) -> u32 {
    ctl(l, smp::OP_SNAP, i)
}

fn ctl(l: &mut Link, op: u32, i: usize) -> u32 {
    let seq = l.next_seq();
    if !l.ctl_send(Msg { op, seq, a: [i as u32, 0, 0, 0, 0, 0] }, after(CTL_MS)) {
        crate::kprintln!("KERNEL: core 1 takes no control request: halting");
        platform::exit(5);
    }
    seq
}

fn after(ms: u64) -> u64 {
    crate::platform::hw::clint::mtime() + crate::timebase::us_to_ticks(ms * 1000)
}

/// What a control reply said.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// OP_START: installed (true) or refused (false: the place goes to its reap).
    Started(usize, bool),
    /// OP_START of a service: installed, with its endpoint id and pid for the router.
    Service(usize, u32, u32),
    /// OP_START of a system core app: installed, with its pid (#841).
    Core(usize, u32),
    /// OP_KILL: core 1's answer (`life::CTL_*`).
    Kill(usize, u32),
    Snap(Snap),
    /// A reply that matches no request.
    Unknown(Msg),
}

/// Book core 1's reply to a control request.
pub fn on_reply(m: Msg) -> Event {
    let (i, code) = (m.a[0] as usize, m.a[1]);
    match m.op & !smp::REPLY {
        smp::OP_START if book().started(i, code == CTL_OK, m.seq).is_ok() => match (code == CTL_OK, m.a[2]) {
            (true, ep) if ep != 0 => Event::Service(i, ep, m.a[3]),
            (true, 0) if m.a[3] != 0 => Event::Core(i, m.a[3]),
            (ok, _) => Event::Started(i, ok),
        },
        smp::OP_KILL => Event::Kill(i, code),
        smp::OP_SNAP => Snap::decode(m.a).map_or(Event::Unknown(m), Event::Snap),
        _ => Event::Unknown(m),
    }
}

/// Core 1 reported process `i`'s end: its place waits for the reap (`poll`).
pub fn ended(i: usize, end: End) {
    // An end that overtook its OP_START reply (another queue) books the start too (`Book::ended`).
    if let Err(e) = book().ended(i, end) {
        crate::kprintln!("reaper: end of process {i} out of phase ({e:?})");
    }
}

/// mtime ticks the last successful `release_owner` in `poll` took, and the longest scrub pass since `scrub_max_us`
/// was last read (check builds: the heap rows read them).
#[cfg(feature = "check")]
static LAST_REAP: Global<u64> = Global::new(0);
#[cfg(feature = "check")]
static SCRUB_MAX: Global<u64> = Global::new(0);

/// The time the last reap that went through took, in µs (check builds, core 0's thread context).
#[cfg(feature = "check")]
pub fn last_reap_us() -> u64 {
    // SAFETY: core 0's thread context (the reaper's rule); read once, no reference kept.
    crate::timebase::ticks_to_us(unsafe { *LAST_REAP.get() })
}

/// The longest scrub pass since the last call, in µs; resets it (check builds, core 0's thread context).
#[cfg(feature = "check")]
pub fn scrub_max_us() -> u64 {
    // SAFETY: as `last_reap_us`.
    crate::timebase::ticks_to_us(core::mem::take(unsafe { SCRUB_MAX.get() }))
}

/// Try the reap of every place waiting for it. Returns the mask of places freed by this call.
pub fn poll() -> u32 {
    let mut freed = 0;
    for i in 0..MAX_PROCS {
        if book().phase(i) != Some(Phase::Reaping) {
            continue;
        }
        #[cfg(feature = "check")]
        let t0 = crate::platform::hw::clint::mtime();
        let r = match psram::release_owner(i) {
            Ok(zeroed) => {
                // The heap rows' PERF line (#750, rev-750 L3): how long one reap holds core 0's serve loop.
                #[cfg(feature = "check")]
                // SAFETY: core 0's thread context, like `book()`; no reference to the cell is kept.
                unsafe {
                    *LAST_REAP.get() = crate::platform::hw::clint::mtime() - t0
                };
                Reap::Done { zeroed }
            }
            // Hart 1 has not published the drop yet (or its shadow still shows the view): next time.
            Err(Error::InView | Error::Visible) => Reap::Wait,
            Err(e) => {
                // Once per life: poll runs every serve round (review-659-2c L4).
                if book().first_failure(i) {
                    crate::kprintln!("reaper: place {i} not reaped: {e:?}");
                }
                Reap::Wait
            }
        };
        if book().reaped(i, r) == Ok(true) {
            freed |= 1 << i;
        }
    }
    let _ = scrub_pass();
    freed
}

/// The mtime of the last scrub pass that ran (`scrub_pass`).
static SCRUB_LAST: Global<u64> = Global::new(0);

/// One budgeted pass of the deferred zeroing (#750 L3), at most one per `SCRUB_GAP_US`: a large freed block is zeroed
/// in 32 KB passes, never in one reap. A fault on core 1 that overlaps a pass costs it about 12 µs (c25a1f54: only
/// faults while the queue was non-empty, in pairs), so the passes are paced to one per 1 ms tick: core 0's PSRAM write
/// duty while draining drops from nearly all of the time to about 30%, and a 16 MB queue drains in about 0.5 s.
fn scrub_pass() -> bool {
    let now = crate::platform::hw::clint::mtime();
    // SAFETY: core 0's thread context, like `book()`; no reference to the cell is kept.
    let last = unsafe { SCRUB_LAST.get() };
    if now.wrapping_sub(*last) < crate::timebase::us_to_ticks(SCRUB_GAP_US) {
        return false;
    }
    *last = now;
    psram::scrub_some();
    #[cfg(feature = "check")]
    {
        let dt = crate::platform::hw::clint::mtime() - now;
        // SAFETY: as above.
        let m = unsafe { SCRUB_MAX.get() };
        *m = (*m).max(dt);
    }
    scrub_report();
    true
}

/// The least time between two scrub passes (the 1 ms tick).
const SCRUB_GAP_US: u64 = 1000;

/// Whether the first scrub fallback and the first failed zeroing pass were logged (rev-750 L4, L6): once each per boot.
static SCRUB_LOGGED: Global<(bool, bool)> = Global::new((false, false));

/// Log the first fallback (a large range the full queue could not take) and the first failed zeroing pass.
fn scrub_report() {
    let (fallbacks, failures) = psram::scrub_counts();
    // SAFETY: core 0's thread context, like `book()`; no reference to the cell is kept.
    let logged = unsafe { SCRUB_LOGGED.get() };
    if fallbacks > 0 && !logged.0 {
        logged.0 = true;
        crate::kprintln!("reaper: scrub queue full, a large range stays dirty until it is taken (counted)");
    }
    if failures > 0 && !logged.1 {
        logged.1 = true;
        crate::kprintln!("reaper: a scrub pass failed to zero; its range stays dirty and is zeroed before any grant");
    }
}

// prod calls this once its console has run/kill commands (#660-c, W3 D); the check-b lifecycle rows do now.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
pub fn counters() -> Counters {
    book().counters
}

// prod calls this once its console has run/kill commands (#660-c, W3 D); the check-b lifecycle rows do now.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
/// Settled: nothing starting or waiting for its reap (`Book::settled`).
pub fn settled() -> bool {
    book().settled()
}

/// Places whose process runs (started and not ended): the status screen's app count (#684 stage 6) and health's.
#[cfg_attr(feature = "check", allow(dead_code))]
pub fn running() -> usize {
    book().count(Phase::Running)
}

/// The PSRAM app memory counters.
pub fn mem() -> life::Mem {
    psram::mem()
}

/// The PSRAM app images, by link place (v3/build.sh `papp`): the worker linked for places 0..7, the rogue for place 8.
/// Each is one image for one place (no relocation), so it runs once at a time. Only the images that carry test apps
/// (`test-apps`: check, health-bench, gfx-bench) embed them; prod's flash holds the OS and core apps only (#711), so
/// its table is empty until core apps or SD loading exist.
#[cfg(feature = "test-apps")]
pub static IMAGES: [&[u8]; PLACED] = [
    include_bytes!(env!("LICHEN_PAPP_0")),
    include_bytes!(env!("LICHEN_PAPP_1")),
    include_bytes!(env!("LICHEN_PAPP_2")),
    include_bytes!(env!("LICHEN_PAPP_3")),
    include_bytes!(env!("LICHEN_PAPP_4")),
    include_bytes!(env!("LICHEN_PAPP_5")),
    include_bytes!(env!("LICHEN_PAPP_6")),
    include_bytes!(env!("LICHEN_PAPP_7")),
    include_bytes!(env!("LICHEN_PAPP_8")),
];
#[cfg(not(feature = "test-apps"))]
pub static IMAGES: [&[u8]; PLACED] = [];
/// Images linked: `WORKERS` workers, then the rogue.
#[cfg(feature = "test-apps")]
pub const PLACED: usize = 9;
#[cfg(not(feature = "test-apps"))]
pub const PLACED: usize = 0;
#[cfg(feature = "test-apps")]
pub const WORKERS: usize = 8;
#[cfg(not(feature = "test-apps"))]
#[allow(dead_code)]
pub const WORKERS: usize = 0;
#[cfg(feature = "test-apps")]
pub const ROGUE: usize = 8;
#[cfg(not(feature = "test-apps"))]
#[allow(dead_code)]
pub const ROGUE: usize = 0;
#[cfg(feature = "test-apps")]
const _: () = assert!(PLACED <= MAX_PROCS && PLACED <= life::PLACES && ROGUE == WORKERS);
