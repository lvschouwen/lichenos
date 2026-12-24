extern crate std;
use super::*;
use proptest::prelude::*;
use std::collections::{HashMap, HashSet};
use std::vec::Vec;

/// The chip as the allocator sees it: one byte of content per page. A page never written reads `BOOT` (load-ram
/// leaves old data). `fail` makes the next zeroing report a failure without zeroing.
struct Mem {
    pages: HashMap<usize, u8>,
    fail: bool,
    zeroed: Vec<(usize, usize)>,
    exec: (usize, usize),
}
const BOOT: u8 = 0xA5;
impl Mem {
    fn new() -> Mem {
        Mem { pages: HashMap::new(), fail: false, zeroed: Vec::new(), exec: EXEC }
    }
    fn read(&self, off: usize) -> u8 {
        *self.pages.get(&(off / PAGE)).unwrap_or(&BOOT)
    }
    fn write(&mut self, off: usize, len: usize, v: u8) {
        for p in off / PAGE..(off + len) / PAGE {
            self.pages.insert(p, v);
        }
    }
    fn all(&self, b: &Block, v: u8) -> bool {
        (b.off..b.off + b.len).step_by(PAGE).all(|o| self.read(o) == v)
    }
}
impl Scrub for Mem {
    fn zero(&mut self, off: usize, len: usize, kind: Kind) -> bool {
        if std::mem::take(&mut self.fail) {
            return false;
        }
        // The kind passed is the arena's: an exec page is never zeroed as data (that would skip the ICache).
        let exec = off >= self.exec.0 && off + len <= self.exec.0 + self.exec.1;
        assert_eq!(kind == Kind::Exec, exec, "{off:#x}+{len:#x} zeroed as {kind:?}");
        self.zeroed.push((off, len));
        self.write(off, len, 0);
        true
    }
}

/// No hart has acknowledged anything: only never-granted blocks may be freed.
struct NoAcks;
impl Acks for NoAcks {
    fn dropped(&self, _: usize, _: usize) -> u32 {
        0
    }
}
const NONE: NoAcks = NoAcks;

/// A view of `g` alone, built the only way a PSRAM view is built (`Palloc::view`): this is what exposes the block.
fn view_of(a: &mut Palloc, g: Grant) -> crate::view::View {
    let p = crate::pmp::plan(&[g.region()], crate::pmp::GRAN_P4).unwrap();
    a.view(p, crate::pmp::GRAN_P4, &[g], &mut None, &NONE).unwrap()
}

// Clear of the link windows (EXEC_LINK, DATA_LINK, the system window), which first-fit alloc never uses, and of kernel PSRAM.
const EXEC: (usize, usize) = (0x50_0000, 32 * PAGE);
const DATA: (usize, usize) = (0x100_0000, 256 * PAGE);

fn fresh(quota: usize) -> Palloc {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC, DATA).unwrap();
    for o in 0..OWNERS {
        a.set_quota(o, quota).unwrap();
    }
    a
}

/// The (exec, data) arenas a test runs on: the small test pair, or the P4's own (review-659-2b L3).
type Arenas = [(usize, usize); 2];
const TEST: Arenas = [EXEC, DATA];
const P4: Arenas = [EXEC_ARENA, DATA_ARENA];

fn arena_of(ar: &Arenas, k: Kind) -> (usize, usize) {
    ar[k as usize]
}

/// Is there any size-aligned run of `len` bytes in `kind`'s arena that keeps GUARD from every live block and from
/// both link windows (first-fit `alloc` leaves those to `alloc_at`)? The brute-force answer `alloc`'s NoSpace must
/// agree with.
fn fits(ar: &Arenas, blocks: &[Block], kind: Kind, len: usize) -> bool {
    let (base, size) = arena_of(ar, kind);
    let linked = |o: usize| LINKS.iter().any(|&(w, wl)| o < w + wl + GUARD && w < o + len + GUARD);
    (base.next_multiple_of(len)..base + size)
        .step_by(len)
        .take_while(|o| o + len <= base + size)
        .any(|o| !linked(o) && clear(blocks, kind, o, len))
}

/// Does `off .. off + len` keep GUARD from every live block of `kind`?
fn clear(blocks: &[Block], kind: Kind, off: usize, len: usize) -> bool {
    blocks.iter().filter(|b| b.kind == kind).all(|b| off + len + GUARD <= b.off || b.off + b.len + GUARD <= off)
}

fn check_invariants(ar: &Arenas, a: &Palloc, quota: &[usize; OWNERS]) {
    let live: Vec<Block> = a.blocks().collect();
    for (i, b) in live.iter().enumerate() {
        let (base, size) = arena_of(ar, b.kind);
        assert!(b.len.is_power_of_two() && b.len >= PAGE && b.off % b.len == 0, "{b:x?} not NAPOT-shaped");
        assert!(b.off >= base && b.off + b.len <= base + size, "{b:x?} outside its arena");
        assert!(!overlaps(b.off, b.len, HOLE_START, HOLE_END - HOLE_START));
        assert!(!overlaps(b.off, b.len, KERNEL_PSRAM.0, KERNEL_PSRAM.1), "{b:x?} in kernel PSRAM");
        assert!(!overlaps(b.off, b.len, DISPLAY_FB.0, DISPLAY_FB.1), "{b:x?} on the framebuffer");
        let r = u_region(b);
        assert!(u_region_ok(&r), "{r:x?}");
        assert_eq!(r.perm, if b.kind == Kind::Exec { R | X } else { R | W });
        for c in &live[i + 1..] {
            assert!(
                b.off + b.len + GUARD <= c.off || c.off + c.len + GUARD <= b.off,
                "{b:x?} and {c:x?} closer than GUARD"
            );
        }
    }
    for (o, q) in quota.iter().enumerate() {
        let sum: usize = live.iter().filter(|b| b.owner == o).map(|b| b.len).sum();
        assert_eq!(a.usage(o), sum);
        assert!(sum <= *q, "owner {o} holds {sum} over its quota {q}");
        assert!(live.iter().filter(|b| b.owner == o).count() <= OWNER_BLOCKS);
    }
}

#[derive(Clone, Debug)]
enum Op {
    Alloc {
        owner: usize,
        exec: bool,
        pages_log2: u32,
    },
    /// Free issued handle number `pick` (modulo how many exist) as owner `as_owner`, or as its real owner.
    Free {
        pick: usize,
        as_owner: Option<usize>,
    },
    Release {
        owner: usize,
    },
    /// `alloc_at` page `page` of the arena, counted from two pages below its base (so some fall outside).
    AllocAt {
        owner: usize,
        exec: bool,
        pages_log2: u32,
        page: usize,
    },
    FailNextZero,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..OWNERS + 1, any::<bool>(), 0u32..6).prop_map(|(owner, exec, pages_log2)| Op::Alloc { owner, exec, pages_log2 }),
        3 => (any::<usize>(), proptest::option::weighted(0.2, 0..OWNERS)).prop_map(|(pick, as_owner)| Op::Free { pick, as_owner }),
        1 => (0..OWNERS).prop_map(|owner| Op::Release { owner }),
        3 => (0..OWNERS + 1, any::<bool>(), 0u32..4, 0usize..72).prop_map(|(owner, exec, pages_log2, page)| Op::AllocAt { owner, exec, pages_log2, page }),
        1 => Just(Op::FailNextZero),
    ]
}

fn quotas() -> impl Strategy<Value = [usize; OWNERS]> {
    proptest::array::uniform16(prop_oneof![Just(0usize), Just(4 * PAGE), Just(16 * PAGE), Just(1 << 20)])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// Any sequence of allocs, frees (right owner, wrong owner, stale handles), releases and failing zeroings keeps
    /// every rule of the module doc, and every refusal is the right one.
    #[test]
    fn every_sequence_keeps_the_rules(quotas in quotas(), ops in proptest::collection::vec(op(), 1..80)) {
        run_sequence(&TEST, &quotas, ops)?;
    }

    /// The same on the P4's own arenas, where the link windows sit at both arena bases (review-659-2b L3).
    #[test]
    fn every_sequence_keeps_the_rules_on_the_p4_arenas(quotas in quotas(), ops in proptest::collection::vec(op(), 1..80)) {
        run_sequence(&P4, &quotas, ops)?;
    }
}

