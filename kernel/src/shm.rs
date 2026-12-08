//! The kernel side of shared memory (#626): the memory behind `lichen_kcore::shm` and the four SHM calls.
//! `lichen_kcore::shm` decides (objects, windows, quotas); this file gives it memory, turns its windows into each
//! process's PMP view, and reaps dead objects.
//!
//! - **Memory:** a small static pool per hart (`POOL_BYTES`, aligned to its size so every block is one NAPOT entry),
//!   zeroed at allocation and at free. Palloc (#621) is core 0 only and thread-context only, so it cannot back a call
//!   that traps on core 1 without the forwarding path of #625 group b; until then the pool stands in. Objects, handles
//!   and windows are per hart, so every holder of an object runs on the hart that runs the call.
//! - **Revoke:** `sync` rebuilds the view of every process whose windows changed. The current one reloads before it
//!   returns to U (`k.reload`); a process that is not running loads its view without the window at its next switch.
//! - **Free:** a dead object's block goes back only when no hart's loaded PMP (per the shadows) still reaches it, so a
//!   revoked window that is still loaded is zeroed only after the reload. `reap` retries on every SHM call and tick.
use crate::global::Global;
use crate::kprintln;
use crate::sched::{Kernel, MAX_PROCS};
use lichen_abi::err;
use lichen_abi::rights::Kind;
use lichen_abi::sys;
use lichen_kcore::handles::Obj;
use lichen_kcore::shm::{Backing, Pool, PAGE};

const HARTS: usize = 2;
/// 16 KB per hart; the P4 check images carry 8 KB (their kernel bss has about 39 KB of room, and the one case that
/// uses a pool needs a single page).
const POOL_PAGES: u32 = if cfg!(all(feature = "esp32p4", feature = "check")) { 2 } else { 4 };
const POOL_BYTES: usize = POOL_PAGES as usize * PAGE as usize;

/// Where the pool's memory is. qemu-virt and the P4 check images: kernel bss (the check images' slot region holds their
/// apps, and #626's hardware row runs in check-b). ESP32-P4 prod: the L2MEM app-slot region, which prod links nothing
/// into (#662b: 0x4FF60000..0x4FF80000 stay free), one pool per hart; prod's bss has 1.8 KB of room left, so a pool
/// cannot live there.
#[cfg(any(not(feature = "esp32p4"), feature = "check"))]
mod mem {
    use super::{Global, HARTS, POOL_BYTES};
    #[cfg(not(feature = "esp32p4"))]
    #[repr(C, align(16384))]
    pub struct Mem([u8; POOL_BYTES]);
    #[cfg(feature = "esp32p4")]
    #[repr(C, align(8192))]
    pub struct Mem([u8; POOL_BYTES]);
    const _: () = assert!(core::mem::align_of::<Mem>() == POOL_BYTES || POOL_BYTES == 16384);
    static MEM: [Global<Mem>; HARTS] = [const { Global::new(Mem([0; POOL_BYTES])) }; HARTS];
    pub fn base(hart: usize) -> usize {
        MEM[hart].as_ptr() as usize
    }
}
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
mod mem {
    use super::{HARTS, POOL_BYTES};
    use lichen_kcore::slots::{NOLOAD_LIMIT, SLOT_DATA, SLOT_TEXT};
    /// The first byte of the free slot region (`__map_slots`, `kcore::slots`); hart h's pool follows hart h-1's.
    pub const POOL_BASE: usize = SLOT_TEXT;
    const _: () =
        assert!(POOL_BASE.is_multiple_of(POOL_BYTES), "a block is one NAPOT entry: the pool is aligned to itself");
    const _: () = assert!(POOL_BASE + HARTS * POOL_BYTES <= SLOT_DATA, "below the U data page, inside the free region");
    const _: () = assert!(SLOT_DATA + POOL_BYTES <= NOLOAD_LIMIT);
    pub fn base(hart: usize) -> usize {
        POOL_BASE + hart * POOL_BYTES
    }
}
const _: () = assert!(POOL_BYTES.is_power_of_two());

static POOLS: [Global<Pool>; HARTS] = [const {
    Global::new(match Pool::new(0, POOL_PAGES) {
        Some(p) => p,
        None => panic!("the pool size is a power of two"),
    })
}; HARTS];

