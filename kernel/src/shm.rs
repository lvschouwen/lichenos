//! The kernel side of shared memory (#626): the memory behind `lichen_kcore::shm` and the four SHM calls.
//! `lichen_kcore::shm` decides (objects, windows, quotas); this file gives it memory, turns its windows into each
//! process's PMP view, and reaps dead objects.
//!
//! - **Memory (#792):** on the P4 an object's block is a palloc kernel block (`Purpose::ShmObject`), asked of core 0 by the
//!   forwarding path (`create`, `serve_create`, `finished`): palloc is core 0's and thread-context only. It is zeroed
//!   when it is freed and again before any grant that finds its pages dirty. Objects, handles and windows are per hart,
//!   so every holder of an object runs on the hart that runs the call. A static pool is left only for qemu-virt and hart
//!   0's direct way in the check images (core 0's traps cannot call palloc); prod has none.
//! - **Revoke:** `sync` rebuilds the view of every process whose windows changed. The current one reloads before it
//!   returns to U (`k.reload`); a process that is not running loads its view without the window at its next switch.
//! - **Free:** a dead object's block goes back only when no hart's loaded PMP (per the shadows) still reaches it, so a
//!   revoked window that is still loaded is zeroed only after the reload. `reap` retries on every SHM call and tick.
use crate::kprintln;
use crate::sched::{Kernel, MAX_PROCS};
use lichen_abi::err;
use lichen_abi::rights::Kind;
use lichen_abi::sys;
use lichen_kcore::handles::Obj;
#[cfg(shm_palloc)]
use lichen_kcore::shm::{Backing, SYSTEM_MAX};

/// Where an object's memory comes from. ESP32-P4 processes run on hart 1, whose SHM_CREATE reaches palloc on core 0
/// through the forwarding path (`forward::shm_create`, `serve_create`): an SHM object is a kernel block there
/// (`Purpose::ShmObject`), as large as the quota and the system total allow. The static pool below is what is left for
/// the paths that have no core 0 to ask: qemu-virt, and the check images' processes on hart 0 (the direct way, whose
/// traps cannot call palloc); one pool on hart 0, 8 KB on the P4 check images, none in prod.
#[cfg(any(not(feature = "esp32p4"), feature = "check"))]
mod pooled {
    use crate::global::Global;
    use lichen_kcore::shm::{Backing, Pool, PAGE};
    /// 16 KB on qemu-virt, 8 KB on the P4 check images (the one case that uses it needs a single page).
    pub const POOL_PAGES: u32 = if cfg!(feature = "esp32p4") { 2 } else { 4 };
    pub const POOL_BYTES: usize = POOL_PAGES as usize * PAGE as usize;
    #[cfg(not(feature = "esp32p4"))]
    #[repr(C, align(16384))]
    struct Mem([u8; POOL_BYTES]);
    #[cfg(feature = "esp32p4")]
    #[repr(C, align(8192))]
    struct Mem([u8; POOL_BYTES]);
    const _: () = assert!(
        core::mem::align_of::<Mem>() == POOL_BYTES,
        "a block is one NAPOT entry: the pool is aligned to itself"
    );
    static MEM: Global<Mem> = Global::new(Mem([0; POOL_BYTES]));
    static POOL: Global<Pool> = Global::new(match Pool::new(0, POOL_PAGES) {
        Some(p) => p,
        None => panic!("the pool size is a power of two"),
    });
    const _: () = assert!(POOL_BYTES.is_power_of_two());
    pub fn base() -> usize {
        MEM.as_ptr() as usize
    }
    /// Hart 0's pool as `Backing`.
    pub struct Pooled<'a> {
        /// Does any stored view (loaded or not) grant U something in `[lo, hi)`? (rev-626 M2)
        pub stored: &'a dyn Fn(usize, usize) -> bool,
    }
    impl Backing for Pooled<'_> {
        fn alloc(&mut self, len: u32) -> Option<(u32, u32)> {
            // SAFETY: the pool, used only by hart 0's trap handler (MIE clear); no other reference exists.
            let off = unsafe { POOL.get() }.alloc(len)? as usize;
            let addr = base() + off;
            // SAFETY: [addr, addr + len) is inside the pool, which no process maps (it was free).
            unsafe { core::ptr::write_bytes(addr as *mut u8, 0, len as usize) };
            Some((addr as u32, addr as u32))
        }
        fn free(&mut self, token: u32, at: u32, len: u32) -> bool {
            let _ = token;
            let (lo, hi) = (at as usize, at as usize + len as usize);
            if crate::pmp::any_shadow_grants(lo, hi) || (self.stored)(lo, hi) {
                return false;
            }
            // SAFETY: as `alloc`; no loaded view reaches the block (checked above), so nothing but the kernel touches it.
            unsafe { core::ptr::write_bytes(lo as *mut u8, 0, len as usize) };
            // SAFETY: as `alloc`.
            unsafe { POOL.get() }.free((lo - base()) as u32, len);
            true
        }
    }
    pub fn free_bytes() -> usize {
        // SAFETY: hart 0's trap context with MIE clear, no other reference.
        unsafe { POOL.get() }.free_bytes() as usize
    }
}
#[cfg(any(not(feature = "esp32p4"), feature = "check"))]
use pooled::{Pooled, POOL_BYTES};

