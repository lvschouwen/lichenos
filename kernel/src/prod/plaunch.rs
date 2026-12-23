//! The proc service's kernel side (#841): `lichen_kcore::launch` (the book of launch-only core apps) and
//! `lichen_kcore::procsvc` (the service on the router) with core 0's bounce buffers as their host. All of that is cold code
//! (KCOLD, #793): the kernel window has no room for it resident, so every use goes through the one entry below, by an op
//! code and at most two scalars and a pointer; nothing resident names a function of either module (the linker globs in
//! kernel/build.rs, tools/check_image.py). The state is one static, core 0's thread context only like the router and the
//! supervisor; `prod::svc` starts what a SPAWN booked through the same image path the supervisor uses (`launch_step`).
use crate::global::Global;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, Ordering};
use lichen_abi::svc::id;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_kcore::launch::{Launch, Launcher};
use lichen_kcore::procsvc::{Host, ProcSvc};
use lichen_kcore::sched::End;
use lichen_kcore::sysimg::SysTable;

/// A held call's answer goes into the caller's bounce buffer, which core 0 owns from the request to its answer.
struct Bounce;
impl Host for Bounce {
    fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX] {
        // SAFETY: place `p` has a call held by this service, so core 0 owns its buffer until the answer (`ipc::bounce`).
        unsafe { &mut crate::ipc::bounce(p).buf }
    }
}

// Uninitialised in .bss, written once by the INIT op: the launcher is not all zero bytes.
static PROC: Global<MaybeUninit<ProcSvc<'static, Bounce>>> = Global::new(MaybeUninit::uninit());
static READY: AtomicBool = AtomicBool::new(false);

const INIT: u32 = 0;
const CALL: u32 = 1;
const POLL: u32 = 2;
const OWNS: u32 = 3;
const NAME: u32 = 4;
const NEXT: u32 = 5;
const DEFERRED: u32 = 6;
const REFUSED: u32 = 7;
const STARTED: u32 = 8;
const ENDED: u32 = 9;
const TAKE_KILL: u32 = 10;
const CANCEL: u32 = 11;
const REAPED: u32 = 12;
const PARENT_ENDED: u32 = 13;
const NEXT_LOAD: u32 = 14;
const LOADED: u32 = 15;
const LOAD_DEFERRED: u32 = 16;
const LOAD_REFUSED: u32 = 17;
const IDENTITY: u32 = 18;
const NAME_OF: u32 = 19;
const IDENTITY_OF: u32 = 20;
/// IDENTITY_OF's answer while an app starts there: no length.
const STARTING: usize = usize::MAX;

/// An app id as the cold entry hands it out.
pub(super) type Id = [u8; lichen_abi::svc::blk::APP_MAX];

/// Copies `s` into the caller's `Id`: its length.
#[inline(always)]
fn copy_id(s: Option<&str>, out: &mut Id) -> usize {
    let Some(s) = s else { return 0 };
    let n = s.len().min(out.len());
    out[..n].copy_from_slice(&s.as_bytes()[..n]);
    n
}

/// One held answer per poll: the router polls every serve round, so the next one goes out a millisecond later.
type Event = Option<SvcEvent>;

#[inline(always)]
fn lichen_kernel_log(a: core::fmt::Arguments) {
    crate::kprintln!("{a}");
}

/// A CALL's arguments.
struct Call {
    c: *const ConnInfo,
    buf: *mut [u8; MSG_MAX],
    len: usize,
    out: SvcOut,
}

