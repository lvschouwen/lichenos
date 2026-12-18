//! Host tests of shared-memory grants (#626): map, transfer, revoke -> fault, quota and handle-limit refusals, and
//! cleanup on every exit path. "Fault" is the PMP oracle (`pmp::u_perms`) over the view the hart would load.
extern crate std;
use super::*;
use crate::handles::PER_APP;
use crate::objects::Objects;
use crate::pmp::{self, plan, u_perms, GRAN_P4};
use crate::view::{diff, View};
use lichen_abi::rights::{DUP, MAP, READ, TRANSFER};
use proptest::prelude::*;

const N: usize = 4;
const BASE: u32 = 0x4FF4_0000;
const POOL_PAGES: u32 = 8;
/// A PSRAM base for blocks the tests hand out.
const PS0: u32 = 0x4880_0000;

/// A pool backing that can be told a block is still reachable.
struct Mem {
    pool: Pool,
    reachable: bool,
    freed: std::vec::Vec<(u32, u32)>,
}
impl Mem {
    fn new() -> Self {
        Mem { pool: Pool::new(BASE, POOL_PAGES).unwrap(), reachable: false, freed: std::vec::Vec::new() }
    }
}
impl Backing for Mem {
    fn alloc(&mut self, len: u32) -> Option<(u32, u32)> {
        self.pool.alloc(len).map(|a| (a, a))
    }
    fn free(&mut self, token: u32, _base: u32, len: u32) -> bool {
        if self.reachable {
            return false;
        }
        self.pool.free(token, len);
        self.freed.push((token, len));
        true
    }
}

struct W {
    o: Objects<N>,
    h: Handles<N>,
    mem: Mem,
}
impl W {
    fn new() -> Self {
        let mut h = Handles::new();
        (0..N).for_each(|p| h.set_limit(p, PER_APP));
        W { o: Objects::new(), h, mem: Mem::new() }
    }
    fn create(&mut self, p: usize, len: u32, max: u32) -> isize {
        self.o.shm.create(p, len, max, &mut self.mem, &mut self.h)
    }
    fn obj(&self, p: usize, v: isize) -> Obj {
        self.h.get(p, v as usize).unwrap()
    }
    fn map(&mut self, p: usize, v: isize, prot: u32) -> isize {
        let Some(o) = self.h.get(p, v as usize) else { return err::EBADF };
        self.o.shm.map(p, o, v as u32, prot)
    }
    /// The view process `p` would load: an app's text and data, plus its windows.
    fn view(&mut self, p: usize) -> View {
        let r = |base: u32, perm| Region { base, end: base as u64 + 0x1000, perm };
        let mut v =
            View::new(plan(&[r(0x4FF1_0000, pmp::R | pmp::X), r(0x4FF1_1000, R | W)], GRAN_P4).unwrap(), GRAN_P4)
                .unwrap();
        v.set_windows(&self.o.shm.windows_of(p)).unwrap();
        v
    }
    fn close(&mut self, p: usize, v: isize) -> isize {
        self.o.close(p, v as usize, &mut self.h)
    }
    fn reap(&mut self) -> usize {
        self.o.shm.reap(&mut self.mem)
    }
}

fn perms(v: &View, a: u32) -> u8 {
    u_perms(v.entries(), a)
}

#[test]
fn create_rounds_to_a_block_and_hands_out_every_right() {
    let mut w = W::new();
    let v = w.create(0, 100, 1 << 20);
    assert!(v > 0);
    let o = w.obj(0, v);
    assert_eq!(o.kind, Kind::Shm);
    assert_eq!(o.rights, Kind::Shm.create());
    assert_ne!(o.rights & rights::REVOKE, 0);
    assert_eq!(w.o.shm.usage(0).bytes, PAGE);
    assert_eq!(w.o.shm.len_of(o), PAGE, "SHM_MAP's a1: the block, not the 100 bytes asked");
    let v2 = w.create(0, 5000, 1 << 20);
    assert_eq!(w.o.shm.usage(0), Usage { objects: 2, bytes: PAGE + 8192, windows: 0, mapped: 0 });
    assert!(v2 > 0);
}

#[test]
fn map_gives_the_block_and_the_window_grants_exactly_it() {
    let mut w = W::new();
    let v = w.create(0, 8192, 1 << 20);
    let a = w.map(0, v, prot::ALL);
    assert_eq!(a as u32 % 8192, 0, "naturally aligned");
    assert!(a as u32 >= BASE);
    let view = w.view(0);
    assert_eq!(perms(&view, a as u32), R | W);
    assert_eq!(perms(&view, a as u32 + 8191), R | W);
    assert_eq!(perms(&view, a as u32 + 8192), 0, "one byte past the block");
    assert_eq!(perms(&view, a as u32 - 1), 0, "one byte before it");
    // the window is entry 4, and the view is still a safe one
    assert_ne!(view.entries()[pmp::WINDOW_FIRST].cfg, 0);
    assert!(pmp::view_ok(view.entries(), GRAN_P4));
}

#[test]
fn a_read_only_map_is_read_only() {
    let mut w = W::new();
    let v = w.create(0, 4096, 1 << 20);
    let a = w.map(0, v, prot::READ);
    assert_eq!(perms(&w.view(0), a as u32), R);
    // a dup without WRITE cannot map writable (EPERM), and write-only is EINVAL
    let d = w.o.dup(0, w.obj(0, v), READ | MAP, &mut w.h);
    assert!(d > 0);
    assert_eq!(w.map(0, d, prot::WRITE), err::EINVAL);
    assert_eq!(w.map(0, d, prot::ALL), err::EPERM);
}

