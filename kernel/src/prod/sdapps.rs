//! Apps from the card (#634): between the launch book (`plaunch`), the storage jobs (`jobs`) and the process start
//! (`svc`'s image path, the reaper).
//!
//! A SPAWN of an installed app books a load; the kernel asks fs for `/apps/<id>/app.elf`; the image that arrives is
//! checked and flattened by the same cold code as a table image, at SD origin, and its manifest must name `<id>`; the
//! place is the one the ELF was linked for, or for an app that can move (#756) the first free one when that is taken.
//! The process is then an app like any other: its caps and services come from
//! its manifest cut to the SD ceiling, its end goes to the launch book, and the reaper gives everything back. One
//! attempt per serve pass, never a wait.
//!
//! Cold code (KCOLD, kernel/build.rs) behind one entry. Core 0 only.
use super::jobs::Why;
use crate::global::Global;
use crate::kprintln;
use crate::reaper::{self, StartError};
use crate::smp::Link;
use core::sync::atomic::Ordering::Acquire;
use lichen_abi::err;
use lichen_kcore::ingress::Refusal;
use lichen_kcore::life::LifeError;
use lichen_kcore::moves::{self, Pick};
use lichen_kcore::palloc::Error;
use lichen_kcore::procman::{PROC_SLOTS, SERVICE_BASE, SERVICE_SLOTS};

type Id = super::plaunch::Id;
const ID_MAX: usize = lichen_abi::svc::blk::APP_MAX;
/// The first process index an app from the card may have, and how many there are.
const FIRST: usize = SERVICE_BASE + SERVICE_SLOTS;
const PLACES: usize = PROC_SLOTS - FIRST;

/// The id of the app being loaded, and its length.
static WANT: Global<(Id, usize)> = Global::new(([0; ID_MAX], 0));
/// The names of the card apps by place: what their processes and the log lines point at. ASCII at all times.
static NAMES: Global<[Id; PLACES]> = Global::new([[0; ID_MAX]; PLACES]);
static LENS: Global<[u8; PLACES]> = Global::new([0; PLACES]);

/// The name of the card app last started at process index `i`.
pub(super) fn name(i: usize) -> Option<&'static str> {
    let p = i.checked_sub(FIRST).filter(|&p| p < PLACES)?;
    // SAFETY: core 0 alone writes these, and only for a place whose process is reaped; the bytes are always ASCII
    // (`procman::sd_name_ok`) or zero, so a str over them is valid whatever they hold.
    let (names, lens) = unsafe { (NAMES.get(), LENS.get()) };
    core::str::from_utf8(&names[p][..lens[p] as usize]).ok().filter(|s| !s.is_empty())
}

/// Whether card app `id` has a process that is not reaped yet (a remove never pulls an image from under it).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn running(id: &str) -> bool {
    (FIRST..FIRST + PLACES).any(|i| name(i) == Some(id) && !reaper::place_free(i))
}

crate::kcold_fn!(13, __kcold_entry_13, step_cold(l: *mut Link) -> () {
    // SAFETY: `poll` passes its own live link for this call.
    step(unsafe { &mut *l })
});

/// One serve pass.
pub(super) fn poll(l: &mut Link) {
    // not installed (a load-ram boot): nothing can have been launched either
    let _ = step_cold(l);
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn now() -> u32 {
    (crate::timebase::now_us() / 1000) as u32
}

/// Start the image that arrived, else ask for the one a SPAWN wants.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn step(l: &mut Link) {
    super::pkginstall::tick();
    super::appremove::tick();
    let q = super::jobs::queue();
    if let Some((why, status)) = super::jobs::record_done() {
        return recorded(why, status);
    }
    if let Some(len) = q.held() {
        start(l, &super::jobs::staging()[..len as usize]);
        return q.release();
    }
    // SAFETY: core 0's serve pass only; the reference ends with this call.
    let (id, n) = unsafe { WANT.get() };
    let mut next = [0; ID_MAX];
    let got = super::plaunch::next_load(now(), &mut next);
    if got == 0 {
        return;
    }
    (*id, *n) = (next, got);
    request(core::str::from_utf8(&next[..got]).unwrap_or(""));
}

/// Ask fs for the image of `id`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn request(id: &str) {
    if super::blk::FS_PID.load(Acquire) == 0 {
        return super::plaunch::load_refused(err::ENODEV);
    }
    if !super::jobs::stage_ready() {
        return super::plaunch::load_deferred(now());
    }
    // the record first (#864): it says whether the image about to be loaded is whole and the one that was signed
    match super::jobs::read_record(id, Why::Launch) {
        Ok(()) => {}
        // another job has the slot (an upload, a check)
        Err(Refusal::Busy) => super::plaunch::load_deferred(now()),
        Err(_) => super::plaunch::load_refused(err::EINVAL),
    }
}

/// The record read finished: go on to the image, or hand the record to the dev console's word that asked.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn recorded(why: Why, status: i32) {
    match why {
        Why::Launch if status == 0 || status as isize == err::ENOENT => {
            // SAFETY: as in `step`.
            let (id, n) = unsafe { *WANT.get() };
            request_image(core::str::from_utf8(&id[..n]).unwrap_or(""));
        }
        // an unreadable record is no reason to run the image unchecked
        Why::Launch => super::plaunch::load_refused(err::EIO),
        Why::PkgRecord | Why::Pkg => super::pkginstall::read_done(why, status),
        #[cfg(feature = "c6-mgr")]
        Why::Updater => crate::p4up::manifest_arrived(status),
        #[cfg(all(feature = "sys-dev", not(feature = "dev-bt")))]
        Why::Install => super::jobcmd::record_arrived(status),
        Why::Remove => super::appremove::record_arrived(status),
        #[cfg(feature = "dev-pkgapp")]
        Why::Info => super::pkgapp::record_arrived(status),
    }
}

