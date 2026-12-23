//! #742: the kernel's blocks and the books. Any mix of app and kernel allocations, frees, grants and views keeps the
//! accounting identity, the page bitmap, the waste sum and the peaks.
use super::*;

#[derive(Clone, Debug)]
enum KOp {
    App { owner: usize, exec: bool, req: usize },
    Kernel { exec: bool, req: usize, life: u8 },
    Reserve { exec: bool, page: usize, pages_log2: u32 },
    FreeKernel { pick: usize },
    FreeApp { pick: usize },
    Grant { pick: usize },
    View { pick: usize },
}

fn kop() -> impl Strategy<Value = KOp> {
    let req = || prop_oneof![1usize..PAGE, PAGE..9 * PAGE, Just(16 * PAGE), Just(33 * PAGE)];
    prop_oneof![
        4 => (0..OWNERS, any::<bool>(), req()).prop_map(|(owner, exec, req)| KOp::App { owner, exec, req }),
        4 => (any::<bool>(), req(), 0u8..3).prop_map(|(exec, req, life)| KOp::Kernel { exec, req, life }),
        1 => (any::<bool>(), 0usize..60, 0u32..3).prop_map(|(exec, page, pages_log2)| KOp::Reserve { exec, page, pages_log2 }),
        3 => any::<usize>().prop_map(|pick| KOp::FreeKernel { pick }),
        3 => any::<usize>().prop_map(|pick| KOp::FreeApp { pick }),
        3 => any::<usize>().prop_map(|pick| KOp::Grant { pick }),
        2 => any::<usize>().prop_map(|pick| KOp::View { pick }),
    ]
}

fn life(n: u8) -> Life {
    [Life::Process, Life::Service, Life::Boot][n as usize % 3]
}

/// `find`'s rule, restated over the live blocks: a size-aligned run inside the arena, `GUARD` from every block and from
/// every link window.
fn model_largest(ar: &Arenas, blocks: &[Block]) -> usize {
    let mut best = 0;
    for (base, size) in *ar {
        let mut len = PAGE;
        while len <= size {
            let ok = (base..base + size - len + 1).step_by(PAGE).filter(|o| o % len == 0).any(|o| {
                let near = |s: usize, l: usize| o < s + l + GUARD && s < o + len + GUARD;
                blocks.iter().all(|b| !near(b.off, b.len)) && LINKS.iter().all(|&(w, wl)| !near(w, wl))
            });
            if ok {
                best = best.max(len);
            }
            len *= 2;
        }
    }
    best
}