#[test]
fn revoke_removes_the_window_everywhere_and_the_holder_faults() {
    let mut w = W::new();
    let v = w.create(0, 4096, 1 << 20);
    let a = w.map(0, v, prot::ALL) as u32;
    // process 1 holds a read-only dup (handed over by a transfer)
    let d = w.o.dup(0, w.obj(0, v), READ | MAP | TRANSFER, &mut w.h);
    let moved = w.h.create(1, Kind::Shm, READ | MAP, w.obj(0, v).object);
    w.o.shm.acquire(w.obj(0, v).object);
    assert!(d > 0 && moved > 0);
    assert_eq!(w.map(1, moved, prot::READ) as u32, a);
    let (before0, before1) = (w.view(0), w.view(1));
    assert_eq!(perms(&before1, a), R);
    let _ = w.o.shm.take_dirty();

    let creator = w.obj(0, v);
    assert_eq!(w.o.shm.revoke(creator), 0);

    assert_eq!(w.o.shm.take_dirty(), 0b11, "both holders must reload");
    let (after0, after1) = (w.view(0), w.view(1));
    assert_eq!((perms(&after0, a), perms(&after1, a)), (0, 0), "the next access faults");
    // the reload writes the window entry's cfg byte (pmpcfg1) and the old address stays where it was
    let d0 = diff(before0.entries(), &after0);
    assert!(d0.cfg[1].is_some(), "{d0:?}");
    assert_eq!(after0.entries()[pmp::WINDOW_FIRST].cfg, 0);
    let d1 = diff(before1.entries(), &after1);
    assert!(d1.cfg[1].is_some());
    // the handle stays and answers EREVOKED on map; revoke again is harmless
    assert_eq!(w.map(1, moved, prot::READ), err::EREVOKED);
    assert_eq!(w.map(0, v, prot::READ), err::EREVOKED);
    assert_eq!(w.o.shm.revoke(creator), 0);
}

#[test]
fn closing_or_ending_the_revoke_handle_revokes_for_everyone() {
    let mut w = W::new();
    let v = w.create(0, 4096, 1 << 20);
    let moved = w.h.create(1, Kind::Shm, READ | MAP, w.obj(0, v).object);
    w.o.shm.acquire(w.obj(0, v).object);
    let a = w.map(1, moved, prot::READ) as u32;
    assert_eq!(perms(&w.view(1), a), R);
    assert_eq!(w.close(0, v), 0);
    assert_eq!(perms(&w.view(1), a), 0, "the creator closed its REVOKE handle");
    assert_eq!(w.map(1, moved, prot::READ), err::EREVOKED);
    // creator exit path: release_proc does the same
    let mut w = W::new();
    let v = w.create(0, 4096, 1 << 20);
    let moved = w.h.create(1, Kind::Shm, READ | MAP, w.obj(0, v).object);
    w.o.shm.acquire(w.obj(0, v).object);
    let a = w.map(1, moved, prot::READ) as u32;
    w.o.release_proc(0, &mut w.h);
    assert_eq!(perms(&w.view(1), a), 0, "the creator ended");
    assert_eq!(w.o.shm.usage(0), Usage::default());
}

#[test]
fn closing_a_mapped_handle_unmaps_it() {
    let mut w = W::new();
    let v = w.create(0, 4096, 1 << 20);
    let a = w.map(0, v, prot::READ) as u32;
    let d = w.o.dup(0, w.obj(0, v), READ | MAP, &mut w.h);
    assert_eq!(w.map(0, d, prot::READ), err::EBUSY, "mapped once per process");
    assert_eq!(w.close(0, d), 0);
    assert_eq!(perms(&w.view(0), a), R, "the dup was not the handle it was mapped through");
    assert_eq!(w.close(0, v), 0);
    assert_eq!(perms(&w.view(0), a), 0, "no handle, no access");
    assert_eq!(w.o.shm.usage(0).windows, 0);
}

#[test]
fn unmap_frees_the_entry_for_reuse_and_a_fifth_window_is_enospc() {
    let mut w = W::new();
    let mut vs: std::vec::Vec<isize> = (0..4).map(|_| w.create(0, 4096, 1 << 20)).collect();
    // a fifth object, made by process 1 and handed to process 0 (one process creates at most half the table)
    let other = w.create(1, 4096, 1 << 20);
    vs.push(w.h.create(0, Kind::Shm, READ | MAP, w.obj(1, other).object));
    w.o.shm.acquire(w.obj(1, other).object);
    let addrs: std::vec::Vec<isize> = vs[..4].iter().map(|&v| w.map(0, v, prot::READ)).collect();
    assert!(addrs.iter().all(|&a| a > 0));
    assert_eq!(w.map(0, vs[4], prot::READ), err::ENOSPC);
    let view = w.view(0);
    assert!((0..4).all(|k| view.entries()[pmp::WINDOW_FIRST + k].cfg != 0));
    // free window 1, map the fifth: it takes that same entry
    assert_eq!(w.o.shm.unmap(0, w.obj(0, vs[1])), 0);
    assert_eq!(w.o.shm.unmap(0, w.obj(0, vs[1])), err::EINVAL, "not mapped any more");
    assert_eq!(perms(&w.view(0), addrs[1] as u32), 0);
    let a5 = w.map(0, vs[4], prot::READ) as u32;
    let view = w.view(0);
    assert_eq!(perms(&view, a5), R);
    assert!((0..4).all(|k| view.entries()[pmp::WINDOW_FIRST + k].cfg != 0));
    assert_eq!(w.o.shm.usage(0).windows, 4);
}

#[test]
fn the_quota_and_the_object_table_refuse_and_leave_nothing_behind() {
    let mut w = W::new();
    assert_eq!(w.create(0, 0, 1 << 20), err::EINVAL);
    assert_eq!(w.create(0, u32::MAX, u32::MAX), err::EINVAL);
    assert!(w.create(0, 8192, 12288) > 0);
    assert_eq!(w.create(0, 8192, 12288), err::ENOMEM, "8 KB + 8 KB is past 12 KB");
    assert!(w.create(0, 4096, 12288) > 0);
    assert_eq!(w.create(0, 1, 12288), err::ENOMEM, "exactly at the quota");
    assert_eq!(w.o.shm.usage(0).bytes, 12288);
    // the pool, not the quota: 8 pages in all
    assert_eq!(w.create(1, 32768, 1 << 20), err::ENOMEM);
    assert_eq!(w.o.shm.usage(1), Usage::default());
    assert_eq!(w.h.count(1), 0, "a refused create leaves no handle");
    // the object table: four processes fill it, a ninth object is ENOSPC
    let mut w = W::new();
    w.mem.pool = Pool::new(BASE, 32).unwrap();
    for i in 0..OBJECTS {
        assert!(w.create(i % N, 4096, 1 << 20) > 0, "{i}");
    }
    assert_eq!(w.create(0, 4096, 1 << 20), err::ENOSPC);
}