/// Ask fs for the image of `id`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn request_image(id: &str) {
    let mut path = [0u8; 6 + ID_MAX + 8];
    let mut n = 0;
    for part in ["/apps/", id, "/app.elf"] {
        path[n..n + part.len()].copy_from_slice(part.as_bytes());
        n += part.len();
    }
    let path = core::str::from_utf8(&path[..n]).unwrap_or("");
    match super::jobs::queue().request_load(path) {
        Ok(()) => {}
        // another job has the slot (an upload, a check)
        Err(Refusal::Busy) => super::plaunch::load_deferred(now()),
        Err(_) => super::plaunch::load_refused(err::EINVAL),
    }
}

/// Check the image `file` and start it. The order matters (#756): the file is the one that was installed (its record's
/// hash); all of it is checked, the table of words that move included, and flattened into the kernel's staging memory;
/// a place is chosen; the words are moved in that same memory; only then does `reaper::start_card` check the header
/// once more, against the place chosen, take the place, copy the image into it and plan the view that opens it to the app.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn start(l: &mut Link, file: &[u8]) {
    // SAFETY: as in `step`.
    let (id, n) = unsafe { *WANT.get() };
    let id = core::str::from_utf8(&id[..n]).unwrap_or("");
    if let Err(why) = lichen_kcore::appinstall::launch_gate(super::jobs::record(), file) {
        kprintln!("sd: {id}: refused by its record ({why:?})");
        return super::plaunch::load_refused(err::EINVAL);
    }
    let card = match super::svc::load_card(file, id) {
        Ok(c) => c,
        Err(None) => return super::plaunch::load_deferred(now()),
        Err(Some(code)) => {
            kprintln!("sd: {id}: image refused (check {code})");
            return super::plaunch::load_refused(err::EINVAL);
        }
    };
    let (place, places) = match reaper::pick(card.place, card.image, card.moves.is_some()) {
        Some((Pick::At(p), n)) => (p, n),
        // the places' last life must be reaped before anything of it is written over
        Some((Pick::Later, _)) => return super::plaunch::load_deferred(now()),
        // an app that runs at one place only says so: a newer one of it would find room
        Some((Pick::Taken, _)) if card.moves.is_none() => return super::plaunch::load_refused(err::EADDRINUSE),
        Some((Pick::Taken, _)) => return super::plaunch::load_refused(err::EBUSY),
        None => return super::plaunch::load_refused(err::EINVAL),
    };
    // nobody waits for it any more, or the launch book has another card app there (#880)
    if !super::plaunch::loaded(place, places) {
        return;
    }
    if let Some(table) = card.moves.filter(|_| place != card.place)
        && !moves::apply(table, card.image, card.place, place)
    {
        return super::plaunch::refused(place, err::EINVAL);
    }
    let name = remember(place, id);
    // who it is for the secret service, from the very bytes that are about to run (#772)
    let secrets = card.grant.caps & lichen_abi::manifest::cap::APP_SECRETS != 0;
    super::appsecrets::launched(place, id, secrets.then_some(file));
    // the app-window path a launched core app takes, under this image's own grant (SD origin: SD places, SD heap band)
    match reaper::start_card(l, place, name, card.image, card.grant) {
        // what a program counter in a fault line has to be taken back by, to find it in the app's ELF; said once it
        // runs, for a start that is put off comes through here again
        Ok(()) if place != card.place => kprintln!("sd: {id}: linked for place {}, runs at {place}", card.place),
        Ok(()) => {}
        Err(e) if later(&e) => super::plaunch::deferred(place, now()),
        // no room for its heap block, and the last app's is still to come back (`pick` went past that place, #756)
        Err(StartError::HeapBudget) if reaper::cleaning() => super::plaunch::deferred(place, now()),
        Err(e) => {
            kprintln!("sd: {id}: refused by the start path");
            let errno = match e {
                StartError::Alloc(_) | StartError::Heap | StartError::HeapBudget => err::ENOMEM,
                _ => err::EINVAL,
            };
            super::plaunch::refused(place, errno);
        }
    }
}

/// "Not yet", as for a table image (`svc::fail_of`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn later(e: &StartError) -> bool {
    matches!(
        e,
        StartError::Life(LifeError::Phase(_) | LifeError::Busy(_))
            | StartError::Alloc(Error::Dirty | Error::Busy | Error::InView)
    )
}

/// Keep `id` as place `i`'s name.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn remember(i: usize, id: &str) -> &'static str {
    if let Some(p) = i.checked_sub(FIRST).filter(|&p| p < PLACES) {
        // SAFETY: as `name`: this place is free, so no process points at it.
        let (names, lens) = unsafe { (NAMES.get(), LENS.get()) };
        let n = id.len().min(ID_MAX);
        names[p] = [0; ID_MAX];
        names[p][..n].copy_from_slice(&id.as_bytes()[..n]);
        lens[p] = n as u8;
    }
    name(i).unwrap_or("?")
}