fn run_sequence(ar: &Arenas, quotas: &[usize; OWNERS], ops: Vec<Op>) -> Result<(), TestCaseError> {
    let mut a = Palloc::EMPTY;
    a.configure(ar[0], ar[1]).unwrap();
    for (o, q) in quotas.iter().enumerate() {
        a.set_quota(o, *q).unwrap();
    }
    let mut mem = Mem { exec: ar[0], ..Mem::new() };
    let mut issued: Vec<(Handle, Block, bool)> = Vec::new(); // (handle, block, still live)
    let mut ever: [HashSet<usize>; 2] = [HashSet::new(), HashSet::new()];
    for op in ops {
        match op {
            Op::Alloc { owner, exec, pages_log2 } => {
                let kind = if exec { Kind::Exec } else { Kind::Data };
                let len = PAGE << pages_log2;
                let before: Vec<Block> = a.blocks().collect();
                let fail = mem.fail;
                match a.alloc(owner, kind, len, &mut mem) {
                    Ok((h, b)) => {
                        prop_assert!(owner < OWNERS && b.owner == owner && b.kind == kind && b.len == len);
                        prop_assert!(mem.all(&b, 0), "{b:x?} granted with old contents");
                        for p in (b.off..b.off + b.len).step_by(PAGE) {
                            ever[kind as usize].insert(p / PAGE);
                        }
                        // The owner writes all of it.
                        mem.write(b.off, b.len, owner as u8 + 1);
                        issued.push((h, b, true));
                    }
                    Err(e) => {
                        prop_assert_eq!(&a.blocks().collect::<Vec<_>>(), &before, "a refused alloc changed the blocks");
                        let want = if owner >= OWNERS {
                            Error::BadOwner
                        } else if a.usage(owner) + len > quotas[owner] {
                            Error::Quota
                        } else if before.iter().filter(|b| b.owner == owner).count() >= OWNER_BLOCKS {
                            Error::BlockLimit
                        } else if before.len() == APP_BLOCKS {
                            Error::NoSlot
                        } else if !fits(ar, &before, kind, len) {
                            Error::NoSpace
                        } else {
                            prop_assert!(fail, "Scrub without a failing zeroing");
                            Error::Scrub
                        };
                        prop_assert_eq!(e, want);
                    }
                }
            }
            Op::Free { pick, as_owner } => {
                if issued.is_empty() {
                    continue;
                }
                let i = pick % issued.len();
                let (h, b, live) = issued[i];
                let who = as_owner.unwrap_or(b.owner);
                let fail = mem.fail;
                match a.free(who, h, &NONE, &mut mem) {
                    Ok(zeroed) => {
                        prop_assert!(live && who == b.owner);
                        prop_assert_eq!(zeroed, !fail);
                        if zeroed {
                            prop_assert!(mem.all(&b, 0), "{b:x?} freed but not zero");
                        }
                        issued[i].2 = false;
                    }
                    Err(e) => {
                        prop_assert_eq!(e, Error::BadHandle);
                        prop_assert!(!live || who != b.owner, "a live block's own owner was refused");
                    }
                }
            }
            Op::Release { owner } => {
                prop_assert_eq!(
                    a.release_owner(owner, &NONE, &mut mem).map(|_| ()),
                    Ok(()),
                    "never granted: no view to wait for"
                );
                prop_assert!(a.blocks().all(|b| b.owner != owner));
                for e in issued.iter_mut().filter(|e| e.1.owner == owner) {
                    e.2 = false;
                }
            }
            Op::AllocAt { owner, exec, pages_log2, page } => {
                let kind = if exec { Kind::Exec } else { Kind::Data };
                let (len, (base, size)) = (PAGE << pages_log2, arena_of(ar, kind));
                let off = (base + page * PAGE).saturating_sub(2 * PAGE);
                let before: Vec<Block> = a.blocks().collect();
                let fail = mem.fail;
                match a.alloc_at(owner, kind, off, len, &mut mem) {
                    Ok((h, b)) => {
                        prop_assert_eq!(
                            b,
                            Block {
                                off,
                                len,
                                kind,
                                owner,
                                req: len,
                                purpose: Purpose::of_kind(kind),
                                life: Life::Process
                            },
                            "placed exactly where asked"
                        );
                        prop_assert!(mem.all(&b, 0), "{b:x?} granted with old contents");
                        for p in (b.off..b.off + b.len).step_by(PAGE) {
                            ever[kind as usize].insert(p / PAGE);
                        }
                        mem.write(b.off, b.len, owner as u8 + 1);
                        issued.push((h, b, true));
                    }
                    Err(e) => {
                        prop_assert_eq!(
                            &a.blocks().collect::<Vec<_>>(),
                            &before,
                            "a refused alloc_at changed the blocks"
                        );
                        // The same precedence as `alloc`, then the place: alignment, arena, neighbours (nothing is
                        // ever revoked here: no grants, so every free and release goes through).
                        let want = if owner >= OWNERS {
                            Error::BadOwner
                        } else if a.usage(owner) + len > quotas[owner] {
                            Error::Quota
                        } else if before.iter().filter(|b| b.owner == owner).count() >= OWNER_BLOCKS {
                            Error::BlockLimit
                        } else if before.len() == APP_BLOCKS {
                            Error::NoSlot
                        } else if !off.is_multiple_of(len) {
                            Error::Misaligned
                        } else if off < base || off + len > base + size {
                            Error::OutOfArena
                        } else if !clear(&before, kind, off, len) {
                            Error::Busy
                        } else {
                            prop_assert!(fail, "Scrub without a failing zeroing");
                            Error::Scrub
                        };
                        prop_assert_eq!(e, want);
                    }
                }
            }
            Op::FailNextZero => mem.fail = true,
        }
        check_invariants(ar, &a, quotas);
        // A page that was ever executable was never writable, and the reverse. (Holds by construction while the
        // arenas are disjoint; kept as the end-to-end statement of the X/W split.)
        prop_assert!(ever[0].is_disjoint(&ever[1]));
    }
    Ok(())
}

proptest! {

    /// U regions from any block are cached-alias only; any region touching the uncached alias or the hole is refused.
    #[test]
    fn u_regions_never_reach_the_uncached_alias(off in 0usize..PSRAM_BYTES, len_log2 in 7u32..22, perm in 1u8..8) {
        let base = (off & !((1usize << len_log2) - 1)) as u64;
        let len = 1u64 << len_log2;
        let unc = Region { base: (UNCACHED_BASE as u64 + base) as u32, end: UNCACHED_BASE as u64 + base + len, perm };
        prop_assert!(!u_region_ok(&unc));
        let cached = Region { base: (CACHED_BASE as u64 + base) as u32, end: CACHED_BASE as u64 + base + len, perm };
        let in_hole = base < HOLE_END as u64 && (HOLE_START as u64) < base + len;
        let in_kernel = base < (KERNEL_PSRAM.0 + KERNEL_PSRAM.1) as u64 && (KERNEL_PSRAM.0 as u64) < base + len;
        let past = base + len > PSRAM_BYTES as u64;
        prop_assert_eq!(u_region_ok(&cached), !in_hole && !in_kernel && !past && perm & (W | X) != (W | X));
    }
}