#[cfg_attr(not(any(shm_palloc, not(feature = "esp32p4"))), allow(dead_code))]
fn hart() -> usize {
    #[cfg(feature = "esp32p4")]
    return crate::smp::hartid() & 1;
    #[cfg(not(feature = "esp32p4"))]
    0
}

/// The P4's `Backing` on hart 1: blocks are palloc's and come through `forward::shm_create`, so there is nothing to
/// allocate here; a block goes back only when no hart's PMP (shadow, or a stored view) reaches it, and is then handed
/// to core 0 as a free notice that `serve::shm_free` turns into `Palloc::free_kernel` (kind 6 of OP_IPCN).
#[cfg(shm_palloc)]
struct Notify<'a> {
    stored: &'a dyn Fn(usize, usize) -> bool,
}
#[cfg(shm_palloc)]
impl Backing for Notify<'_> {
    fn alloc(&mut self, _len: u32) -> Option<(u32, u32)> {
        None
    }
    fn free(&mut self, token: u32, base: u32, len: u32) -> bool {
        let (lo, hi) = (base as usize, base as usize + len as usize);
        // Ordering (#792): (1) revocation or the last handle's close removed every window from the object table;
        // (2) `sync` rebuilt each holder's view without it; (3) the hart reloaded its PMP (`k.reload`), which refreshes
        // its shadow; (4) only now do both harts' shadows (`any_shadow_grants` reads the other hart's too) and every
        // stored view show no grant on the block; (5) then, and only then, the free notice goes to core 0. A check
        // that fails at (4) leaves the object dead and charged.
        if crate::pmp::any_shadow_grants(lo, hi) || (self.stored)(lo, hi) {
            return false;
        }
        // Queued for core 0, or "not now" (the queue has no room above the notice reserve): the object stays dead and
        // charged, and `reap` asks again at the next SHM call or tick (`objects::expire`), so a full queue delays the
        // free and never drops it.
        crate::forward::shm_free(token)
    }
}

/// Blocks that came back for no create and whose free notice the queue to core 0 could not take yet (0: empty slot; a
/// palloc handle is never 0). Retried by `sync`; a full table would be a bug, and the block is then logged, not lost
/// silently.
#[cfg(shm_palloc)]
static STRAYS: [core::sync::atomic::AtomicU32; 4] = [const { core::sync::atomic::AtomicU32::new(0) }; 4];

#[cfg(shm_palloc)]
pub fn stray_block(token: u32) {
    stray(token);
}

#[cfg(shm_palloc)]
fn stray(token: u32) {
    use core::sync::atomic::Ordering::Relaxed;
    if crate::forward::shm_free(token) {
        return;
    }
    if !STRAYS.iter().any(|s| s.compare_exchange(0, token, Relaxed, Relaxed).is_ok()) {
        kprintln!("shm: stray {token:#x} leaked");
    }
}

/// Retry the stray frees the queue refused.
#[cfg(shm_palloc)]
fn retry_strays() {
    use core::sync::atomic::Ordering::Relaxed;
    for s in &STRAYS {
        let t = s.load(Relaxed);
        if t != 0 && crate::forward::shm_free(t) {
            s.store(0, Relaxed);
        }
    }
}

/// Rebuild the view of process `p` from its windows. False when the view cannot take them (it is not a view with room
/// in entries 4-7): nothing changed then.
fn apply(k: &mut Kernel, p: usize) -> bool {
    let w = k.objects.shm.windows_of(p);
    let Some(v) = k.procs[p].view.as_mut() else { return w.iter().all(Option::is_none) };
    let ok = v.set_windows(&w).is_ok();
    if !ok && w.iter().all(Option::is_none) {
        // a removal that did not fit: fail closed, entries 4-7 OFF whatever the base plan wants there (rev-626 M2)
        v.clear_windows();
    }
    if p == k.current {
        // a window that went must stop being loaded before U runs again
        k.reload = true;
    }
    ok
}