#[test]
fn one_process_cannot_take_the_whole_table() {
    let mut w = W::new();
    for _ in 0..PER_PROC_OBJECTS {
        assert!(w.create(0, 4096, 1 << 20) > 0);
    }
    assert_eq!(w.create(0, 4096, 1 << 20), err::ENOSPC, "half the table is one process's most");
    assert!(w.create(1, 4096, 1 << 20) > 0, "the others still have room");
}

#[test]
fn a_failed_removal_leaves_no_window_and_nothing_reaches_the_block() {
    let mut w = W::new();
    let v = w.create(0, 4096, 1 << 20);
    let a = w.map(0, v, prot::ALL) as u64;
    let mut view = w.view(0);
    assert!(view.grants_any(a, a + 4096));
    view.clear_windows();
    assert!(!view.grants_any(a, a + 4096));
    assert_eq!(perms(&view, a as u32), 0);
    assert!(pmp::view_ok(view.entries(), GRAN_P4));
}

#[test]
fn the_handle_limit_refuses_a_create_and_frees_the_block() {
    let mut w = W::new();
    w.h.set_limit(0, 1);
    assert!(w.create(0, 4096, 1 << 20) > 0);
    let free = w.mem.pool.free_bytes();
    assert_eq!(w.create(0, 4096, 1 << 20), err::EMFILE);
    assert_eq!(w.mem.pool.free_bytes(), free, "nothing allocated");
    assert_eq!(w.o.shm.live(), 1);
    // a transfer into a full table moves nothing
    let v = w.h.get(0, w.h.first_of(0).unwrap()).unwrap();
    w.h.set_limit(1, 0);
    assert_eq!(w.h.create(1, Kind::Shm, READ, v.object), err::EMFILE);
}

#[test]
fn memory_returns_with_the_last_handle_and_only_when_unreachable() {
    let mut w = W::new();
    let v = w.create(0, 4096, 8192);
    let d = w.o.dup(0, w.obj(0, v), READ | MAP | DUP, &mut w.h);
    let free = w.mem.pool.free_bytes();
    assert_eq!(w.close(0, v), 0);
    assert!(!w.o.shm.pending(), "a handle is left");
    assert_eq!(w.o.shm.usage(0).bytes, 4096, "the creator's REVOKE handle went, memory is held until the last");
    w.mem.reachable = true; // a hart's shadow still holds the window
    assert_eq!(w.close(0, d), 0);
    assert!(w.o.shm.pending());
    assert_eq!(w.reap(), 0, "kept while reachable");
    assert_eq!(w.o.shm.usage(0).bytes, 4096, "still charged");
    w.mem.reachable = false;
    assert_eq!(w.reap(), 1);
    assert_eq!(w.mem.pool.free_bytes(), free + 4096);
    assert_eq!((w.o.shm.live(), w.o.shm.usage(0)), (0, Usage::default()));
    assert!(w.create(0, 4096, 8192) > 0, "the charge ended with the memory");
}

#[test]
fn a_process_end_leaves_no_window_charge_or_object() {
    let mut w = W::new();
    let v = w.create(2, 4096, 1 << 20);
    let a = w.map(2, v, prot::ALL) as u32;
    assert_eq!(perms(&w.view(2), a), R | W);
    w.o.release_proc(2, &mut w.h);
    assert_eq!(perms(&w.view(2), a), 0);
    assert_eq!(w.o.shm.usage(2), Usage::default());
    assert_eq!(w.h.count(2), 0);
    assert_eq!(w.reap(), 1);
    assert_eq!(w.o.shm.live(), 0);
    assert_eq!(w.mem.pool.free_bytes(), POOL_PAGES * PAGE);
}

#[test]
fn windows_refuse_overlap_x_unaligned_and_a_full_base() {
    let g = GRAN_P4;
    let reg = |base: u32, len: u64, perm| Some(Region { base, end: base as u64 + len, perm });
    let base = [Region { base: 0x4FF1_0000, end: 0x4FF1_1000, perm: pmp::R | pmp::X }];
    let mut p = plan(&base, g).unwrap();
    let none = [None; WINDOWS];
    let mut ws = none;
    ws[0] = reg(0x4FF1_0000, 4096, R);
    assert_eq!(p.set_windows(&ws, g), Err(pmp::PlanError::Overlap), "over the app's text");
    ws[0] = reg(BASE, 4096, R | pmp::X);
    assert_eq!(p.set_windows(&ws, g), Err(pmp::PlanError::BadPerm));
    ws[0] = reg(BASE + 4096, 8192, R);
    assert_eq!(p.set_windows(&ws, g), Err(pmp::PlanError::Unaligned), "not aligned to its size: not one NAPOT");
    ws[0] = reg(BASE, 4096, R);
    ws[1] = reg(BASE, 4096, R | W);
    assert_eq!(p.set_windows(&ws, g), Err(pmp::PlanError::Overlap), "two windows on one block");
    assert_eq!(p.entries()[pmp::WINDOW_FIRST].cfg, 0, "atomic: nothing was written");
    // a base plan that already reaches entry 4 leaves no room
    let rs: std::vec::Vec<Region> = (0..5)
        .map(|i| Region { base: 0x4FF1_0000 + i * 0x2000, end: 0x4FF1_0000 + i as u64 * 0x2000 + 0x1000, perm: R })
        .collect();
    let mut full = plan(&rs, g).unwrap();
    assert!(full.used() > pmp::WINDOW_FIRST);
    assert_eq!(full.set_windows(&[None; WINDOWS], g), Ok(()), "no window asked: the base's entries stay");
    let mut ws = [None; WINDOWS];
    ws[0] = reg(BASE, 4096, R);
    assert_eq!(full.set_windows(&ws, g), Err(pmp::PlanError::Budget));
}