#[test]
fn configure_refuses_bad_arenas() {
    let mut a = Palloc::EMPTY;
    assert_eq!(a.alloc(0, Kind::Data, PAGE, &mut Mem::new()), Err(Error::NotReady));
    for (e, d) in [
        ((HOLE_START - PAGE, 2 * PAGE), DATA),                  // exec runs into the hole
        (EXEC, (HOLE_END - PAGE, PAGE)),                        // data inside the hole
        (EXEC, (EXEC.0 + EXEC.1, PAGE)),                        // touching: no guard between
        (EXEC, (EXEC.0 - GUARD, GUARD)),                        // touching from below
        ((EXEC.0 + 1, PAGE), DATA),                             // unaligned
        (EXEC, (PSRAM_BYTES - PAGE, 2 * PAGE)),                 // past the chip
        (EXEC, (0x30_0000, 0)),                                 // empty
        ((usize::MAX & !(PAGE - 1), PAGE), DATA),               // wraps
        ((KERNEL_PSRAM.1 - PAGE, 2 * PAGE), DATA),              // exec reaches down into kernel PSRAM (#748)
        ((KERNEL_PSRAM.0, PAGE), DATA),                         // exec on the K0 guard page (#748)
        (EXEC, (DISPLAY_FB.0, PAGE)),                           // data on the framebuffer
        (EXEC, (KERNEL_PSRAM.0 + KERNEL_PSRAM.1 - PAGE, PAGE)), // data in kernel PSRAM's top page
    ] {
        assert_eq!(a.configure(e, d), Err(Error::BadArena), "{e:x?} {d:x?}");
    }
    assert_eq!(a.configure(EXEC, (EXEC.0 + EXEC.1 + GUARD, PAGE)), Ok(()));
}

#[test]
fn zeroing_is_lazy_and_only_what_is_granted() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (_, b) = a.alloc(0, Kind::Data, 4 * PAGE, &mut mem).unwrap();
    assert_eq!(mem.zeroed, [(b.off, b.len)]);
    // Never-granted pages keep their boot contents (nothing zeroed the chip).
    assert_eq!(mem.read(b.off + b.len + GUARD), BOOT);
}

/// #940: after the boot scrub (`mark_scrubbed`) the first grants zero nothing; a freed block is zeroed as before, and
/// the next grant of its pages finds them clean from that. Refused once a block exists.
#[test]
fn a_scrubbed_chip_grants_without_zeroing_until_a_block_comes_back() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    a.mark_scrubbed().unwrap();
    let (h, b) = a.alloc(0, Kind::Data, 4 * PAGE, &mut mem).unwrap();
    let (_, x) = a.alloc(0, Kind::Exec, 2 * PAGE, &mut mem).unwrap();
    assert!(mem.zeroed.is_empty(), "the scrub zeroed them: {:?}", mem.zeroed);
    assert_eq!(a.mark_scrubbed(), Err(Error::BadArena), "blocks exist: not the scrub's pages any more");
    mem.write(b.off, b.len, 0x77);
    assert_eq!(a.free(0, h, &NONE, &mut mem), Ok(true));
    assert_eq!(mem.zeroed, [(b.off, b.len)], "a free still zeroes");
    let (_, c) = a.alloc(1, Kind::Data, 4 * PAGE, &mut mem).unwrap();
    assert!(mem.all(&c, 0));
    assert_eq!(mem.zeroed.len(), 1, "clean since the free: no second zeroing");
    let _ = x;
    // #939 (review-917b L8): nothing in use any more, but pages were used since `configure`: still refused
    let mut a = fresh(1 << 20);
    let (h, _) = a.alloc(0, Kind::Data, 4 * PAGE, &mut mem).unwrap();
    assert_eq!(a.free(0, h, &NONE, &mut mem), Ok(true));
    assert_eq!(a.mark_scrubbed(), Err(Error::BadArena), "a block was granted and freed since configure");
    // without the scrub the same first grant zeroes (`zeroing_is_lazy_and_only_what_is_granted`)
    let mut a = Palloc::EMPTY;
    assert_eq!(a.mark_scrubbed(), Err(Error::BadArena), "not configured");
}

#[test]
fn a_freed_block_reads_zero_and_comes_back_zero_to_the_next_owner() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, b) = a.alloc(1, Kind::Data, 2 * PAGE, &mut mem).unwrap();
    mem.write(b.off, b.len, 0x77);
    assert_eq!(a.free(2, h, &NONE, &mut mem), Err(Error::BadHandle), "another owner frees it");
    assert_eq!(a.free(1, h, &NONE, &mut mem), Ok(true));
    assert!(mem.all(&b, 0));
    assert_eq!(a.free(1, h, &NONE, &mut mem), Err(Error::BadHandle), "stale handle");
    let (_, c) = a.alloc(2, Kind::Data, 2 * PAGE, &mut mem).unwrap();
    assert_eq!(c.off, b.off, "first fit hands the same pages to the next owner");
    assert!(mem.all(&c, 0));
}

#[test]
fn a_failed_zeroing_on_free_is_caught_up_before_the_next_grant() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, b) = a.alloc(1, Kind::Data, PAGE, &mut mem).unwrap();
    mem.write(b.off, b.len, 0x77);
    mem.fail = true;
    assert_eq!(a.free(1, h, &NONE, &mut mem), Ok(false));
    assert_eq!(mem.read(b.off), 0x77);
    let (_, c) = a.alloc(2, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(c.off, b.off);
    assert!(mem.all(&c, 0));
}

#[test]
fn guards_keep_blocks_apart_and_quota_and_release_work() {
    let mut a = fresh(3 * PAGE);
    let mut mem = Mem::new();
    let (_, b0) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    let (_, b1) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(b1.off, b0.off + PAGE + GUARD);
    assert_eq!(a.alloc(0, Kind::Data, 2 * PAGE, &mut mem), Err(Error::Quota));
    assert_eq!(a.release_owner(0, &NONE, &mut mem), Ok(true));
    assert_eq!(a.usage(0), 0);
    assert!(a.alloc(0, Kind::Data, 2 * PAGE, &mut mem).is_ok());
    assert_eq!(a.alloc(OWNERS, Kind::Data, PAGE, &mut mem), Err(Error::BadOwner));
    assert_eq!(a.alloc(1, Kind::Data, 3 * PAGE, &mut mem), Err(Error::BadSize));
    assert_eq!(a.alloc(1, Kind::Data, PAGE / 2, &mut mem), Err(Error::BadSize));
}

#[test]
fn exec_blocks_come_from_the_exec_arena_with_rx() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (_, e) = a.alloc(0, Kind::Exec, PAGE, &mut mem).unwrap();
    assert!(e.off >= EXEC.0 && e.off < EXEC.0 + EXEC.1);
    assert_eq!(u_region(&e).perm, R | X);
    assert_eq!(u_region(&e).base as usize, CACHED_BASE + e.off);
}

#[test]
fn the_constants_match_the_p4_map() {
    assert_eq!(UNCACHED_BASE, CACHED_BASE + 0x4000_0000);
    assert_eq!(HOLE_START % PAGE, 0);
    assert_eq!(HOLE_END % PAGE, 0);
    assert!(!u_region_ok(&Region { base: CACHED_BASE as u32, end: (CACHED_BASE + PAGE) as u64, perm: R | W | X }));
}