/// Apply every window change since the last call, then give back what can go. Runs after every SHM call and after a
/// process ended (`objects::release`).
pub fn sync(k: &mut Kernel) {
    #[cfg(shm_palloc)]
    retry_strays();
    let dirty = k.objects.shm.take_dirty();
    for p in (0..MAX_PROCS).filter(|p| dirty & (1 << p) != 0) {
        if !apply(k, p) {
            // only a map adds a window, and `call` checks it; a removal always fit until a base plan grew into entries
            // 4-7: its windows are off now, and a process whose base plan owns them can no longer be trusted
            kprintln!("shm: p{p} view refused");
            if k.procs[p].state.alive() {
                crate::sched::end_proc(k, p, crate::sched::End::Killed);
            }
        }
    }
    if k.objects.shm.pending() {
        let procs = &k.procs;
        let stored = |lo: usize, hi: usize| {
            procs.iter().any(|q| q.view.as_ref().is_some_and(|v| v.grants_any(lo as u64, hi as u64)))
        };
        #[cfg(all(shm_palloc, not(feature = "check")))]
        k.objects.shm.reap(&mut Notify { stored: &stored });
        #[cfg(all(shm_palloc, feature = "check"))]
        if hart() == 1 {
            k.objects.shm.reap(&mut Notify { stored: &stored });
        } else {
            k.objects.shm.reap(&mut Pooled { stored: &stored });
        }
        // no palloc path in this image (qemu-virt, or check-b: its rows run on hart 0): the pool
        #[cfg(all(not(shm_palloc), any(not(feature = "esp32p4"), feature = "check")))]
        k.objects.shm.reap(&mut Pooled { stored: &stored });
        // the bench images without SHM (`build.rs`) have no object to reap
        #[cfg(all(feature = "esp32p4", not(shm_palloc), not(feature = "check")))]
        let _ = &stored;
    }
}

/// The SHM calls (`gate` checked the handle and its MAP/READ or REVOKE right): None for any other call. SHM_CREATE is
/// `create`, which may block its caller on core 0's allocator.
pub fn call(k: &mut Kernel, cur: usize, nr: usize, a: [usize; 6], o: Option<Obj>) -> Option<isize> {
    let obj = o.unwrap_or(Obj { kind: Kind::Legacy, rights: 0, object: 0, badge: 0 });
    let r = match nr {
        sys::SHM_MAP => map(k, cur, obj, a),
        sys::SHM_UNMAP => k.objects.shm.unmap(cur, obj),
        sys::SHM_REVOKE => k.objects.shm.revoke(obj),
        _ => return None,
    };
    sync(k);
    Some(r)
}

/// What SHM_CREATE did for its caller.
#[cfg_attr(not(shm_palloc), allow(dead_code))]
pub enum Created {
    /// Answered now: the handle, or an errno.
    Now(isize),
    /// Forwarded to core 0 and the caller gave up the CPU: its answer wakes it (`finished`).
    Blocked,
    /// Forwarded, and the answer came in the trap already (the check images' fast wait): a0 is set, the caller runs on.
    Stays,
}

/// SHM_CREATE(len) of process `cur`: quota and system total checked on the rounded size, then the block. On hart 1 of
/// the P4 it is core 0's palloc, asked through the forwarding path; elsewhere the pool answers at once.
#[allow(unused_variables)] // the bench images without SHM (`build.rs`) and hart 1 without palloc answer ENOSYS below
pub fn create(k: &mut Kernel, cur: usize, len: usize) -> Created {
    let len = u32::try_from(len).unwrap_or(u32::MAX);
    let max = k.procs[cur].grant.limits.shm_max;
    let src =
        lichen_kcore::shm::source(cfg!(shm_palloc), cfg!(any(not(feature = "esp32p4"), feature = "check")), hart());
    #[cfg(shm_palloc)]
    if src == lichen_kcore::shm::Source::Palloc {
        let system = k.procs[cur].grant.origin == lichen_abi::manifest::Origin::System;
        let b = match k.objects.shm.create_begin(cur, len, max, SYSTEM_MAX, system, &mut k.handles) {
            Ok(b) => b,
            Err(e) => return Created::Now(e),
        };
        return match crate::forward::shm_create(k, cur, b.size) {
            Some(true) => Created::Blocked,
            Some(false) => Created::Stays,
            None => {
                // the queue to core 0 is full: everything is undone, the caller may retry
                let _ = k.objects.shm.create_finish(cur, Err(err::EAGAIN), &mut k.handles);
                Created::Now(err::EAGAIN)
            }
        };
    }
    // hart 0's pool only (a hart-1 create without the palloc path is refused below)
    #[cfg(any(not(feature = "esp32p4"), feature = "check"))]
    if src == lichen_kcore::shm::Source::Pool {
        // the pool is small: no process may ask for more than half of it (rev-626 M3)
        let max = max.min(POOL_BYTES as u32 / 2);
        let r = k.objects.shm.create(cur, len, max, &mut Pooled { stored: &|_, _| false }, &mut k.handles);
        sync(k);
        return Created::Now(r);
    }
    #[allow(unreachable_code)]
    Created::Now(err::ENOSYS)
}