#[test]
fn a_view_takes_a_psram_window_only_as_an_shm_block() {
    use crate::palloc::{CACHED_BASE, DATA_ARENA, EXEC_ARENA, UNCACHED_BASE};
    let win = |base: usize, len: usize, perm| {
        let mut ws = [None; WINDOWS];
        ws[0] = Some(Region { base: base as u32, end: (base + len) as u64, perm });
        ws
    };
    let mut w = W::new();
    let mut v = w.view(0);
    // a data-arena block through the cached alias: read-only and read-write both fit
    let blk = CACHED_BASE + 0x80_0000;
    assert!(v.set_windows(&win(blk, 0x10_0000, R)).is_ok());
    assert!(v.set_windows(&win(blk, 0x10_0000, R | W)).is_ok());
    assert!(v.windows_fit(&win(blk, 0x10_0000, R)));
    // never the uncached alias, kernel PSRAM, the hole, or executable
    assert!(v.set_windows(&win(UNCACHED_BASE + 0x80_0000, 0x1000, R)).is_err(), "uncached alias");
    assert!(v.set_windows(&win(CACHED_BASE, 0x1000, R)).is_err(), "kernel PSRAM");
    assert!(v.set_windows(&win(CACHED_BASE + crate::palloc::HOLE_START, 0x1000, R)).is_err(), "the hole");
    assert!(v.set_windows(&win(CACHED_BASE + EXEC_ARENA.0, 0x1000, R | crate::pmp::X)).is_err(), "executable");
    assert!(DATA_ARENA.0 < 0x80_0000);
}

#[test]
fn pool_blocks_are_aligned_and_disjoint() {
    let mut p = Pool::new(BASE, 8).unwrap();
    let a = p.alloc(8192).unwrap();
    let b = p.alloc(4096).unwrap();
    let c = p.alloc(16384).unwrap();
    assert!([a, b, c].iter().zip([8192, 4096, 16384]).all(|(&x, l)| x % l == 0));
    p.free(a, 8192);
    assert_eq!(p.alloc(8192), Some(a));
    assert!(Pool::new(BASE + 4096, 8).is_none() && Pool::new(BASE, 3).is_none() && Pool::new(BASE, 64).is_none());
    assert!(p.alloc(3000).is_none() && p.alloc(65536).is_none());
}

proptest! {
    /// Whatever the sequence, a revoked object grants nothing in any view, and the books balance at the end.
    #[test]
    fn revoke_always_closes_the_window(ops in proptest::collection::vec((0usize..N, 0u8..6, 0usize..3), 1..60)) {
        let mut w = W::new();
        let mut hs: std::vec::Vec<(usize, isize)> = std::vec::Vec::new();
        for (p, op, k) in ops {
            match op {
                0 => { let v = w.create(p, 4096 << k, 1 << 20); if v > 0 { hs.push((p, v)); } }
                1 => if let Some(&(q, v)) = hs.get(k) { let _ = w.map(q, v, prot::ALL); },
                2 => if let Some(&(q, v)) = hs.get(k) { if let Some(o) = w.h.get(q, v as usize) { w.o.shm.revoke(o); } },
                3 => if let Some(&(q, v)) = hs.get(k) { let _ = w.close(q, v); },
                4 => { w.o.release_proc(p, &mut w.h); w.h.set_limit(p, PER_APP); }
                _ => { w.reap(); }
            }
            for q in 0..N {
                let _ = w.o.shm.windows_of(q); // never panics, and the view stays safe
                let v = w.view(q);
                prop_assert!(pmp::view_ok(v.entries(), GRAN_P4));
            }
        }
        for q in 0..N { w.o.release_proc(q, &mut w.h); }
        w.reap();
        prop_assert_eq!(w.o.shm.live(), 0);
        prop_assert_eq!(w.mem.pool.free_bytes(), POOL_PAGES * PAGE);
    }
}

#[test]
fn a_process_without_windows_ends_without_a_view_rebuild() {
    // fault_containment bench (9a8100e3): every process end rebuilt the view through the PMP planner, +10 us
    let mut w = W::new();
    w.o.release_proc(3, &mut w.h);
    assert_eq!(w.o.shm.take_dirty(), 0);
    let v = w.create(2, 4096, 1 << 20);
    w.map(2, v, prot::READ);
    let _ = w.o.shm.take_dirty();
    w.o.release_proc(2, &mut w.h);
    assert_eq!(w.o.shm.take_dirty(), 1 << 2, "one with a window still does");
}

// ---- #792: the two-step create, the rounded quota, the system total ----

/// A System-origin create (what gfx and the core apps are).
fn begin(w: &mut W, p: usize, len: u32, max: u32, sys: u32) -> Result<Begun, isize> {
    w.o.shm.create_begin(p, len, max, sys, true, &mut w.h)
}

/// An SD or user create: held to its grant and out of the System's reserve.
fn begin_sd(w: &mut W, p: usize, len: u32, max: u32, sys: u32) -> Result<Begun, isize> {
    w.o.shm.create_begin(p, len, max, sys, false, &mut w.h)
}

#[test]
fn a_create_is_charged_at_the_rounded_size_and_remembers_what_was_asked() {
    let mut w = W::new();
    // a full-screen 720x720 RGB565 surface: 1,036,800 B asked, a 1 MiB block charged
    let b = begin(&mut w, 0, 1_036_800, 1 << 20, 8 << 20).unwrap();
    assert_eq!(b.size, 1 << 20);
    assert_eq!((w.o.shm.usage(0).bytes, w.o.shm.total()), (1 << 20, 1 << 20));
    // pending: no window yet, not mappable, the handle exists
    let o = w.obj(0, b.handle);
    assert_eq!(w.o.shm.map(0, o, b.handle as u32, prot::ALL), err::EBADF);
    assert_eq!(w.o.shm.creating(0), Some(0));
    assert_eq!(w.o.shm.create_finish(0, Ok((BASE, BASE)), &mut w.h), Finish::Created(b.handle));
    assert_eq!((w.o.shm.len_of(o), w.o.shm.logical_of(o)), (1 << 20, 1_036_800));
    assert_eq!(w.o.shm.creating(0), None);
    // the quota is the rounded size: 1 MiB more than 1.5 MiB total is refused, though the bytes asked would fit
    assert_eq!(begin(&mut w, 0, 600_000, (1 << 20) + (1 << 19), 8 << 20), Err(err::ENOMEM));
    assert_eq!(w.o.shm.usage(0).objects, 1, "nothing was left behind");
}