fn run_books(ar: &Arenas, ops: Vec<KOp>) -> Result<(), TestCaseError> {
    let mut a = Palloc::EMPTY;
    a.configure(ar[0], ar[1]).unwrap();
    for o in 0..OWNERS {
        a.set_quota(o, 1 << 20).unwrap();
    }
    let mut mem = Mem { exec: ar[0], ..Mem::new() };
    let mut apps: Vec<(Handle, Block)> = Vec::new();
    let mut kern: Vec<(Handle, Block)> = Vec::new();
    let mut views = Vec::new();
    // Handles a view was built with: only these may come back `InView`.
    let mut viewed: HashSet<u32> = HashSet::new();
    let mut last = a.stats();
    for op in ops {
        let kind = |exec: bool| if exec { Kind::Exec } else { Kind::Data };
        let purpose = |exec: bool, kernel: bool| match (exec, kernel) {
            (true, true) => Purpose::KernelText,
            (false, true) => Purpose::KernelData,
            (true, false) => Purpose::AppText,
            (false, false) => Purpose::AppHeap,
        };
        let quota_before: Vec<usize> = (0..OWNERS).map(|o| a.usage(o)).collect();
        match op {
            KOp::App { owner, exec, req } => {
                if let Ok(hb) = a.alloc_with(owner, kind(exec), req, purpose(exec, false), Life::Process, &mut mem) {
                    apps.push(hb);
                }
            }
            KOp::Kernel { exec, req, life: l } => {
                let before = kern.len();
                match a.alloc_kernel(kind(exec), req, purpose(exec, true), life(l), &mut mem) {
                    Ok(hb) => {
                        prop_assert_eq!(hb.1.owner, KERNEL);
                        kern.push(hb)
                    }
                    Err(e) => prop_assert!(
                        matches!(e, Error::NoSpace | Error::BlockLimit | Error::BadSize)
                            && (e != Error::BlockLimit || before == KERNEL_BLOCKS),
                        "{e:?}"
                    ),
                }
                // Kernel blocks never count against a quota.
                prop_assert_eq!((0..OWNERS).map(|o| a.usage(o)).collect::<Vec<_>>(), quota_before);
            }
            KOp::Reserve { exec, page, pages_log2 } => {
                let (base, _) = ar[kind(exec) as usize];
                let off = base + page * PAGE;
                match a.reserve(kind(exec), off, PAGE << pages_log2, purpose(exec, true), Life::Boot, &mut mem) {
                    Ok(hb) => {
                        prop_assert_eq!(hb.1.off, off);
                        kern.push(hb);
                    }
                    Err(e) => prop_assert!(
                        matches!(
                            e,
                            Error::Misaligned | Error::OutOfArena | Error::Busy | Error::BlockLimit | Error::InView
                        ) && (e != Error::BlockLimit || kern.len() == KERNEL_BLOCKS),
                        "{e:?}"
                    ),
                }
            }
            KOp::FreeKernel { pick } if !kern.is_empty() => {
                let (h, b) = kern.swap_remove(pick % kern.len());
                prop_assert_eq!(a.kernel_block(h), Some(b));
                prop_assert_eq!(a.free_kernel(h, &mut mem), Ok(true));
                prop_assert_eq!(a.free_kernel(h, &mut mem), Err(Error::BadHandle), "stale handle");
            }
            KOp::FreeApp { pick } if !apps.is_empty() => {
                let (h, b) = apps.swap_remove(pick % apps.len());
                // A block a view was built with stays (revoked) until its hart acknowledges: nobody does here.
                let r = a.free(b.owner, h, &NONE, &mut mem);
                if viewed.contains(&h.0) {
                    prop_assert!(matches!(r, Ok(true) | Err(Error::InView)), "{r:?}");
                } else {
                    prop_assert_eq!(r, Ok(true), "a block no view was built with is freed at once");
                }
            }
            KOp::View { pick } if !apps.is_empty() => {
                let (h, b) = apps[pick % apps.len()];
                let g = a.grant(b.owner, h, 0).unwrap();
                let p = crate::pmp::plan(&[g.region()], crate::pmp::GRAN_P4).unwrap();
                match a.view(p, crate::pmp::GRAN_P4, &[g], &mut None, &NONE) {
                    Ok(v) => {
                        views.push(v);
                        viewed.insert(h.0);
                    }
                    Err(e) => prop_assert_eq!(e, Error::ViewLive),
                }
                // Whatever the view carries, no kernel page is in it.
                prop_assert!(!a.touches_kernel(&b));
                prop_assert!(kern.iter().all(|(_, k)| !overlaps(b.off, b.len, k.off, k.len)));
            }
            KOp::Grant { pick } => {
                // A kernel handle is never an app's, whoever asks; an app block's grant and view miss every kernel page.
                if let Some(&(h, _)) = kern.get(pick % kern.len().max(1)) {
                    for o in 0..=OWNERS {
                        prop_assert!(a.grant(o, h, 0).is_err());
                        prop_assert!(a.block(o, h).is_none());
                    }
                }
                if let Some(&(h, b)) = apps.get(pick % apps.len().max(1)) {
                    let g = a.grant(b.owner, h, 0).unwrap();
                    let r = g.region();
                    for (_, k) in &kern {
                        prop_assert!(!overlaps(
                            r.base as usize - CACHED_BASE,
                            (r.end - r.base as u64) as usize,
                            k.off,
                            k.len
                        ));
                    }
                }
            }
            _ => {}
        }
        books_hold(ar, &a, &last)?;
        last = a.stats();
    }
    Ok(())
}