/// Core 0's answer to a forwarded SHM_CREATE reached core 1 (`forward::drain`): `res` 0 and the block's palloc token and
/// U address, or an errno. A live creator wakes with its handle (or the errno); a creator that ended meanwhile leaves its
/// block to the normal reap.
#[cfg(shm_palloc)]
pub fn finished(k: &mut Kernel, i: usize, res: isize, token: u32, base: u32, live: bool) {
    use lichen_kcore::shm::Finish;
    let got = if res == 0 { Ok((token, base)) } else { Err(res) };
    let out = match k.objects.shm.create_finish(i, got, &mut k.handles) {
        Finish::Created(v) => v,
        Finish::Failed(e) => e,
        Finish::Gone => {
            // an ended creator's block is a dead object now: `sync` frees it with the rest
            sync(k);
            return;
        }
        Finish::Stray(t) => {
            // cannot happen; if it does the block is kept pending until core 0 takes the free, never dropped
            kprintln!("shm: stray answer, place {i}");
            stray(t);
            return;
        }
    };
    let p = &mut k.procs[i];
    if live && p.state == crate::sched::State::Blocked {
        p.ctx.regs[10] = out as usize;
        p.state = crate::sched::State::Ready;
        p.call_woken = true;
    }
}

/// SHM_MAP: the window must fit the caller's view, or it is not mapped at all.
fn map(k: &mut Kernel, cur: usize, obj: Obj, a: [usize; 6]) -> isize {
    let r = k.objects.shm.map(cur, obj, a[0] as u32, a[1] as u32);
    if r < 0 {
        return r;
    }
    let w = k.objects.shm.windows_of(cur);
    let fits = k.procs[cur].view.as_ref().is_some_and(|v| v.windows_fit(&w));
    if !fits {
        k.objects.shm.unmap(cur, obj);
        let _ = k.objects.shm.take_dirty();
        return err::ENOSPC;
    }
    r
}

/// Bytes of shared memory `p` has mapped (MEMINFO).
pub fn mapped(k: &Kernel, p: usize) -> u32 {
    k.objects.shm.usage(p).mapped
}

/// Where the first block of hart 0's pool is: the address a fresh process's first SHM_MAP gets there. Hart 1's blocks are
/// palloc's (any address), so the revoke case learns its target from the map (`note_map`).
#[cfg(feature = "check")]
pub fn pool_base() -> usize {
    pooled::base()
}

/// The row's second half (#626): after the process ended every object is gone and the pool is whole again.
#[cfg(feature = "check")]
pub fn settled(k: &mut Kernel) -> bool {
    sync(k);
    let free = if cfg!(shm_palloc) && hart() == 1 { POOL_BYTES } else { pooled::free_bytes() };
    k.objects.shm.live() == 0 && free == POOL_BYTES
}

/// Creates whose block is not clean yet (#967), oldest first, and the mtime of the last clearing step.
#[cfg(shm_palloc)]
struct Creates {
    waiting: lichen_kcore::forward::Fifo<crate::smp::Msg, MAX_PROCS>,
    last: u64,
}
#[cfg(shm_palloc)]
static CREATES: crate::global::Global<Creates> =
    crate::global::Global::new(Creates { waiting: lichen_kcore::forward::Fifo::new(), last: 0 });

/// The least time between two clearing steps: one per tick, as the reaper's passes and for the same reason (core 1's
/// PSRAM accesses wait while core 0 writes). A step is `SCRUB_PASS`, so a dirty 1 MiB block takes about 32 ms.
#[cfg(shm_palloc)]
const STEP_GAP_US: u64 = 1_000;