fn hart() -> usize {
    #[cfg(feature = "esp32p4")]
    return crate::smp::hartid() & 1;
    #[cfg(not(feature = "esp32p4"))]
    0
}

/// This hart's pool as `Backing`.
struct Pooled<'a> {
    hart: usize,
    /// Does any stored view (loaded or not) grant U something in `[lo, hi)`? (rev-626 M2)
    stored: &'a dyn Fn(usize, usize) -> bool,
}
impl Pooled<'_> {
    fn base(&self) -> usize {
        mem::base(self.hart)
    }
}
impl Backing for Pooled<'_> {
    fn alloc(&mut self, len: u32) -> Option<(u32, u32)> {
        // SAFETY: this hart's pool, used only by this hart's trap handler (MIE clear); no other reference exists.
        let off = unsafe { POOLS[self.hart].get() }.alloc(len)? as usize;
        let addr = self.base() + off;
        // SAFETY: [addr, addr + len) is inside this hart's pool, which no process maps (it was free).
        unsafe { core::ptr::write_bytes(addr as *mut u8, 0, len as usize) };
        Some((addr as u32, addr as u32))
    }
    fn free(&mut self, token: u32, len: u32) -> bool {
        let (lo, hi) = (token as usize, token as usize + len as usize);
        if crate::pmp::any_shadow_grants(lo, hi) || (self.stored)(lo, hi) {
            return false;
        }
        // SAFETY: as `alloc`; no loaded view reaches the block (checked above), so nothing but the kernel touches it.
        unsafe { core::ptr::write_bytes(lo as *mut u8, 0, len as usize) };
        // SAFETY: as `alloc`.
        unsafe { POOLS[self.hart].get() }.free((lo - self.base()) as u32, len);
        true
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
    let dirty = k.objects.shm.take_dirty();
    for p in (0..MAX_PROCS).filter(|p| dirty & (1 << p) != 0) {
        if !apply(k, p) {
            // only a map adds a window, and `call` checks it; a removal always fit until a base plan grew into entries
            // 4-7: its windows are off now, and a process whose base plan owns them can no longer be trusted
            kprintln!("shm: process {p} view refused its windows");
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
        k.objects.shm.reap(&mut Pooled { hart: hart(), stored: &stored });
    }
}

/// The SHM calls (`gate` checked the handle and its MAP/READ or REVOKE right): None for any other call.
pub fn call(k: &mut Kernel, cur: usize, nr: usize, a: [usize; 6], o: Option<Obj>) -> Option<isize> {
    let obj = o.unwrap_or(Obj { kind: Kind::Legacy, rights: 0, object: 0, badge: 0 });
    let r = match nr {
        sys::SHM_CREATE => {
            // until palloc backs SHM, no process may ask for more than half the hart's pool (rev-626 M3)
            let max = k.procs[cur].grant.limits.shm_max.min(POOL_BYTES as u32 / 2);
            let len = u32::try_from(a[0]).unwrap_or(u32::MAX);
            k.objects.shm.create(cur, len, max, &mut Pooled { hart: hart(), stored: &|_, _| false }, &mut k.handles)
        }
        sys::SHM_MAP => map(k, cur, obj, a),
        sys::SHM_UNMAP => k.objects.shm.unmap(cur, obj),
        sys::SHM_REVOKE => k.objects.shm.revoke(obj),
        _ => return None,
    };
    sync(k);
    Some(r)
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

/// Where the first block of this hart's pool is: the address a fresh process's first SHM_MAP gets (the harness's
/// target for the revoke case).
#[cfg(feature = "check")]
pub fn pool_base() -> usize {
    mem::base(hart())
}

/// The row's second half (#626): after the process ended every object is gone and the pool is whole again.
#[cfg(feature = "check")]
pub fn settled(k: &mut Kernel) -> bool {
    sync(k);
    // SAFETY: this hart's pool, trap context with MIE clear, no other reference.
    let free = unsafe { POOLS[hart()].get() }.free_bytes() as usize;
    k.objects.shm.live() == 0 && free == POOL_BYTES
}