#[test]
fn sizes_round_up_to_an_aligned_block_and_absurd_ones_are_refused() {
    let mut w = W::new();
    for (ask, want) in [(1, PAGE), (PAGE, PAGE), (PAGE + 1, 2 * PAGE), (300_000, 1 << 19), (OBJECT_MAX, OBJECT_MAX)] {
        let b = begin_sd(&mut w, 0, ask, u32::MAX, u32::MAX).unwrap();
        assert!(b.size.is_power_of_two() && b.size >= ask, "{ask}");
        assert_eq!(b.size, want, "{ask}");
        assert_eq!(w.o.shm.create_finish(0, Ok((0, 0)), &mut w.h), Finish::Created(b.handle));
        let o = w.obj(0, b.handle);
        w.h.remove(0, b.handle as usize);
        w.o.shm.release(o);
        assert_eq!(w.o.shm.reap(&mut w.mem), 1);
    }
    for bad in [0, OBJECT_MAX + 1, u32::MAX] {
        assert_eq!(begin_sd(&mut w, 0, bad, u32::MAX, u32::MAX), Err(err::EINVAL), "{bad}");
    }
    assert_eq!(w.o.shm.live(), 0);
}

#[test]
fn the_system_total_and_the_object_table_refuse_without_partial_state() {
    let mut w = W::new();
    // processes 0..3 take 2 MiB each of an 8 MiB total; the fifth object would pass the total
    let mut held = std::vec::Vec::new();
    for p in 0..N {
        for _ in 0..2 {
            let b = begin(&mut w, p, 1 << 20, 4 << 20, 8 << 20).unwrap();
            assert_eq!(w.o.shm.create_finish(p, Ok((0, 0)), &mut w.h), Finish::Created(b.handle));
            held.push((p, b.handle));
        }
    }
    assert_eq!(w.o.shm.total(), 8 << 20);
    let hc = w.h.count(0);
    assert_eq!(begin(&mut w, 0, PAGE, 4 << 20, 8 << 20), Err(err::ENOMEM), "the system total");
    assert_eq!(w.h.count(0), hc, "no handle left behind");
    assert_eq!((w.o.shm.live(), w.o.shm.total()), (8, 8 << 20));
    // giving one back gives back its charge exactly once
    let (p, v) = held.pop().unwrap();
    let o = w.obj(p, v);
    w.h.remove(p, v as usize);
    w.o.shm.release(o);
    assert_eq!(w.o.shm.reap(&mut w.mem), 1);
    assert_eq!(w.o.shm.reap(&mut w.mem), 0, "freed once");
    assert_eq!(w.o.shm.total(), 7 << 20);
}

#[test]
fn a_failed_block_undoes_the_create() {
    let mut w = W::new();
    let hc = w.h.count(1);
    let b = begin(&mut w, 1, 1 << 20, 4 << 20, 8 << 20).unwrap();
    assert_eq!(w.h.count(1), hc + 1);
    assert_eq!(w.o.shm.create_finish(1, Err(err::ENOMEM), &mut w.h), Finish::Failed(err::ENOMEM));
    assert!(w.h.get(1, b.handle as usize).is_none(), "the handle went with it");
    assert_eq!((w.o.shm.usage(1), w.o.shm.total(), w.o.shm.live(), w.h.count(1)), (Usage::default(), 0, 0, hc));
}

#[test]
fn a_creator_that_ends_mid_create_leaves_an_orphan_that_frees_what_arrives() {
    let mut w = W::new();
    let b = begin(&mut w, 2, 1 << 20, 4 << 20, 8 << 20).unwrap();
    w.o.release_proc(2, &mut w.h);
    assert_eq!(w.h.count(2), 0);
    assert_eq!(w.o.shm.creating(2), Some(0), "the answer still finds it");
    assert_eq!(w.o.shm.total(), 1 << 20, "charged until the block is back");
    // the block arrives: the object is dead at once and the normal reap gives it back, exactly once
    assert_eq!(w.o.shm.create_finish(2, Ok((BASE, BASE)), &mut w.h), Finish::Gone);
    assert_eq!((w.o.shm.live(), w.o.shm.total()), (1, 1 << 20), "charged until the memory is back");
    assert!(w.h.get(2, b.handle as usize).is_none());
    assert_eq!(w.reap(), 1);
    assert_eq!(w.reap(), 0);
    assert_eq!((w.o.shm.live(), w.o.shm.total(), w.o.shm.usage(2)), (0, 0, Usage::default()));
    assert_eq!(w.mem.freed, [(BASE, 1 << 20)]);
    // and when the block never arrives (an error), nothing is left either
    let _ = begin(&mut w, 3, 1 << 20, 4 << 20, 8 << 20).unwrap();
    w.o.release_proc(3, &mut w.h);
    assert_eq!(w.o.shm.create_finish(3, Err(err::ENOMEM), &mut w.h), Finish::Gone);
    assert_eq!((w.o.shm.live(), w.o.shm.total()), (0, 0));
    // an answer nobody waits for returns its block
    assert_eq!(w.o.shm.create_finish(1, Ok((BASE, BASE)), &mut w.h), Finish::Stray(BASE));
}

#[test]
fn one_create_in_flight_per_process() {
    let mut w = W::new();
    begin(&mut w, 0, PAGE, 1 << 20, 8 << 20).unwrap();
    assert_eq!(begin(&mut w, 0, PAGE, 1 << 20, 8 << 20), Err(err::EBUSY));
    assert!(begin(&mut w, 1, PAGE, 1 << 20, 8 << 20).is_ok(), "another process is independent");
}