/// Core 0: a forwarded SHM_CREATE (a = [place, SHM_CREATE, block size]): a zeroed kernel block of that size from palloc
/// (`Purpose::ShmObject`: no process owns it, so no process end can free it under a recipient), answered with its token
/// (the palloc handle) and its U address. A block that needs more clearing than one step waits for `poll_creates`; its
/// caller stays blocked and nobody has the block before it is clean.
#[cfg(shm_palloc)]
pub fn serve_create(l: &mut crate::smp::Link, m: crate::smp::Msg) {
    // SAFETY: core 0's service loop, the one user of CREATES; the reference ends with this call.
    let c = unsafe { CREATES.get() };
    // the oldest waiting create has the clearing to itself; a block that is clean already passes it
    let budget = if c.waiting.is_empty() { lichen_kcore::palloc::SCRUB_PASS } else { 0 };
    if !give(l, m, budget)
        && let Err(m) = c.waiting.push(m)
    {
        // cannot happen (one call in flight per place): refuse rather than lose it
        refuse(l, m, err::ENOMEM);
    }
}

/// Between mailbox polls: one clearing step for the oldest waiting create, and an answer to each whose block is clean.
#[cfg(shm_palloc)]
pub fn poll_creates(l: &mut crate::smp::Link) {
    // SAFETY: as `serve_create`.
    let c = unsafe { CREATES.get() };
    let now = crate::platform::hw::clint::mtime();
    if c.waiting.is_empty() || now.wrapping_sub(c.last) < crate::timebase::us_to_ticks(STEP_GAP_US) {
        return;
    }
    c.last = now;
    step(l, c);
}

/// A stage is over: its waiting creates get their blocks now, so core 1 gives them back like any other.
#[cfg(all(shm_palloc, feature = "check"))]
pub fn settle_creates(l: &mut crate::smp::Link) {
    // SAFETY: core 0 at the end of `Link::call`; the reference ends with this call.
    let c = unsafe { CREATES.get() };
    while !c.waiting.is_empty() {
        step(l, c);
    }
}

#[cfg(shm_palloc)]
fn step(l: &mut crate::smp::Link, c: &mut Creates) {
    let mut budget = lichen_kcore::palloc::SCRUB_PASS;
    c.waiting.sweep(|m| give(l, m, core::mem::take(&mut budget)));
}

/// Answer create `m` if its block is clean after zeroing at most `budget` bytes, or cannot be had; false: not yet.
#[cfg(shm_palloc)]
fn give(l: &mut crate::smp::Link, m: crate::smp::Msg, budget: usize) -> bool {
    use crate::smp::{Msg, OP_SYS, REPLY};
    use lichen_kcore::palloc::{Error, Kind, Life, Purpose, CACHED_BASE};
    let (i, size) = (m.a[0] as usize, m.a[2] as usize);
    if i >= MAX_PROCS || !size.is_power_of_two() {
        refuse(l, m, err::EINVAL);
        return true;
    }
    match crate::psram::alloc_kernel_stepped(Kind::Data, size, Purpose::ShmObject, Life::Service, budget) {
        Ok((h, b)) => {
            // a[4] marks the answer as SHM_CREATE's, so core 1 can return the block of one that matches no create
            let a = [m.a[0], 0, h.0, (CACHED_BASE + b.off) as u32, sys::SHM_CREATE as u32, 0];
            // a lost answer leaves the caller blocked until its stage ends (`Link::answer`), as for any forwarded call
            let _ = l.answer(Msg { op: OP_SYS | REPLY, seq: m.seq, a });
        }
        Err(Error::Dirty) => return false,
        Err(_) => refuse(l, m, err::ENOMEM),
    }
    true
}

#[cfg(shm_palloc)]
fn refuse(l: &mut crate::smp::Link, m: crate::smp::Msg, e: isize) {
    use crate::smp::{Msg, OP_SYS, REPLY};
    let a = [m.a[0], e as i32 as u32, 0, 0, sys::SHM_CREATE as u32, 0];
    let _ = l.answer(Msg { op: OP_SYS | REPLY, seq: m.seq, a });
}

/// Core 0: core 1 gave an SHM block back (OP_IPCN kind 6): the palloc block of `token` is freed, zeroed (palloc zeroes the pages at
/// free and again before any grant that finds them dirty, so a new object never reads an old one's bytes). A stale or
/// repeated token is `BadHandle` and changes nothing.
#[cfg(shm_palloc)]
pub fn serve_free(token: u32) {
    if crate::psram::free_shm(lichen_kcore::palloc::Handle(token)).is_err() {
        // not a live SHM block of that generation: counted, never a free
        let n = BAD_FREES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
        kprintln!("shm: bad free {token:#x} #{n}");
    }
}

/// Free notices core 0 refused (`BadHandle`): a repeat, a stale token or a wrong block. Zero in a correct run.
#[cfg(shm_palloc)]
static BAD_FREES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