/// #748: the static-first map of #741 "Revised map (A)", value by value, and its order: K0 guard, FB0, guard, FB1,
/// the kernel spare, (kcold), the exec arena with EXEC_LINK, the hole, the data arena with DATA_LINK, the 8 MB band.
#[test]
fn the_static_first_map_is_the_741_map() {
    assert_eq!(KERNEL_PSRAM, (0, 0x28_0000));
    assert_eq!(DISPLAY_FB, (0x1_0000, 0x10_0000));
    assert_eq!(DISPLAY_FB1, (0x12_0000, 0x10_0000));
    assert_eq!(KERNEL_SPARE, (0x22_0000, 0x2_0000));
    assert_eq!(EXEC_ARENA, (0x28_0000, 0x2C_0000));
    assert_eq!(EXEC_LINK, (0x30_0000, 0x20_0000));
    assert_eq!((HOLE_START, HOLE_END), (0x54_0000, 0x5C_0000));
    assert_eq!(DATA_ARENA, (0x5C_0000, 0x164_0000));
    assert_eq!(DATA_LINK, (0x60_0000, 0x1F_0000));
    // `mem`'s pool total (kernel diag: the two arenas) drops by the 2.5 MB static region minus the old 1.25 MB, and by
    // the 4 MB the PSRAM ECC keeps for its check bytes (#917).
    assert_eq!(EXEC_ARENA.1 + DATA_ARENA.1, 30_408_704 - (4 << 20));
    assert_eq!(PSRAM_BYTES, 28 << 20, "7/8 of the 32 MB chip with ECC");
    let end = |r: (usize, usize)| r.0 + r.1;
    // In address order: the framebuffers each a whole MMU page clear of what is below them (K0 guard, FB0); the spare
    // may abut FB1 (both kernel-only, the map's 0x22_0000); the arenas abut kernel PSRAM and the hole by design
    // (`configure` refuses both, the guards are inside the arenas).
    assert!(DISPLAY_FB.0 >= FB_PAGE, "the K0 guard page below FB0");
    assert!(end(DISPLAY_FB) + FB_PAGE <= DISPLAY_FB1.0, "a guard page between FB0 and FB1");
    assert_eq!(KCOLD, (0x24_0000, 0x4_0000));
    assert!(end(DISPLAY_FB1) <= KERNEL_SPARE.0 && end(KERNEL_SPARE) <= KCOLD.0, "the spare is below kcold (#743)");
    assert!(end(KCOLD) <= EXEC_ARENA.0, "kcold is below the exec arena");
    assert!(end(KERNEL_SPARE) <= end(KERNEL_PSRAM) && end(KERNEL_PSRAM) == EXEC_ARENA.0);
    assert!(EXEC_ARENA.0 + GUARD <= EXEC_LINK.0 && end(EXEC_LINK) + GUARD <= end(EXEC_ARENA));
    assert!(end(EXEC_ARENA) == HOLE_START && HOLE_END == DATA_ARENA.0);
    assert!(DATA_ARENA.0 + GUARD <= DATA_LINK.0 && end(DATA_LINK) + GUARD <= 0x80_0000);
    assert_eq!(end(DATA_ARENA), PSRAM_BYTES);
    for w in [EXEC_LINK, DATA_LINK] {
        assert_eq!(w.0 % 0x10_0000, 0, "{w:x?}: a window starts 1 MB-aligned");
        assert!((LINK_PLACES - 1) * LINK_STRIDE + LINK_REGION <= w.1, "{w:x?} holds its places");
    }
    // Nothing the kernel keeps is in an arena.
    for k in [KERNEL_PSRAM, DISPLAY_FB, DISPLAY_FB1, KERNEL_SPARE, KCOLD] {
        for a in [EXEC_ARENA, DATA_ARENA] {
            assert!(!overlaps(k.0, k.1, a.0, a.1), "{k:x?} in {a:x?}");
        }
    }
}

#[test]
fn the_p4_arenas_configure_and_first_fit_keeps_off_the_link_windows() {
    let mut a = Palloc::EMPTY;
    assert_eq!(a.configure(EXEC_ARENA, DATA_ARENA), Ok(()));
    a.set_quota(0, 1 << 20).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    // #782 (rev-782a H1): the system windows sit at both arena bases and the app windows follow, so a small block lands
    // above the app window and its guard...
    let (_, e) = a.alloc(0, Kind::Exec, PAGE, &mut mem).unwrap();
    assert_eq!(e.off, EXEC_LINK.0 + EXEC_LINK.1 + GUARD, "the exec arena's first page past both windows");
    let (_, d) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(d.off, DATA_LINK.0 + DATA_LINK.1 + GUARD, "the data arena's first page past both windows");
    assert!(u_region_ok(&u_region(&e)) && u_region_ok(&u_region(&d)));
    // ...and one that does not fit below DATA_LINK skips it and its guard: the first 8 MB slot's base.
    let (_, big) = a.alloc(0, Kind::Data, 0x4_0000, &mut mem).unwrap();
    assert_eq!(big.off, 0x80_0000, "past DATA_LINK and its guard");
    let (_, z) = a.alloc_at(0, Kind::Exec, EXEC_LINK.0, PAGE, &mut mem).unwrap();
    assert_eq!(z.off, EXEC_LINK.0, "a window page is a valid exec page, for alloc_at");
}

proptest! {
    /// Review-659-2b M2: on the P4 arenas, first-fit `alloc` never returns a block in or within GUARD of a link
    /// window, whatever the sizes and frees before it.
    #[test]
    fn alloc_never_takes_a_link_window(ops in proptest::collection::vec((0..OWNERS, any::<bool>(), 0u32..10, any::<bool>()), 1..60)) {
        let mut a = Palloc::EMPTY;
        a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
        for o in 0..OWNERS {
            a.set_quota(o, 64 << 20).unwrap();
        }
        let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
        let mut held = Vec::new();
        for (owner, exec, log2, free) in ops {
            if free && !held.is_empty() {
                let (o, h) = held.swap_remove(owner % held.len());
                prop_assert_eq!(a.free(o, h, &NONE, &mut mem).map(|_| ()), Ok(()));
                continue;
            }
            let kind = if exec { Kind::Exec } else { Kind::Data };
            if let Ok((h, b)) = a.alloc(owner, kind, PAGE << log2, &mut mem) {
                for (w, wl) in LINKS {
                    prop_assert!(b.off + b.len + GUARD <= w || w + wl + GUARD <= b.off, "{b:x?} near window {w:#x}+{wl:#x}");
                }
                held.push((owner, h));
            }
        }
    }
}

#[test]
fn an_owner_holds_at_most_owner_blocks() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    for _ in 0..OWNER_BLOCKS {
        a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    }
    assert_eq!(a.alloc(0, Kind::Exec, PAGE, &mut mem), Err(Error::BlockLimit));
    assert!(a.alloc(1, Kind::Data, PAGE, &mut mem).is_ok(), "the limit is per owner");
}

#[test]
fn block_lookup_refuses_stale_and_foreign_handles() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, b) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(a.block(0, h), Some(b));
    assert_eq!(a.block(1, h), None);
    a.free(0, h, &NONE, &mut mem).unwrap();
    assert_eq!(a.block(0, h), None);
    let (h2, _) = a.alloc(1, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(a.block(0, h2), None);
    assert_eq!(a.block(0, Handle(BLOCKS as u32)), None);
}

#[test]
fn a_slot_whose_generation_runs_out_is_retired() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    a.slots[0].gen_no = GEN_MAX - 1;
    let (h, _) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(h.0 & 0xFF, 0);
    a.free(0, h, &NONE, &mut mem).unwrap();
    let (h2, _) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    assert_ne!(h2.0 & 0xFF, 0, "slot 0 is retired, not reused");
    assert_eq!(a.block(0, h), None);
}

#[test]
fn an_owner_being_reaped_gets_no_new_block() {
    struct All(u32);
    impl Acks for All {
        fn dropped(&self, _: usize, _: usize) -> u32 {
            self.0
        }
    }
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, _) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    let g = a.grant(0, h, 1).unwrap();
    let seq = view_of(&mut a, g).tag().unwrap().seq();
    assert_eq!(a.release_owner(0, &NONE, &mut mem), Err(Error::InView));
    assert_eq!(a.alloc(0, Kind::Data, PAGE, &mut mem).map(|_| ()), Err(Error::Revoked), "the old life is not reaped");
    assert!(a.alloc(1, Kind::Data, PAGE, &mut mem).is_ok(), "other owners are not held up");
    assert_eq!(a.release_owner(0, &All(seq), &mut mem), Ok(true));
    assert!(a.alloc(0, Kind::Data, PAGE, &mut mem).is_ok(), "reaped: the owner id starts a new life");
}

#[test]
fn grants_stop_when_the_sequence_runs_out() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, _) = a.alloc(0, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(a.grant(0, h, HARTS).map(|_| ()), Err(Error::BadHart));
    a.seq = u32::MAX - 1;
    assert_eq!(a.grant(0, h, 0).map(|g| g.tag().seq()), Ok(u32::MAX));
    assert_eq!(a.grant(0, h, 0).map(|_| ()), Err(Error::SeqExhausted));
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "configure with a granted block still live")]
fn configure_refuses_to_forget_a_granted_block() {
    let mut a = fresh(1 << 20);
    let (h, _) = a.alloc(0, Kind::Data, PAGE, &mut Mem::new()).unwrap();
    let g = a.grant(0, h, 0).unwrap();
    let _v = view_of(&mut a, g);
    let _ = a.configure(EXEC, DATA);
}

