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
    fn free(&mut self, token: u32, len: u32) -> bool {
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
fn a_view_refuses_a_psram_window() {
    let r = Region { base: 0x4800_0000, end: 0x4800_1000, perm: R };
    let mut w = W::new();
    let mut v = w.view(0);
    let mut ws = [None; WINDOWS];
    ws[0] = Some(r);
    assert!(v.set_windows(&ws).is_err(), "PSRAM only comes through Palloc::view");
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