fn books_hold(ar: &Arenas, a: &Palloc, last: &stats::Stats) -> Result<(), TestCaseError> {
    let s = a.stats();
    let live: Vec<Block> = a.blocks().collect();
    prop_assert!(s.balanced(), "{s:?}");
    prop_assert_eq!(s.usable, ar[0].1 + ar[1].1);
    prop_assert_eq!(s.align_waste, live.iter().map(|b| b.len - b.req).sum::<usize>());
    prop_assert_eq!(s.largest_free, model_largest(ar, &live));
    let held = |f: &dyn Fn(&Block) -> bool| live.iter().filter(|b| f(b)).map(|b| b.len).sum::<usize>();
    prop_assert_eq!(s.kernel, held(&|b| b.owner == KERNEL));
    prop_assert_eq!(s.apps, held(&|b| b.owner != KERNEL));
    prop_assert!(live.iter().all(|b| b.req > 0 && b.req <= b.len));
    // The bitmap is exactly the kernel blocks' pages.
    for p in ar.iter().flat_map(|&(b, l)| b / PAGE..(b + l) / PAGE) {
        let want = live.iter().any(|b| b.owner == KERNEL && b.off / PAGE <= p && p < (b.off + b.len) / PAGE);
        prop_assert_eq!(a.kernel.get(p), want, "page {}", p);
    }
    // Peaks never fall, and cover what is held now.
    prop_assert!(s.peak_total >= last.peak_total && s.peak_kernel >= last.peak_kernel);
    prop_assert!(s.peak_total >= s.kernel + s.apps && s.peak_kernel >= s.kernel);
    for o in 0..OWNERS {
        prop_assert!(s.peak_owner[o] >= last.peak_owner[o] && s.peak_owner[o] >= a.usage(o));
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn the_books_hold_on_the_test_arenas(ops in proptest::collection::vec(kop(), 1..70)) {
        run_books(&TEST, ops)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    /// The P4's arenas, with the link windows at both bases: `largest_free` is `find`'s answer there too.
    #[test]
    fn the_books_hold_on_the_p4_arenas(ops in proptest::collection::vec(kop(), 1..40)) {
        run_books(&P4, ops)?;
    }
}

#[test]
fn kernel_blocks_take_their_own_slots_and_refuse_wrong_purposes() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, b) = a.alloc_kernel(Kind::Data, 5000, Purpose::Bench, Life::Boot, &mut mem).unwrap();
    assert_eq!((b.owner, b.len, b.req), (KERNEL, 2 * PAGE, 5000));
    assert!(mem.all(&b, 0));
    assert_eq!(a.usage(KERNEL), 2 * PAGE);
    assert_eq!(a.stats().align_waste, 2 * PAGE - 5000);
    // Wrong purposes: a process asking for a kernel one, the kernel for an app one, code in the data arena.
    assert_eq!(a.alloc_with(0, Kind::Data, PAGE, Purpose::KernelData, Life::Process, &mut mem), Err(Error::BadPurpose));
    assert_eq!(a.alloc_kernel(Kind::Data, PAGE, Purpose::AppHeap, Life::Boot, &mut mem), Err(Error::BadPurpose));
    assert_eq!(a.alloc_kernel(Kind::Data, PAGE, Purpose::KernelText, Life::Boot, &mut mem), Err(Error::BadPurpose));
    // The app calls never make a kernel block, the app release never frees one.
    assert_eq!(a.alloc(KERNEL, Kind::Data, PAGE, &mut mem), Err(Error::BadOwner));
    assert_eq!(a.alloc_at(KERNEL, Kind::Data, DATA.0, PAGE, &mut mem), Err(Error::BadOwner));
    assert_eq!(a.release_owner(KERNEL, &NONE, &mut mem), Err(Error::BadOwner));
    a.revoke(KERNEL);
    assert_eq!(a.free(KERNEL, h, &NONE, &mut mem), Err(Error::BadHandle));
    assert_eq!(a.kernel_block(h), Some(b));
    assert_eq!(a.free_kernel(h, &mut mem), Ok(true));
    assert_eq!(a.usage(KERNEL), 0);
    assert_eq!(a.stats().peak_kernel, 2 * PAGE, "the peak stays after the free");
}

#[test]
fn kernel_blocks_never_starve_app_slots_nor_the_reverse() {
    let mut a = fresh(1 << 24);
    let mut mem = Mem::new();
    for _ in 0..KERNEL_BLOCKS {
        a.alloc_kernel(Kind::Data, PAGE, Purpose::KernelData, Life::Boot, &mut mem).unwrap();
    }
    assert_eq!(a.alloc_kernel(Kind::Data, PAGE, Purpose::KernelData, Life::Boot, &mut mem), Err(Error::BlockLimit));
    // Data: the first-fit exec tail holds 15 page blocks since #789 (net's place), fewer than 4 owners x OWNER_BLOCKS
    for o in 0..4 {
        for _ in 0..OWNER_BLOCKS {
            a.alloc(o, Kind::Data, PAGE, &mut mem).unwrap();
        }
    }
}

#[test]
fn the_kernel_bitmap_stops_a_grant_and_a_view_that_the_guards_missed() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, b) = a.alloc(0, Kind::Data, 4 * PAGE, &mut mem).unwrap();
    let g = a.grant(0, h, 0).unwrap();
    // A bug that put a kernel page under a live app block: the bitmap is the second line.
    a.kernel.set((b.off + PAGE) / PAGE, 1, true);
    assert_eq!(a.grant(0, h, 0), Err(Error::KernelPage));
    let p = crate::pmp::plan(&[g.region()], crate::pmp::GRAN_P4).unwrap();
    assert!(matches!(a.view(p, crate::pmp::GRAN_P4, &[g], &mut None, &NONE), Err(Error::BadView)));
}

#[test]
fn reserve_places_a_kernel_block_exactly_and_refuses_a_taken_place() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let off = DATA.0 + 8 * PAGE;
    let (_, b) = a.reserve(Kind::Data, off, 4 * PAGE, Purpose::DmaBuf, Life::Boot, &mut mem).unwrap();
    assert_eq!((b.off, b.len, b.owner, b.purpose), (off, 4 * PAGE, KERNEL, Purpose::DmaBuf));
    assert_eq!(a.reserve(Kind::Data, off, 4 * PAGE, Purpose::DmaBuf, Life::Boot, &mut mem), Err(Error::Busy));
    assert_eq!(
        a.reserve(Kind::Data, off + PAGE, 4 * PAGE, Purpose::DmaBuf, Life::Boot, &mut mem),
        Err(Error::Misaligned)
    );
    let s = a.stats();
    assert_eq!((s.hw, s.kernel, s.shm, s.apps), (4 * PAGE, 0, 0, 0));
    assert!(s.balanced());
}