/// #659: an image's block at its link address, exactly there, zeroed, R+X at its cached alias.
#[test]
fn alloc_at_places_the_block_exactly_and_zeroes_it() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let off = EXEC.0 + 4 * PAGE;
    let (h, b) = a.alloc_at(3, Kind::Exec, off, 4 * PAGE, &mut mem).unwrap();
    assert_eq!(
        b,
        Block {
            off,
            len: 4 * PAGE,
            kind: Kind::Exec,
            owner: 3,
            req: 4 * PAGE,
            purpose: Purpose::AppText,
            life: Life::Process
        }
    );
    assert!(mem.all(&b, 0));
    assert_eq!(a.block(3, h), Some(b));
    assert_eq!(
        u_region(&b),
        Region { base: (CACHED_BASE + off) as u32, end: (CACHED_BASE + off + b.len) as u64, perm: R | X }
    );
    assert_eq!(a.usage(3), b.len);
    // `alloc` keeps away from it: the first fit is past the block and its guard.
    let (_, c) = a.alloc(4, Kind::Exec, PAGE, &mut mem).unwrap();
    assert!(c.off + c.len + GUARD <= off || off + b.len + GUARD <= c.off, "{c:x?}");
}

#[test]
fn an_address_just_below_the_owners_data_block_is_where_its_stack_runs_over() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (off, text) = (DATA.0 + 64 * PAGE, EXEC.0 + 16 * PAGE);
    a.alloc_at(3, Kind::Data, off, 16 * PAGE, &mut mem).unwrap();
    a.alloc_at(3, Kind::Exec, text, 16 * PAGE, &mut mem).unwrap();
    let base = CACHED_BASE + off;
    for (at, want) in [
        (base - 1, true),
        (base - 4096, true),
        (base - STACK_STEP, true),
        (base - STACK_STEP - 1, false),
        (base, false),
        (base + 16 * PAGE, false), // above it: the end of a heap, not of a stack
        (0, false),
        (usize::MAX - 1, false),
        (usize::MAX, false),
        (CACHED_BASE + text - 4, false), // below its code
    ] {
        assert_eq!(a.below_data(3, at), want, "{at:#x}");
        assert!(!a.below_data(4, at), "another process's block");
    }
}

#[test]
fn alloc_at_refuses_a_bad_place() {
    let mut a = Palloc::EMPTY;
    let mut mem = Mem::new();
    assert_eq!(a.alloc_at(0, Kind::Exec, EXEC.0, PAGE, &mut mem), Err(Error::NotReady));
    let mut a = fresh(1 << 20);
    let cases = [
        (OWNERS, Kind::Exec, EXEC.0, PAGE, Error::BadOwner),
        (0, Kind::Exec, EXEC.0, 3 * PAGE, Error::BadSize),
        (0, Kind::Exec, EXEC.0, EXEC.1 * 2, Error::BadSize),
        (0, Kind::Exec, EXEC.0 + PAGE, 2 * PAGE, Error::Misaligned),
        (0, Kind::Exec, EXEC.0 + 1, PAGE, Error::Misaligned),
        (0, Kind::Exec, EXEC.0 - PAGE, PAGE, Error::OutOfArena),
        (0, Kind::Exec, EXEC.0 + EXEC.1, PAGE, Error::OutOfArena),
        (0, Kind::Exec, DATA.0, PAGE, Error::OutOfArena), // code never in the data arena: the X/W split
        (0, Kind::Data, EXEC.0, PAGE, Error::OutOfArena),
        (0, Kind::Exec, usize::MAX & !(PAGE - 1), PAGE, Error::OutOfArena), // no wrap
    ];
    for (owner, kind, off, len, want) in cases {
        assert_eq!(
            a.alloc_at(owner, kind, off, len, &mut mem).map(|_| ()),
            Err(want),
            "{owner} {kind:?} {off:#x}+{len:#x}"
        );
    }
    assert_eq!(a.blocks().count(), 0, "nothing was allocated");
    assert!(mem.zeroed.is_empty(), "nothing was zeroed");
}

/// One live instance per image: the place is taken while its block lives, and a neighbour closer than GUARD too.
#[test]
fn alloc_at_refuses_a_taken_place_and_its_guard() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let off = DATA.0 + 8 * PAGE;
    let (h, b) = a.alloc_at(1, Kind::Data, off, 2 * PAGE, &mut mem).unwrap();
    assert_eq!(a.alloc_at(2, Kind::Data, off, 2 * PAGE, &mut mem).map(|_| ()), Err(Error::Busy), "a second instance");
    assert_eq!(
        a.alloc_at(2, Kind::Data, off + 2 * PAGE, PAGE, &mut mem).map(|_| ()),
        Err(Error::Busy),
        "in the guard above"
    );
    assert_eq!(
        a.alloc_at(2, Kind::Data, off - PAGE, PAGE, &mut mem).map(|_| ()),
        Err(Error::Busy),
        "in the guard below"
    );
    assert_eq!(
        a.alloc_at(2, Kind::Data, off - 4 * PAGE, 4 * PAGE, &mut mem).map(|_| ()),
        Err(Error::Busy),
        "touching from below"
    );
    assert!(a.alloc_at(2, Kind::Data, off + 2 * PAGE + GUARD, PAGE, &mut mem).is_ok(), "one GUARD away is fine");
    assert!(a.alloc_at(3, Kind::Data, off - GUARD - PAGE, PAGE, &mut mem).is_ok(), "one GUARD below is fine");
    a.free(1, h, &NONE, &mut mem).unwrap();
    let (_, again) = a.alloc_at(4, Kind::Data, off, 2 * PAGE, &mut mem).unwrap();
    assert_eq!(again.off, b.off, "freed: the image can start again");
    assert!(mem.all(&again, 0));
}

/// The fence holds for a fixed place: an ended instance's block stays until its views are acknowledged, and the next
/// instance gets InView (retry after the reap), never the old pages early.
#[test]
fn alloc_at_waits_for_the_reap_of_the_previous_instance() {
    struct All(u32);
    impl Acks for All {
        fn dropped(&self, _: usize, _: usize) -> u32 {
            self.0
        }
    }
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let off = EXEC.0 + 16 * PAGE;
    let (h, b) = a.alloc_at(5, Kind::Exec, off, 4 * PAGE, &mut mem).unwrap();
    mem.write(b.off, b.len, 0x77);
    let g = a.grant(5, h, 1).unwrap();
    let seq = view_of(&mut a, g).tag().unwrap().seq();
    assert_eq!(a.release_owner(5, &NONE, &mut mem), Err(Error::InView));
    assert_eq!(a.alloc_at(6, Kind::Exec, off, 4 * PAGE, &mut mem).map(|_| ()), Err(Error::InView), "not reaped yet");
    assert_eq!(a.alloc_at(5, Kind::Exec, off, 4 * PAGE, &mut mem).map(|_| ()), Err(Error::Revoked), "owner's old life");
    assert_eq!(mem.read(b.off), 0x77, "nothing touched the old pages");
    assert_eq!(a.release_owner(5, &All(seq), &mut mem), Ok(true));
    let (_, c) = a.alloc_at(6, Kind::Exec, off, 4 * PAGE, &mut mem).unwrap();
    assert_eq!(c.off, off);
    assert!(mem.all(&c, 0));
}

/// A live block near the place outranks a revoked one: the instance is running, not ending.
#[test]
fn alloc_at_reports_busy_when_a_running_block_is_near() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let off = DATA.0 + 32 * PAGE;
    let (h, _) = a.alloc_at(1, Kind::Data, off, PAGE, &mut mem).unwrap();
    let g = a.grant(1, h, 0).unwrap();
    let _v = view_of(&mut a, g);
    assert_eq!(a.release_owner(1, &NONE, &mut mem), Err(Error::InView));
    a.alloc_at(2, Kind::Data, off + PAGE + GUARD, PAGE, &mut mem).unwrap();
    assert_eq!(a.alloc_at(3, Kind::Data, off + PAGE, PAGE, &mut mem).map(|_| ()), Err(Error::Busy));
}