#[test]
fn a_recipient_exit_and_the_creator_exit_free_the_block_once() {
    let mut w = W::new();
    let b = begin(&mut w, 0, 1 << 20, 4 << 20, 8 << 20).unwrap();
    assert_eq!(w.o.shm.create_finish(0, Ok((BASE, BASE)), &mut w.h), Finish::Created(b.handle));
    // hand the recipient (process 1) a read-only handle by dup+transfer semantics: model it with a second reference
    let o = w.obj(0, b.handle);
    w.o.shm.acquire(o.object);
    let r = w.h.create(1, Kind::Shm, rights::READ | rights::MAP, o.object);
    assert!(r > 0);
    assert!(w.map(1, r, prot::READ) >= 0);
    w.o.release_proc(0, &mut w.h);
    // the creator's end revoked the object: the recipient's window is gone, its handle is not
    assert_eq!(w.o.shm.reap(&mut w.mem), 0, "the recipient still holds a handle");
    assert_eq!(w.o.shm.usage(1).windows, 0);
    assert_eq!(w.map(1, r, prot::READ), err::EREVOKED);
    w.o.release_proc(1, &mut w.h);
    assert_eq!(w.o.shm.reap(&mut w.mem), 1);
    assert_eq!(w.o.shm.reap(&mut w.mem), 0, "freed once");
    assert_eq!((w.o.shm.live(), w.o.shm.total()), (0, 0));
    assert_eq!(w.mem.freed.len(), 1);
}

/// Cross-hart revocation (#792): the block goes back only when no loaded view on EITHER hart still grants it. Views are
/// snapshots (what each hart has loaded); a revoke changes the table at once but a hart's loaded view only at its next
/// reload, so the free is refused until both have reloaded.
#[test]
fn the_block_is_freed_only_after_every_harts_loaded_view_dropped_the_window() {
    struct Loaded(std::vec::Vec<View>);
    impl Backing for Loaded {
        fn alloc(&mut self, _: u32) -> Option<(u32, u32)> {
            None
        }
        fn free(&mut self, _token: u32, base: u32, len: u32) -> bool {
            !self.0.iter().any(|v| v.grants_any(base as u64, base as u64 + len as u64))
        }
    }
    // a 1 MiB block in the data arena through the cached alias (a PSRAM window)
    const PS: u32 = 0x4880_0000;
    let mut w = W::new();
    let b = begin(&mut w, 0, 1 << 20, 4 << 20, 8 << 20).unwrap();
    assert_eq!(w.o.shm.create_finish(0, Ok((PS, PS)), &mut w.h), Finish::Created(b.handle));
    let o = w.obj(0, b.handle);
    // a recipient on the other hart (process 1; its table is a second hart's in the kernel, modelled here by a snapshot)
    w.o.shm.acquire(o.object);
    let r = w.h.create(1, Kind::Shm, rights::READ | rights::MAP, o.object);
    assert!(w.map(0, b.handle, prot::ALL) >= 0 && w.map(1, r, prot::READ) >= 0);
    let (v0, v1) = (w.view(0), w.view(1));
    assert!(v0.grants_any(PS as u64, PS as u64 + 1) && v1.grants_any(PS as u64, PS as u64 + 1));
    // both holders let go; the table has no window, the loaded snapshots still do
    w.o.release_proc(0, &mut w.h);
    w.o.release_proc(1, &mut w.h);
    assert!(w.o.shm.pending());
    let mut loaded = Loaded(std::vec![v0, v1]);
    assert_eq!(w.o.shm.reap(&mut loaded), 0, "both loaded views still reach the block");
    // one hart reloads: the other's view still holds it back
    loaded.0[0] = w.view(0);
    assert_eq!(w.o.shm.reap(&mut loaded), 0, "one hart's reload is not enough");
    loaded.0[1] = w.view(1);
    assert_eq!(w.o.shm.reap(&mut loaded), 1);
    assert_eq!(w.o.shm.reap(&mut loaded), 0);
    assert_eq!((w.o.shm.live(), w.o.shm.total()), (0, 0));
}

/// An orphan's answer never touches the charge of whoever holds its creator's place now (the place index is reused by
/// the next process): success or failure, only the system total follows the block.
#[test]
fn an_orphans_answer_leaves_the_places_next_process_uncharged_and_unrefunded() {
    for ok in [true, false] {
        let mut w = W::new();
        begin(&mut w, 2, 1 << 20, 4 << 20, 8 << 20).unwrap();
        w.o.release_proc(2, &mut w.h);
        // the place's next process, before the answer arrives: it holds 4 KB (its own object, charged to it)
        w.o.shm.charged[2] = PAGE;
        let got = if ok { Ok((BASE, BASE)) } else { Err(err::ENOMEM) };
        assert_eq!(w.o.shm.create_finish(2, got, &mut w.h), Finish::Gone);
        assert_eq!(w.o.shm.charged[2], PAGE, "the new process's charge is exactly what it was ({ok})");
        if ok {
            assert_eq!(w.o.shm.total(), 1 << 20, "the orphan's block still counts against the system");
            assert_eq!(w.reap(), 1);
            assert_eq!(w.o.shm.charged[2], PAGE, "its reap refunds nobody ({ok})");
        }
        assert_eq!((w.o.shm.total(), w.o.shm.live()), (0, 0));
    }
}

/// A block whose creator ended but a recipient still holds is charged to the system total until it is really back, and
/// the creator's exit changes nothing about its successor's quota (its own grant: no more, no less).
#[test]
fn a_lingering_block_counts_against_the_system_and_never_raises_the_successors_quota() {
    let mut w = W::new();
    let b = begin(&mut w, 0, 1 << 20, 1 << 20, 2 << 20).unwrap();
    assert_eq!(w.o.shm.create_finish(0, Ok((BASE, BASE)), &mut w.h), Finish::Created(b.handle));
    let o = w.obj(0, b.handle);
    w.o.shm.acquire(o.object);
    let r = w.h.create(1, Kind::Shm, rights::READ | rights::MAP, o.object);
    assert!(r > 0);
    w.o.release_proc(0, &mut w.h);
    // the creator is gone, the recipient holds the block: the system still counts it
    assert_eq!((w.o.shm.total(), w.o.shm.live(), w.o.shm.usage(0).bytes), (1 << 20, 1, 0));
    // the successor in place 0 has its own quota (1 MiB) and the system has 1 MiB left of 2: one more block fits, the
    // second would pass the system total, and a third would pass nothing the successor is owed
    w.h.set_limit(0, PER_APP); // the loader gives the new process its handle quota
    let c = begin(&mut w, 0, 1 << 20, 1 << 20, 2 << 20).unwrap();
    assert_eq!(w.o.shm.create_finish(0, Ok((BASE + (2 << 20), BASE + (2 << 20))), &mut w.h), Finish::Created(c.handle));
    assert_eq!(begin(&mut w, 0, PAGE, 1 << 20, 2 << 20), Err(err::ENOMEM), "its quota (and the system's) is full");
    assert_eq!(w.o.shm.total(), 2 << 20);
    // the recipient lets go: the lingering block returns, the successor's charge is its own block alone
    w.o.release_proc(1, &mut w.h);
    assert_eq!(w.reap(), 1);
    assert_eq!((w.o.shm.total(), w.o.shm.usage(0).bytes), (1 << 20, 1 << 20));
}