// The cold entry: `op`, scalars `a` and `b`, and the pointer an op needs (INIT: the table, CALL: `Call`, POLL: `Events`,
// NAME: a `&'static str`, NEXT: an `Option<Launch>`, ENDED: an `End`). The answer is the return value.
crate::kcold_fn!(6, __kcold_entry_6, cold(op: u32, a: usize, b: usize, p: *mut ()) -> usize {
    // SAFETY: the resident wrappers below pass their own live arguments, valid for this call; core 0 alone, so the static
    // is not aliased. `p` has the type its op names.
    unsafe {
        if op == INIT {
            let table = &*(p as *const SysTable<'static>);
            PROC.get().write(ProcSvc { launcher: Launcher::new(table), host: Bounce });
            READY.store(true, Ordering::Relaxed);
            return 1;
        }
        if !READY.load(Ordering::Relaxed) {
            return 0;
        }
        let s = PROC.get().assume_init_mut();
        let l = &mut s.launcher;
        match op {
            CALL => {
                let c = &mut *(p as *mut Call);
                c.out = s.call(id::PROC, &*c.c, &mut *c.buf, c.len, Moved::NONE, false);
            }
            POLL => {
                let ev = &mut *(p as *mut Event);
                s.poll(&mut |_, e| {
                    ev.get_or_insert(e);
                });
            }
            // the line the bench reads: the books after the place was reaped
            // `a`: the places the reaper freed (bit n = place n); one line for each launch-only app among them
            REAPED => {
                for i in (0..usize::BITS as usize).filter(|&i| a >> i & 1 != 0 && l.owns(i)) {
                    lichen_kernel_log(format_args!(
                        "kernel: app {} reaped, PSRAM in use {} KB in {} blocks",
                        l.name(i).unwrap_or("?"),
                        b >> 16,
                        b & 0xffff
                    ));
                }
            }
            OWNS => return l.owns(a) as usize,
            NAME => *(p as *mut &'static str) = l.table_name(a).unwrap_or("?"),
            NEXT_LOAD => return copy_id(l.next_load(a as u32), &mut *(p as *mut Id)),
            LOADED => return l.loaded(a, b) as usize,
            LOAD_DEFERRED => l.load_deferred(a as u32),
            LOAD_REFUSED => l.load_refused(a as isize),
            IDENTITY => return copy_id(l.identity(a), &mut *(p as *mut Id)),
            IDENTITY_OF => return l.identity_of(a, b as u32).map_or(STARTING, |s| copy_id(s, &mut *(p as *mut Id))),
            NAME_OF => *(p as *mut &'static str) = l.table_name_of(a, b as u32).unwrap_or("?"),
            NEXT => *(p as *mut Option<Launch<'static>>) = l.next_start(a as u32),
            DEFERRED => l.deferred(a, b as u32),
            PARENT_ENDED => l.parent_ended(a),
            REFUSED => l.refused(a, b as isize),
            STARTED => {
                lichen_kernel_log(format_args!("svc: {} up (launched, process {a})", l.name(a).unwrap_or("?")));
                l.started(a, b as u32)
            }
            ENDED => l.ended(a, *(p as *const End)),
            TAKE_KILL => return l.take_kill().map_or(0, |i| i + 1),
            CANCEL => l.cancel(a),
            _ => {}
        }
        1
    }
});

#[inline(never)]
fn op(code: u32, a: usize, b: usize, p: *mut ()) -> usize {
    // nothing launchable (no table, a load-ram boot): no cold call, for the calls every serve round makes
    if code != INIT && !READY.load(Ordering::Relaxed) {
        return 0;
    }
    // not installed (a load-ram boot, a refused blob): nothing is launchable, and every answer is "no"
    cold(code, a, b, p).unwrap_or(0)
}

/// Core 0 at boot, once the table is parsed: the launch-only core apps become launchable.
pub(super) fn init(table: &SysTable<'static>) {
    op(INIT, 0, 0, table as *const _ as *mut ());
}
pub(super) fn owns(i: usize) -> bool {
    op(OWNS, i, 0, core::ptr::null_mut()) != 0
}
/// The launch-only core app that is process `pid` at index `i`, "?" for anyone else (see `Launcher::table_name_of`).
pub(super) fn name_of(i: usize, pid: u32) -> &'static str {
    let mut s = "?";
    op(NAME_OF, i, pid as usize, &mut s as *mut _ as *mut ());
    s
}
pub(super) fn name(i: usize) -> &'static str {
    // a card app's name is kept where its process's is (`sdapps`)
    if let Some(s) = super::sdapps::name(i) {
        return s;
    }
    let mut s = "?";
    op(NAME, i, 0, &mut s as *mut _ as *mut ());
    s
}
/// The card app asked for at `now`, its id in `out`: the length, 0 for none.
pub(super) fn next_load(now: u32, out: &mut Id) -> usize {
    op(NEXT_LOAD, now as usize, 0, out as *mut _ as *mut ())
}
/// The card app's image is for `places` places from `place`: whether to start it.
pub(super) fn loaded(place: usize, places: usize) -> bool {
    op(LOADED, place, places, core::ptr::null_mut()) != 0
}
pub(super) fn load_deferred(now: u32) {
    op(LOAD_DEFERRED, now as usize, 0, core::ptr::null_mut());
}
pub(super) fn load_refused(e: lichen_abi::Errno) {
    op(LOAD_REFUSED, e as usize, 0, core::ptr::null_mut());
}
/// The installed app at process index `i`, its id in `out`: the length, 0 for none.
pub(super) fn identity(i: usize, out: &mut Id) -> usize {
    op(IDENTITY, i, 0, out as *mut _ as *mut ())
}
/// The card app that is process `pid`, in `out`: its length, 0 for none, EAGAIN while one starts at its place. What to
/// ask about the sender of a message: the place alone may hold another process by now (#968).
pub(super) fn identity_of(pid: u32, out: &mut Id) -> Result<usize, isize> {
    let place = usize::from(lichen_abi::kobj::pid_place(pid));
    let Some(i) = place.checked_sub(crate::sched::MAX_PROCS) else { return Ok(0) };
    match op(IDENTITY_OF, i, pid as usize, out as *mut _ as *mut ()) {
        STARTING => Err(lichen_abi::err::EAGAIN),
        n => Ok(n),
    }
}
/// The kernel's name of the app that is process `pid`, in `out`: its length, 0 for none (a service, a child of a card app,
/// a process gone), EAGAIN while a card app starts at its place. Two core apps can share a place (#864), so the book is asked, never the place alone.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn app_name(pid: u32, out: &mut Id) -> Result<usize, isize> {
    let place = usize::from(lichen_abi::kobj::pid_place(pid));
    let Some(i) = place.checked_sub(crate::sched::MAX_PROCS) else { return Ok(0) };
    match lichen_kcore::procman::core_app_at(i, name_of(i, pid)) {
        Some(name) => Ok(copy_id(Some(name), out)),
        None => identity_of(pid, out),
    }
}
/// The next booked launch at `now` (ms, wrapping).
pub(super) fn next_start(now: u32) -> Option<Launch<'static>> {
    let mut l = None;
    op(NEXT, now as usize, 0, &mut l as *mut _ as *mut ());
    l
}
pub(super) fn deferred(i: usize, now: u32) {
    op(DEFERRED, i, now as usize, core::ptr::null_mut());
}
/// The process at place `p` ended: what it launched ends with it.
pub(super) fn parent_ended(p: usize) {
    op(PARENT_ENDED, p, 0, core::ptr::null_mut());
}
pub(super) fn refused(i: usize, e: lichen_abi::Errno) {
    op(REFUSED, i, e as usize, core::ptr::null_mut());
}
pub(super) fn started(i: usize, pid: u32) {
    op(STARTED, i, pid as usize, core::ptr::null_mut());
}
pub(super) fn ended(i: usize, mut end: End) {
    op(ENDED, i, 0, &mut end as *mut _ as *mut ());
}
pub(super) fn take_kill() -> Option<usize> {
    op(TAKE_KILL, 0, 0, core::ptr::null_mut()).checked_sub(1)
}