/// OWNERS 16 (#659): the last owner goes the whole way, from a fixed place through a view, its drop and ack, to the
/// reap, so every per-owner table (quota, usage, live views, exposure, the fence's drops) is wide enough.
#[test]
fn the_last_owner_is_placed_viewed_acknowledged_and_reaped() {
    struct Pub([u32; OWNERS]);
    impl Acks for Pub {
        fn dropped(&self, hart: usize, owner: usize) -> u32 {
            if hart == 1 {
                self.0[owner]
            } else {
                0
            }
        }
    }
    let o = OWNERS - 1;
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let (h, b) = a.alloc_at(o, Kind::Data, DATA.0 + 16 * PAGE, 4 * PAGE, &mut mem).unwrap();
    let g = a.grant(o, h, 1).unwrap();
    assert_eq!(g.tag().owner(), o);
    let mut acks = Pub([0; OWNERS]);
    let p = crate::pmp::plan(&[g.region()], crate::pmp::GRAN_P4).unwrap();
    let v = a.view(p, crate::pmp::GRAN_P4, &[g], &mut None, &acks).unwrap();
    assert_eq!(a.release_owner(o, &acks, &mut mem), Err(Error::InView));
    let mut d = Drops::EMPTY;
    d.dropped(&v.tag().unwrap());
    d.take().publish(|ow, s| acks.0[ow] = s);
    assert_eq!(acks.0[o], g.tag().seq(), "the drop of owner {o} was published");
    assert_eq!(a.release_owner(o, &acks, &mut mem), Ok(true));
    assert_eq!(a.usage(o), 0);
    assert!(mem.all(&b, 0));
}

mod fence_model;
mod kernel;

/// #684: no U region can name kernel PSRAM, so none can name the framebuffer, in either alias; the P4 arenas still
/// configure (the exec arena ends exactly where kernel PSRAM starts).
#[test]
fn kernel_psram_and_the_framebuffer_are_never_a_u_region() {
    for (off, len) in [KERNEL_PSRAM, DISPLAY_FB, (DISPLAY_FB.0, PAGE), (KERNEL_PSRAM.0 + KERNEL_PSRAM.1 - PAGE, PAGE)] {
        for perm in [R, R | W, R | X] {
            let c = Region { base: (CACHED_BASE + off) as u32, end: (CACHED_BASE + off + len) as u64, perm };
            assert!(!u_region_ok(&c), "{c:x?}");
            let u = Region { base: (UNCACHED_BASE + off) as u32, end: (UNCACHED_BASE + off + len) as u64, perm };
            assert!(!u_region_ok(&u), "{u:x?}");
        }
    }
    // A NAPOT region straddling kernel PSRAM's top into the exec arena's base (#748: the kernel sits below it).
    let top = KERNEL_PSRAM.0 + KERNEL_PSRAM.1;
    let s = Region { base: (CACHED_BASE + top - PAGE) as u32, end: (CACHED_BASE + top + PAGE) as u64, perm: R };
    assert!(!u_region_ok(&s));
    let above = Region { base: (CACHED_BASE + top) as u32, end: (CACHED_BASE + top + PAGE) as u64, perm: R | X };
    assert!(u_region_ok(&above), "the exec arena's bottom page stays grantable");
    for (off, len) in [DISPLAY_FB1, KERNEL_SPARE, (0, PAGE)] {
        let c = Region { base: (CACHED_BASE + off) as u32, end: (CACHED_BASE + off + len) as u64, perm: R };
        assert!(!u_region_ok(&c), "FB1, the spare and the K0 guard are kernel PSRAM: {c:x?}");
    }
    let mut a = Palloc::EMPTY;
    assert_eq!(a.configure(EXEC_ARENA, DATA_ARENA), Ok(()));
}
#[test]
fn the_p4_books_name_the_reserved_range_and_the_hole() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    let s = a.stats();
    assert_eq!((s.detected, s.hole, s.reserved), (PSRAM_BYTES, HOLE_END - HOLE_START, KERNEL_PSRAM.1));
    assert_eq!(s.usable, EXEC_ARENA.1 + DATA_ARENA.1);
    assert_eq!((s.free, s.guard_bytes, s.align_waste), (s.usable, 0, 0));
    assert!(s.balanced());
}

#[test]
fn alloc_with_refuses_the_kernel_as_an_owner() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    let r = a.alloc_with(KERNEL, Kind::Data, PAGE, Purpose::AppHeap, Life::Process, &mut mem);
    assert_eq!(r, Err(Error::BadOwner));
    let r = a.alloc_with(KERNEL, Kind::Data, PAGE, Purpose::KernelData, Life::Boot, &mut mem);
    assert_eq!(r, Err(Error::BadOwner));
    assert_eq!(a.blocks().count(), 0);
}

#[test]
fn an_owners_peak_restarts_when_its_blocks_are_released() {
    let mut a = fresh(1 << 20);
    let mut mem = Mem::new();
    a.alloc(2, Kind::Data, 4 * PAGE, &mut mem).unwrap();
    assert_eq!(a.stats().peak_owner[2], 4 * PAGE);
    assert_eq!(a.release_owner(2, &NONE, &mut mem), Ok(true));
    assert_eq!(a.stats().peak_owner[2], 0);
    assert_eq!(a.stats().peak_total, 4 * PAGE, "the overall peak stays");
}

/// #632 (bench fb55d3a3): the compositor bench's two client surfaces on the real P4 map. As `Shm` the kernel is
/// refused (an app purpose: `BadPurpose`, which the bench showed as "no PSRAM block"); as `Bench` both fit in the
/// data arena, clear of kernel PSRAM and both framebuffers.
#[test]
fn the_compositor_bench_surfaces_fit_the_p4_map_as_kernel_bench_blocks() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    let (a_px, b_px) = (400 * 400 * 2, 380 * 300 * 2);
    assert_eq!(
        a.alloc_kernel(Kind::Data, a_px, Purpose::Shm, Life::Service, &mut mem).map(|(_, b)| b.off),
        Err(Error::BadPurpose)
    );
    for len in [a_px, b_px] {
        let (_, b) = a.alloc_kernel(Kind::Data, len, Purpose::Bench, Life::Service, &mut mem).unwrap();
        assert!(b.len >= len);
        assert!(b.off >= DATA_ARENA.0 && b.off + b.len <= DATA_ARENA.0 + DATA_ARENA.1, "{b:x?}");
        for k in [KERNEL_PSRAM, DISPLAY_FB, DISPLAY_FB1] {
            assert!(!overlaps(b.off, b.len, k.0, k.1), "{b:x?} on {k:x?}");
        }
    }
}

/// rev-782a H1: the system window is reserved like the app windows: after many first-fit blocks of every size and kind,
/// each system place can still be placed at its link address, and no first-fit block is in or near the window.
#[test]
fn the_system_window_is_reserved_from_first_fit() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    for o in 0..OWNERS {
        a.set_quota(o, 64 << 20).unwrap();
    }
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    for i in 0..400 {
        let kind = if i % 3 == 0 { Kind::Exec } else { Kind::Data };
        if let Ok((_, b)) = a.alloc(i % (OWNERS - SYS_PLACES), kind, PAGE << (i % 5), &mut mem) {
            for (w, wl) in [SYS_EXEC, SYS_DATA, SYS_TAIL] {
                assert!(b.off + b.len + GUARD <= w || w + wl + GUARD <= b.off, "{b:x?} near the system window");
            }
        }
    }
    for i in 0..SYS_PLACES {
        let owner = OWNERS - 1 - i; // an owner holds a few blocks at most: one per place
        let [(_, t, tl), (_, d, dl)] = crate::elf::system_blocks(i).unwrap();
        assert!(a.alloc_at(owner, Kind::Exec, t, tl, &mut mem).is_ok(), "system text {i}");
        assert!(a.alloc_at(owner, Kind::Data, d, dl, &mut mem).is_ok(), "system data {i}");
    }
}