/// A free that cannot be queued (core 0's queue has no room) only delays: the object stays dead and charged, `reap` asks
/// again, and the block is handed over exactly once when the backing takes it.
#[test]
fn a_free_that_cannot_be_queued_is_retried_never_dropped() {
    struct Slow {
        refuse: u32,
        taken: std::vec::Vec<(u32, u32, u32)>,
    }
    impl Backing for Slow {
        fn alloc(&mut self, _: u32) -> Option<(u32, u32)> {
            None
        }
        fn free(&mut self, token: u32, base: u32, len: u32) -> bool {
            if self.refuse > 0 {
                self.refuse -= 1;
                return false;
            }
            self.taken.push((token, base, len));
            true
        }
    }
    let mut w = W::new();
    let b = begin(&mut w, 0, 1 << 20, 4 << 20, 8 << 20).unwrap();
    assert_eq!(w.o.shm.create_finish(0, Ok((7, BASE)), &mut w.h), Finish::Created(b.handle));
    w.o.release_proc(0, &mut w.h);
    let mut back = Slow { refuse: 3, taken: std::vec::Vec::new() };
    for _ in 0..3 {
        assert_eq!(w.o.shm.reap(&mut back), 0);
        assert!(w.o.shm.pending(), "still waiting, still counted");
        assert_eq!(w.o.shm.total(), 1 << 20);
    }
    assert_eq!(w.o.shm.reap(&mut back), 1);
    assert_eq!(w.o.shm.reap(&mut back), 0, "once");
    assert_eq!(back.taken, [(7, BASE, 1 << 20)]);
    assert_eq!((w.o.shm.total(), w.o.shm.live()), (0, 0));
}

// ---- #792 M2: the System's reserve ----

/// SD processes can fill the system total only up to what is left after the System's reserve, and the System still gets
/// its surface (gfx's 1 MiB, its own 2 MiB ceiling) after they have.
#[test]
fn sd_apps_fill_to_the_reserve_and_stop_while_the_system_still_gets_its_surface() {
    let mut w = W::new();
    let sys = 8 << 20;
    for p in 0..3 {
        // three SD apps at 2 MiB each: the 6 MiB the SD share allows (8 MiB less the 2 MiB reserve)
        let b = begin_sd(&mut w, p, 2 << 20, 2 << 20, sys).unwrap();
        assert_eq!(w.o.shm.create_finish(p, Ok((PS0 + p as u32 * (2 << 20), 0)), &mut w.h), Finish::Created(b.handle));
    }
    assert_eq!(w.o.shm.total(), 6 << 20);
    assert_eq!(begin_sd(&mut w, 3, PAGE, 2 << 20, sys), Err(err::ENOMEM), "an SD app may not eat into the reserve");
    assert_eq!(begin_sd(&mut w, 0, PAGE, 4 << 20, sys), Err(err::ENOMEM));
    // gfx: a System-origin process still gets a full-screen surface, and a second one up to its ceiling
    let g = begin(&mut w, 3, 1_036_800, 8 << 20, sys).unwrap();
    assert_eq!(g.size, 1 << 20);
    assert_eq!(w.o.shm.create_finish(3, Ok((PS0 + (8 << 20), 0)), &mut w.h), Finish::Created(g.handle));
    let g2 = begin(&mut w, 3, 1 << 20, 8 << 20, sys).unwrap();
    assert_eq!(w.o.shm.create_finish(3, Ok((PS0 + (9 << 20), 0)), &mut w.h), Finish::Created(g2.handle));
    assert_eq!(w.o.shm.total(), 8 << 20, "the system total is the limit for everyone");
    assert_eq!(begin(&mut w, 3, PAGE, 8 << 20, sys), Err(err::ENOMEM));
    // the System-origin ceiling cuts a grant that asks for more
    let mut w = W::new();
    assert_eq!(begin(&mut w, 0, 4 << 20, u32::MAX, sys), Err(err::ENOMEM), "past the 2 MiB System ceiling");
    assert!(begin(&mut w, 0, 2 << 20, u32::MAX, sys).is_ok());
}

/// The System ceiling bounds one block, not a process's total: gfx makes every core app's full-screen surface, so with
/// its 4 MiB grant it holds Home's, Settings' and Status' at once (the third failed ENOMEM on the badge at 3b5f24c7),
/// and its grant still stops the fifth.
#[test]
fn the_system_ceiling_is_per_block_so_gfx_holds_a_surface_per_core_app() {
    let mut w = W::new();
    let sys = 8 << 20;
    for i in 0..4u32 {
        let b = begin(&mut w, 0, 1_036_800, 4 << 20, sys).unwrap_or_else(|e| panic!("surface {i}: {e}"));
        assert_eq!(w.o.shm.create_finish(0, Ok((PS0 + i * (1 << 20), 0)), &mut w.h), Finish::Created(b.handle));
    }
    assert_eq!(w.o.shm.usage(0).bytes, 4 << 20);
    assert_eq!(begin(&mut w, 0, PAGE, 4 << 20, sys), Err(err::ENOMEM), "the grant is still the total");
}

