//! Apps from the card (#634): between the launch book (`plaunch`), the storage jobs (`jobs`) and the process start
//! (`svc`'s image path, the reaper).
//!
//! A SPAWN of an installed app books a load; the kernel asks fs for `/apps/<id>/app.elf`; the image that arrives is
//! checked and flattened by the same cold code as a table image, at SD origin, and its manifest must name `<id>`; the
//! place is the one the ELF was linked for. The process is then an app like any other: its caps and services come from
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

/// Check the image `file` and start it.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn start(l: &mut Link, file: &[u8]) {
    // SAFETY: as in `step`.
    let (id, n) = unsafe { *WANT.get() };
    let id = core::str::from_utf8(&id[..n]).unwrap_or("");
    let card = match super::svc::load_card(file, id) {
        Ok(c) => c,
        Err(None) => return super::plaunch::load_deferred(now()),
        Err(Some(code)) => {
            kprintln!("sd: {id}: image refused (check {code})");
            return super::plaunch::load_refused(err::EINVAL);
        }
    };
    // the group the image asks for (#749); an image that asks for none is refused by the start path
    let places = lichen_kcore::life::group_for(card.place, card.image).map_or(1, |(_, k)| 1 << k);
    // the other card app's places are refused here (#880): an app never starts over a running one
    if !super::plaunch::loaded(card.place, places) {
        return;
    }
    // the place's last life must be reaped before its name is written over
    if !reaper::place_free(card.place) {
        return super::plaunch::deferred(card.place, now());
    }
    if let Err(why) = lichen_kcore::appinstall::launch_gate(super::jobs::record(), file) {
        kprintln!("sd: {id}: refused by its record ({why:?})");
        return super::plaunch::refused(card.place, err::EINVAL);
    }
    let name = remember(card.place, id);
    // who it is for the secret service, from the very bytes that are about to run (#772)
    let secrets = card.grant.caps & lichen_abi::manifest::cap::APP_SECRETS != 0;
    super::appsecrets::launched(card.place, id, secrets.then_some(file));
    // the app-window path a launched core app takes, under this image's own grant (SD origin: SD places, SD heap band)
    match reaper::start_card(l, card.place, name, card.image, card.grant) {
        Ok(()) => {}
        Err(e) if later(&e) => super::plaunch::deferred(card.place, now()),
        Err(e) => {
            kprintln!("sd: {id}: refused by the start path");
            let errno = match e {
                StartError::Alloc(_) | StartError::Heap | StartError::HeapBudget => err::ENOMEM,
                _ => err::EINVAL,
            };
            super::plaunch::refused(card.place, errno);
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