/// #789, #960: the six system places hold every rule the const assert checks, here again with plain loops, and a broken table
/// is refused by the same function: a region closer than GUARD to another, a non-NAPOT size, a misaligned start, a text
/// region outside the system ranges, a data region as small as the stack reserve, S5 touching the app windows' last block.
#[test]
fn the_system_place_table_holds_its_rules_and_a_broken_one_does_not() {
    assert_eq!(SYS_PLACES, 6);
    assert!(table_ok(&SYS_TABLE));
    let all: Vec<(usize, usize)> = SYS_TABLE.iter().flat_map(|p| [p.text, p.data]).collect();
    for (i, &(o, l)) in all.iter().enumerate() {
        assert!(l.is_power_of_two() && o % l == 0, "{i}: {o:#x}+{l:#x}");
        for &(o2, l2) in &all[i + 1..] {
            assert!(o + l + GUARD <= o2 || o2 + l2 + GUARD <= o, "{o:#x}+{l:#x} near {o2:#x}+{l2:#x}");
        }
    }
    // every text region but S0's keeps GUARD from kernel PSRAM; S0's abuts it (the named exception)
    for (i, p) in SYS_TABLE.iter().enumerate() {
        let abuts = p.text.0 == KERNEL_PSRAM.0 + KERNEL_PSRAM.1;
        assert_eq!(abuts, i == 0, "{i}");
    }
    let mut t = SYS_TABLE;
    t[1].text.0 = SYS_TABLE[0].text.0 + SYS_TABLE[0].text.1; // touching S0
    assert!(!table_ok(&t));
    let mut t = SYS_TABLE;
    t[2].data.1 = 0x6000; // not a power of two
    assert!(!table_ok(&t));
    let mut t = SYS_TABLE;
    t[3].text.0 += 0x1000; // misaligned
    assert!(!table_ok(&t));
    let mut t = SYS_TABLE;
    t[4].text = (0x40_0000, 0x4000); // an app window
    assert!(!table_ok(&t));
    let mut t = SYS_TABLE;
    t[5].data.1 = 0x1000; // not bigger than the stack reserve
    assert!(!table_ok(&t));
    let mut t = SYS_TABLE;
    t[5].text = (0x50_0000, 0x2_0000); // S5 with no guard below it (the 1 MB group block ends here)
    assert!(!table_ok(&t));
    let mut t = SYS_TABLE;
    t[1].text = (0x28_0000, 0x1_0000); // a second region at the kernel's edge
    assert!(!table_ok(&t));
}

/// #789: what first-fit exec has left. The exec arena is kernel PSRAM's top to the #620 hole; the app and system
/// windows are kept clear, so the tail between the last app group block (0x50_0000) and S5 (0x52_0000) is all there is:
/// 0x50_1000 .. 0x51_F000 (GUARD clear of both), 120 KiB. Every first-fit exec block lands there; the largest is 32 KiB
/// (a 64 KiB block cannot sit between the guards), and one-page blocks number 15 (one every two pages).
#[test]
fn the_first_fit_exec_tail_after_the_system_places() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    a.set_quota(0, 64 << 20).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    assert_eq!(a.alloc(0, Kind::Exec, 64 << 10, &mut mem).map(|_| ()), Err(Error::NoSpace), "no 64 KiB block fits");
    let (h, b) = a.alloc(0, Kind::Exec, 32 << 10, &mut mem).unwrap();
    assert!(b.off >= 0x50_1000 && b.off + b.len <= 0x51_F000, "{b:x?}");
    a.free(0, h, &NONE, &mut mem).unwrap();
    let mut n = 0;
    let mut held = Vec::new();
    for o in 0..OWNERS {
        a.set_quota(o, 64 << 20).unwrap();
        while held.len() < 64 {
            match a.alloc(o, Kind::Exec, PAGE, &mut mem) {
                Ok((h, b)) => {
                    assert!(b.off >= 0x50_1000 && b.off + b.len <= 0x51_F000, "{b:x?}");
                    held.push((o, h));
                    n += 1;
                }
                Err(_) => break,
            }
        }
    }
    assert_eq!(n, 15, "one-page exec blocks in the tail");
}

/// #789: a system process's view is one NAPOT entry per region: the two blocks of every place, at their own size
/// classes, plan to exactly two dynamic entries (no TOR pair, no widening of a small region to a neighbour).
#[test]
fn every_system_place_is_one_napot_entry_per_region() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    for i in 0..SYS_PLACES {
        a.set_quota(i, 1 << 20).unwrap();
        let [(_, t, tl), (_, d, dl)] = crate::elf::system_blocks(i).unwrap();
        let (ht, bt) = a.alloc_at(i, Kind::Exec, t, tl, &mut mem).unwrap();
        let (hd, bd) = a.alloc_at(i, Kind::Data, d, dl, &mut mem).unwrap();
        assert_eq!((bt.off, bt.len, bd.off, bd.len), (t, tl, d, dl), "{i}");
        let (gt, gd) = (a.grant(i, ht, 0).unwrap(), a.grant(i, hd, 0).unwrap());
        let plan = crate::pmp::plan(&[gt.region(), gd.region()], crate::pmp::GRAN_P4).unwrap();
        assert_eq!(plan.used(), 2, "place {i}: text {tl:#x}, data {dl:#x}");
    }
}

// The property the kernel relies on (#632a), checked at build time for the real layout and both flip states: the gfx
// process's back-buffer window is either refused or exactly the other buffer, never the front one.
const fn never_front(bufs: [(usize, usize); 2], front: usize) -> bool {
    match crate::pmp::back_range(bufs, front, crate::pmp::GRAN_P4) {
        Err(_) => true,
        Ok((off, len)) => {
            let s = bufs[front];
            !(off < s.0 + s.1 && s.0 < off + len)
        }
    }
}
const _: () = assert!(never_front([DISPLAY_FB, DISPLAY_FB1], 0) && never_front([DISPLAY_FB, DISPLAY_FB1], 1));

/// Finding for #632b: the framebuffers sit at 64 KB pages inside kernel PSRAM, not at 1 MiB multiples, so no
/// one-entry NAPOT window can name either of them. The planner refuses (fail closed) until the layout moves (or the
/// window becomes a TOR pair, two of the four window entries). When this test starts failing, the layout changed:
/// re-check the window against the new one.
#[test]
fn the_current_framebuffer_layout_has_no_napot_back_window() {
    use crate::pmp::{back_range, BackError, GRAN_P4};
    for front in 0..2 {
        assert_eq!(back_range([DISPLAY_FB, DISPLAY_FB1], front, GRAN_P4), Err(BackError::NotNapot));
    }
}

// ---- #792: SHM object blocks are kernel blocks ----

/// An SHM object's block: aligned to its own size, zeroed, charged to nobody's quota, outside the windows, and an
/// owner's end never frees it under a recipient.
#[test]
fn shm_object_blocks_are_aligned_zeroed_kernel_blocks_that_an_owners_end_leaves_alone() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    a.set_quota(3, 1 << 20).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    // a 720 x 720 RGB565 surface rounds to 1 MiB, aligned to 1 MiB, in the data arena, clear of every fixed range
    let (h, b) = a.alloc_kernel(Kind::Data, 1_036_800, Purpose::ShmObject, Life::Service, &mut mem).unwrap();
    assert_eq!((b.len, b.req, b.owner, b.purpose), (1 << 20, 1_036_800, KERNEL, Purpose::ShmObject));
    assert_eq!(b.off % (1 << 20), 0, "one NAPOT window");
    assert!(b.off >= DATA_ARENA.0 && b.off + b.len <= DATA_ARENA.0 + DATA_ARENA.1);
    for k in [KERNEL_PSRAM, DISPLAY_FB, DISPLAY_FB1, SYS_DATA, DATA_LINK] {
        assert!(!overlaps(b.off, b.len, k.0, k.1), "{b:x?} on {k:x?}");
    }
    assert!(mem.all(&b, 0), "zeroed");
    assert_eq!(a.usage(3), 0, "no process's quota is charged");
    // a process ended: its blocks go, the SHM block stays and is still freeable exactly once by its handle
    let (_, own) = a.alloc(3, Kind::Data, PAGE, &mut mem).unwrap();
    assert_eq!(a.release_owner(3, &NONE, &mut mem), Ok(true));
    assert_eq!(a.kernel_block(h), Some(b), "an owner's end leaves it");
    assert!(a.blocks().all(|x| x.off != own.off));
    assert_eq!(a.free_kernel(h, &mut mem), Ok(true));
    assert_eq!(a.free_kernel(h, &mut mem), Err(Error::BadHandle), "a second free is refused");
    assert_eq!(a.kernel_block(h), None);
    // an app owner may not hold one
    assert_eq!(a.alloc(3, Kind::Data, PAGE, &mut mem).map(|_| ()), Ok(()));
    assert_eq!(
        a.alloc_scrubbed(3, Kind::Data, PAGE, Purpose::ShmObject, Life::Process, (0, usize::MAX), &mut mem).map(|_| ()),
        Err(Error::BadPurpose)
    );
}