/// Processes cannot fill the object table past the System's reserve either: SD creators stop 4 short, the System can
/// still take those 4.
#[test]
fn sd_apps_cannot_fill_the_object_table_past_the_reserve() {
    let mut w = W::new();
    let big = u32::MAX;
    let mut made = 0;
    'fill: for p in 0..N - 1 {
        for _ in 0..PER_PROC_OBJECTS {
            match begin_sd(&mut w, p, PAGE, big, big) {
                Ok(_) => {
                    assert!(matches!(w.o.shm.create_finish(p, Ok((PS0, 0)), &mut w.h), Finish::Created(_)));
                    made += 1;
                }
                Err(e) => {
                    assert_eq!(e, err::ENOSPC);
                    break 'fill;
                }
            }
        }
    }
    assert_eq!(made, OBJECTS - RESERVE_OBJECTS, "SD apps stop at the reserve");
    assert_eq!(begin_sd(&mut w, N - 1, PAGE, big, big), Err(err::ENOSPC));
    // the System takes the reserved objects, never more than the table
    for k in 0..RESERVE_OBJECTS {
        let b = begin(&mut w, N - 1, PAGE, big, big).unwrap_or_else(|e| panic!("reserved object {k}: {e}"));
        assert!(matches!(w.o.shm.create_finish(N - 1, Ok((PS0, 0)), &mut w.h), Finish::Created(_)));
        let _ = b;
    }
    assert_eq!(w.o.shm.live(), OBJECTS);
    assert_eq!(begin(&mut w, N - 1, PAGE, big, big), Err(err::ENOSPC), "or past the table");
}

/// The forwarding glue's matching (#792 L1): a create's answer is matched to the call in flight by process and
/// sequence; a wrong sequence is stale, an ended creator's answer is the lent slot's and frees it.
#[test]
fn a_creates_answer_is_matched_by_sequence_and_an_ended_creators_frees_the_slot() {
    use crate::forward::Calls;
    let mut c: Calls<N> = Calls::new();
    let seq = c.begin(1).unwrap();
    assert_eq!(c.finish(1, seq.wrapping_add(1)), None, "another call's answer is stale");
    assert_eq!(c.finish(1, seq), Some(true));
    let seq = c.begin(2).unwrap();
    c.cancel(2); // the creator ended: the slot is lent until the answer
    assert_eq!(c.finish(2, seq.wrapping_add(1)), None);
    assert_eq!(c.finish(2, seq), Some(false), "an orphan's answer");
    assert!(c.begin(2).is_some(), "the place is free again");
}

/// rev-792c L1: hart 1 never reaches the pool, and an image without the palloc path answers hart 1 ENOSYS.
#[test]
fn hart_1_never_gets_the_pool_and_a_build_without_palloc_refuses_it() {
    // prod: palloc, no pool
    assert_eq!(source(true, false, 1), Source::Palloc);
    assert_eq!(source(true, false, 0), Source::Unsupported);
    // check-c: both
    assert_eq!(source(true, true, 1), Source::Palloc);
    assert_eq!(source(true, true, 0), Source::Pool);
    // check-b: the pool only, on hart 0; hart 1 is refused
    assert_eq!(source(false, true, 0), Source::Pool);
    assert_eq!(source(false, true, 1), Source::Unsupported, "the pool is hart 0's alone");
    // the bench images without SHM, and qemu-virt (hart 0, pool)
    assert_eq!(source(false, false, 1), Source::Unsupported);
    assert_eq!(source(false, false, 0), Source::Unsupported);
    for h in 2..4 {
        assert_eq!(source(true, true, h), Source::Unsupported);
    }
}

/// rev-792c L2: a block that comes back for a create that does not match (gone, or another sequence while a newer create
/// is in flight) is returned, never leaked; a matching answer finishes; a stale non-block reply is only counted.
#[test]
fn an_unmatched_block_answer_is_a_stray_and_a_matched_one_finishes() {
    assert_eq!(answered(true, Some(true), 0), Answered::Finish { live: true });
    assert_eq!(answered(true, Some(false), 0), Answered::Finish { live: false }, "an ended creator's lent slot");
    assert_eq!(answered(true, Some(true), err::ENOMEM), Answered::Finish { live: true });
    // a newer create is in flight (creating) but this answer's sequence is not its: the block must go back
    assert_eq!(answered(true, None, 0), Answered::Stray);
    // no create at all (before a reset): the block goes back
    assert_eq!(answered(false, None, 0), Answered::Stray);
    // an error answer carries no block: nothing to return
    assert_eq!(answered(true, None, err::ENOMEM), Answered::Stale);
    assert_eq!(answered(false, None, err::EINVAL), Answered::Stale);
    // and the two together with a real create: the stale answer's block is returned while the live one finishes
    let mut w = W::new();
    let b = begin(&mut w, 1, 1 << 20, 4 << 20, 8 << 20).unwrap();
    assert!(w.o.shm.creating(1).is_some());
    assert_eq!(answered(w.o.shm.creating(1).is_some(), None, 0), Answered::Stray);
    assert!(w.o.shm.creating(1).is_some(), "the create in flight is untouched");
    assert_eq!(w.o.shm.create_finish(1, Ok((PS0, 0)), &mut w.h), Finish::Created(b.handle));
}

/// #864: the Updater and Apps share place 3. When the occupant ends, its handles and windows are revoked and its memory
/// returns to the pool before the next occupant has any: the place carries nothing over, and the next one starts from an
/// empty handle table.
#[test]
fn the_next_occupant_of_a_shared_place_inherits_no_handle_and_no_memory() {
    let mut w = W::new();
    let before = w.mem.pool.free_bytes();
    let v = w.create(3, 4096, 1 << 20);
    assert!(v >= 0);
    w.map(3, v, prot::READ);
    assert!(w.h.get(3, v as usize).is_some());
    assert!(w.mem.pool.free_bytes() < before);
    // the old occupant ends: everything it held is revoked, then the memory is reaped
    w.o.release_proc(3, &mut w.h);
    w.reap();
    assert!(w.h.get(3, v as usize).is_none(), "the old occupant's handle is revoked");
    assert_eq!(w.h.count(3), 0, "the place's handle table is empty for the next one");
    assert_eq!(w.mem.pool.free_bytes(), before, "its memory is back in the pool, none of it still held for the place");
    assert_eq!(w.o.shm.live(), 0);
    // the next occupant (a new process, so the kernel grants its limit afresh) gets a handle of its own
    w.h.set_limit(3, PER_APP);
    let n = w.create(3, 4096, 1 << 20);
    assert!(n >= 0);
    assert_eq!(w.o.shm.refs(w.obj(3, n).object), 1);
}