/// Whether the proc service exists (a table with launch-only apps was read).
pub(super) fn exists() -> bool {
    READY.load(Ordering::Relaxed)
}

/// The router's calls on service PROC. `prod::blk::ColdBlk` forwards them: one in-kernel service type serves both ids, so the
/// router's generic code does not grow another nesting level.
pub(super) fn call(c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize, moved: Moved, oneway: bool) -> SvcOut {
    if oneway {
        return SvcOut::Fail(lichen_abi::err::ENOTSUP);
    }
    if moved.is_some() {
        return SvcOut::Fail(lichen_abi::err::EINVAL);
    }
    let mut call = Call { c, buf, len, out: SvcOut::Fail(lichen_abi::err::ENODEV) };
    op(CALL, 0, 0, &mut call as *mut _ as *mut ());
    call.out
}

pub(super) fn cancel(place: usize) {
    op(CANCEL, place, 0, core::ptr::null_mut());
}

#[inline(never)]
pub(super) fn poll(each: &mut dyn FnMut(u16, SvcEvent)) {
    let mut ev: Event = None;
    if op(POLL, 0, 0, &mut ev as *mut _ as *mut ()) != 0
        && let Some(e) = ev
    {
        each(id::PROC, e);
    }
}

/// The places in `freed` were reaped: for each launch-only app among them the books after it (PSRAM in use, in KB, and
/// blocks), one log line.
pub(super) fn reaped(freed: u32, kb: usize, blocks: usize) {
    op(REAPED, freed as usize, kb << 16 | blocks & 0xffff, core::ptr::null_mut());
}