/// The kernel's slots bound the objects and exhaustion is an error, not a panic or a partial state; a freed block is
/// zero for the next object.
#[test]
fn shm_object_blocks_run_out_cleanly_and_come_back_zero() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    let mut held = Vec::new();
    loop {
        match a.alloc_kernel(Kind::Data, 1 << 20, Purpose::ShmObject, Life::Service, &mut mem) {
            Ok((h, b)) => {
                mem.write(b.off, b.len, 0xA5);
                held.push((h, b));
            }
            Err(e) => {
                assert!(matches!(e, Error::NoSpace | Error::BlockLimit | Error::NoSlot), "{e:?}");
                break;
            }
        }
    }
    assert!(!held.is_empty());
    let before = a.stats();
    assert!(a.alloc_kernel(Kind::Data, 1 << 20, Purpose::ShmObject, Life::Service, &mut mem).is_err());
    assert_eq!(a.stats().kernel + a.stats().shm, before.kernel + before.shm, "a refusal changes nothing");
    let (h0, b0) = held[0];
    assert_eq!(a.free_kernel(h0, &mut mem), Ok(true));
    let (_, b1) = a.alloc_kernel(Kind::Data, 1 << 20, Purpose::ShmObject, Life::Service, &mut mem).unwrap();
    assert_eq!(b1.off, b0.off, "the freed place is the first fit again");
    assert!(mem.all(&b1, 0), "zero before the next object sees it");
}

/// A free notice for SHM frees only an SHM object's live block of the right generation; everything else is BadHandle
/// and changes nothing (#792).
#[test]
fn free_shm_accepts_only_a_live_shm_object_block() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    a.set_quota(1, 1 << 20).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    let (shm, sb) = a.alloc_kernel(Kind::Data, 1 << 20, Purpose::ShmObject, Life::Service, &mut mem).unwrap();
    let (bench, _) = a.alloc_kernel(Kind::Data, PAGE, Purpose::Bench, Life::Service, &mut mem).unwrap();
    let (app, _) = a.alloc(1, Kind::Data, PAGE, &mut mem).unwrap();
    // another live kernel block: the service staging block (#782) is KernelData
    let (staging, _) = a.alloc_kernel(Kind::Data, 4 * PAGE, Purpose::KernelData, Life::Service, &mut mem).unwrap();
    let before = a.stats();
    for wrong in [staging, bench, app, Handle(shm.0 ^ 0x100), Handle(0xFFFF_FFFF), Handle(0)] {
        assert_eq!(a.free_shm(wrong, &mut mem), Err(Error::BadHandle), "{wrong:?}");
    }
    assert_eq!(a.stats(), before, "a refused notice changes nothing");
    assert_eq!(a.kernel_block(shm), Some(sb));
    assert_eq!(a.free_shm(shm, &mut mem), Ok(true));
    assert_eq!(a.free_shm(shm, &mut mem), Err(Error::BadHandle), "a second notice for the same block");
    // the slot's next block has a new generation: the old token never frees it
    let (again, _) = a.alloc_kernel(Kind::Data, 1 << 20, Purpose::ShmObject, Life::Service, &mut mem).unwrap();
    assert_ne!(again, shm);
    assert_eq!(a.free_shm(shm, &mut mem), Err(Error::BadHandle));
    assert!(a.kernel_block(again).is_some());
}

/// #874: the range the audio process names for the kernel to read is inside a data block of its own, whole.
#[test]
fn a_process_owns_only_its_own_data_and_only_until_the_reap() {
    let (mut a, mut mem) = (fresh(1 << 20), Mem::new());
    let (_, b) = a.alloc(3, Kind::Data, 2 * PAGE, &mut mem).unwrap();
    let (_, x) = a.alloc(3, Kind::Exec, PAGE, &mut mem).unwrap();
    let (_, other) = a.alloc(4, Kind::Data, PAGE, &mut mem).unwrap();
    let (_, k) = a.alloc_kernel(Kind::Data, PAGE, Purpose::ShmObject, Life::Service, &mut mem).unwrap();
    let (_, shared) = a.alloc_with(3, Kind::Data, PAGE, Purpose::Shm, Life::Process, &mut mem).unwrap();
    let at = |b: &Block| CACHED_BASE + b.off;
    let (lo, hi) = (at(&b), at(&b) + b.len);
    assert!(a.owns_data(3, lo, b.len) && a.owns_data(3, lo + 4, 964) && a.owns_data(3, hi - 964, 964));
    for (addr, len) in [(lo, b.len + 1), (hi - 963, 964), (lo - 1, 2), (hi, 1), (lo, 0), (lo, usize::MAX)] {
        assert!(!a.owns_data(3, addr, len), "{addr:#x}+{len:#x}");
    }
    for (what, b) in [("code", &x), ("another's", &other), ("a shared object", &k), ("shared", &shared)] {
        assert!(!a.owns_data(3, at(b), 4), "{what}");
    }
    assert!(!a.owns_data(KERNEL, at(&k), 4), "the kernel is no process");
    // an address that is an offset, the uncached alias, null
    for addr in [b.off, 0, lo.wrapping_add(0x4000_0000)] {
        assert!(!a.owns_data(3, addr, 4), "{addr:#x}");
    }
    a.release_owner(3, &NONE, &mut mem).unwrap();
    assert!(!a.owns_data(3, lo, 4));
}

/// #630: the system services' staging block (kernel/src/prod/svc.rs: a 256 KiB ELF file part and a 128 KiB flat image part,
/// rounded to 512 KiB) is a kernel Data block like any: it must come from the P4's data arena, aligned to itself, zeroed,
/// clear of every fixed range, with room left for the gfx surfaces' 1 MiB blocks after it.
#[test]
fn the_service_staging_block_fits_the_p4_data_arena_beside_the_surfaces() {
    let mut a = Palloc::EMPTY;
    a.configure(EXEC_ARENA, DATA_ARENA).unwrap();
    let mut mem = Mem { exec: EXEC_ARENA, ..Mem::new() };
    let want = (384 + 128) * 1024;
    let (_, b) = a.alloc_kernel(Kind::Data, want, Purpose::KernelData, Life::Service, &mut mem).unwrap();
    assert_eq!((b.len, b.owner), (512 * 1024, KERNEL));
    assert_eq!(b.off % b.len, 0, "one NAPOT block");
    assert!(b.off >= DATA_ARENA.0 && b.off + b.len <= DATA_ARENA.0 + DATA_ARENA.1);
    for k in [KERNEL_PSRAM, DISPLAY_FB, DISPLAY_FB1, SYS_DATA, DATA_LINK] {
        assert!(!overlaps(b.off, b.len, k.0, k.1), "{b:x?} on {k:x?}");
    }
    assert!(mem.all(&b, 0), "zeroed");
    // the gfx service's four 1 MiB surfaces (and a second staging block, as a restart's) still fit beside it
    for _ in 0..4 {
        a.alloc_kernel(Kind::Data, 1 << 20, Purpose::ShmObject, Life::Service, &mut mem).unwrap();
    }
    a.alloc_kernel(Kind::Data, want, Purpose::KernelData, Life::Service, &mut mem).unwrap();
}
