//! Per-process PMP views (#617): a plan checked once when the process is loaded, and the register diff a context
//! switch writes. Pure logic; the kernel's `pmp::switch` only turns a `Diff` into CSR writes and readbacks.
//!
//! #612 measured a full reload (`pmp::load`: `view_ok` over all 16 entries, every register compared against the
//! hardware, a readback of all 16) at 96 us median at the 40 MHz ROM clock. A switch between two app views differs in
//! two addresses, so the switch path checks the view once at load (`View::new`), diffs against the shadow in memory,
//! and reads back only what it wrote.
use crate::palloc::{Grant, Tag, CACHED_BASE, PSRAM_BYTES, UNCACHED_BASE};
use crate::pmp::{
    grants_only_within, needs_write, readback, view_ok, Entry, Plan, PlanError, Region, ENTRIES, WINDOWS,
};

/// A plan that passed `view_ok` at granularity `gran`. Only `new` and `with_grants` build one, so a View is always a
/// safe U view (#646: the fixed window and deny-all entries, nothing earlier touching the window), and one that reaches
/// PSRAM carries the tag of the grants it was built from (#664).
///
/// Neither Copy nor Clone (#670): a PSRAM view exists once. `Palloc::view` builds it (one live view per owner and
/// hart, a replacement consumes the old one) and `pmp::view_dropped` consumes it, so no copy can outlive the drop
/// that acknowledged it.
#[derive(PartialEq, Eq, Debug)]
#[must_use = "a PSRAM view must reach pmp::view_dropped, or its owner's blocks are never reaped"]
pub struct View {
    plan: Plan,
    gran: u32,
    tag: Option<Tag>,
}

/// Both PSRAM aliases (cached and uncached).
const PSRAM_WINDOWS: [(u64, u64); 2] = [
    (CACHED_BASE as u64, (CACHED_BASE + PSRAM_BYTES) as u64),
    (UNCACHED_BASE as u64, (UNCACHED_BASE + PSRAM_BYTES) as u64),
];

/// Does `plan` reach PSRAM only inside `allowed`?
fn psram_only_within(plan: &Plan, gran: u32, allowed: &[Region]) -> bool {
    PSRAM_WINDOWS.iter().all(|&(lo, hi)| grants_only_within(plan.entries(), gran, lo, hi, allowed))
}

impl View {
    /// A view with no PSRAM in it (refused otherwise: PSRAM comes only through `with_grants`).
    pub fn new(plan: Plan, gran: u32) -> Option<View> {
        (view_ok(plan.entries(), gran) && psram_only_within(&plan, gran, &[])).then_some(View { plan, gran, tag: None })
    }
    /// A view whose PSRAM is exactly within `grants`: all for one hart and one owner, tagged with the newest sequence
    /// number, or `floor` if that is newer (a replacement keeps covering what its predecessor held). None for no
    /// grants, mixed harts or owners, or PSRAM in the plan that no grant covers. Crate-private: outside kcore a PSRAM
    /// view comes only from `Palloc::view`, which enforces one live view per owner and hart (#670).
    pub(crate) fn with_grants(plan: Plan, gran: u32, grants: &[Grant], floor: u32) -> Option<View> {
        let first = grants.first()?.tag();
        let same = grants.iter().all(|g| g.tag().hart() == first.hart() && g.tag().owner() == first.owner());
        let mut tag = grants.iter().map(Grant::tag).max_by_key(Tag::seq)?;
        tag.seq = tag.seq.max(floor);
        let mut regions = [Region { base: 0, end: 0, perm: 0 }; 8];
        if !same || grants.len() > regions.len() {
            return None;
        }
        for (r, g) in regions.iter_mut().zip(grants) {
            *r = g.region();
        }
        let ok = view_ok(plan.entries(), gran) && psram_only_within(&plan, gran, &regions[..grants.len()]);
        ok.then_some(View { plan, gran, tag: Some(tag) })
    }
    /// Set the shared-memory windows (entries 4-7, #626) in place, so a PSRAM view stays the one live view of its owner
    /// (no copy, same tag). Atomic: on an error the view is unchanged. A window in PSRAM must be an SHM object's block
    /// (#792: `palloc::u_region_ok`: the cached alias, outside kernel PSRAM, the hole and the uncached alias, never X;
    /// the windows come from the kernel's object table, not from a process), and the result must pass `view_ok` again.
    pub fn set_windows(&mut self, windows: &[Option<Region>; WINDOWS]) -> Result<(), PlanError> {
        self.plan = self.with_windows(windows)?;
        Ok(())
    }
    /// Point the gfx service's framebuffer window (#790, `gfxwin`) at `r`, or take it away (None). Only the two windows
    /// `gfxwin::back_region` can name are accepted (BadRange for any other region), which is the one place PSRAM that
    /// no grant covers (kernel PSRAM, the framebuffer) enters a view; `dispsvc::WindowCell::apply_for` gives it to the gfx process only.
    /// Atomic, and the result must pass `view_ok` again.
    pub fn set_fb_window(&mut self, r: Option<Region>) -> Result<(), PlanError> {
        if r.as_ref().is_some_and(|r| !crate::gfxwin::is_window(r)) {
            return Err(PlanError::BadRange);
        }
        let mut p = self.plan;
        p.set_fb_window(r, self.gran)?;
        if !view_ok(p.entries(), self.gran) {
            return Err(PlanError::CoreLocal);
        }
        self.plan = p;
        Ok(())
    }
    /// Fail-closed removal (rev-626 M2): entries 4-7 OFF whatever the base plan is, for a view that cannot take its
    /// windows back through `set_windows`. The caller ends the process when the base plan owns those entries.
    pub fn clear_windows(&mut self) {
        self.plan = self.plan.cleared_windows();
    }
    /// Does any entry of this view grant U something in `[lo, hi)`?
    pub fn grants_any(&self, lo: u64, hi: u64) -> bool {
        crate::pmp::grants_any(self.plan.entries(), lo, hi)
    }
    /// Would `set_windows(windows)` succeed? Nothing changes.
    pub fn windows_fit(&self, windows: &[Option<Region>; WINDOWS]) -> bool {
        self.with_windows(windows).is_ok()
    }
    fn with_windows(&self, windows: &[Option<Region>; WINDOWS]) -> Result<Plan, PlanError> {
        let in_psram = |w: &&Region| PSRAM_WINDOWS.iter().any(|&(lo, hi)| (w.base as u64) < hi && lo < w.end);
        if windows
            .iter()
            .flatten()
            .filter(in_psram)
            .any(|w| !crate::palloc::u_region_ok(w) || w.perm & crate::pmp::X != 0)
        {
            return Err(PlanError::BadRange);
        }
        let mut p = self.plan;
        p.set_windows(windows, self.gran)?;
        if !view_ok(p.entries(), self.gran) {
            return Err(PlanError::CoreLocal);
        }
        Ok(p)
    }
    /// Where the view's PSRAM came from; None for a view without PSRAM.
    pub fn tag(&self) -> Option<Tag> {
        self.tag
    }
    pub fn entries(&self) -> &[Entry; ENTRIES] {
        self.plan.entries()
    }
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
    /// The granularity the view was checked at: a hart with another granularity must not load it.
    pub fn gran(&self) -> u32 {
        self.gran
    }
}

/// The registers one switch writes: `addr` bit i = pmpaddr i, `cfg[n]` = Some(word) for pmpcfg n.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Diff {
    pub addr: u16,
    pub cfg: [Option<u32>; 4],
}
impl Diff {
    /// Register writes this diff needs.
    pub fn writes(&self) -> u32 {
        self.addr.count_ones() + self.cfg.iter().filter(|c| c.is_some()).count() as u32
    }
}

/// The four pmpcfg words of `entries`.
pub fn cfg_words(entries: &[Entry; ENTRIES]) -> [u32; 4] {
    core::array::from_fn(|n| (0..4).fold(0u32, |w, b| w | (entries[4 * n + b].cfg as u32) << (8 * b)))
}

/// What must be written to turn `shadow` (what the hardware holds) into `want`. A cfg word is written whole when any
/// of its four bytes differs, so entries a smaller view no longer uses are switched OFF in the same write; their
/// addresses are left alone unless they are a TOR base (`needs_write`).
pub fn diff(shadow: &[Entry; ENTRIES], want: &View) -> Diff {
    let w = want.entries();
    let mut d = Diff::default();
    let mut cfg_dirty = 0u8;
    for i in 0..ENTRIES {
        // Most entries match exactly between two app views: one compare, then the next.
        if shadow[i] == w[i] {
            continue;
        }
        if needs_write(&shadow[i], w, i).1 {
            d.addr |= 1 << i;
        }
        if shadow[i].cfg != w[i].cfg {
            cfg_dirty |= 1 << (i / 4);
        }
    }
    if cfg_dirty != 0 {
        let words = cfg_words(w);
        for (n, c) in d.cfg.iter_mut().enumerate() {
            if cfg_dirty & (1 << n) != 0 {
                *c = Some(words[n]);
            }
        }
    }
    d
}

/// Does `shadow` hold `want`, as far as the hardware's matching goes? (Every register `diff` would write matches.)
pub fn holds(shadow: &[Entry; ENTRIES], want: &View) -> bool {
    diff(shadow, want) == Diff::default()
}

/// What the readback of pmpaddr i must show after writing `want`'s address there.
pub fn addr_readback(want: &View, i: usize) -> u32 {
    readback(want.entries()[i], want.gran).addr
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pmp::{plan, Region, DENY_ALL_INDEX, GRAN_P4, R, W, WINDOW_INDEX, X};
    use crate::slots;

    fn app_view(i: usize) -> View {
        let s = slots::slot(i).unwrap();
        let r = |base: usize, perm| Region { base: base as u32, end: (base + s.len) as u64, perm };
        View::new(plan(&[r(s.text, R | X), r(s.data, R | W)], GRAN_P4).unwrap(), GRAN_P4).unwrap()
    }

    fn apply(shadow: &mut [Entry; ENTRIES], d: &Diff, want: &View) {
        for (i, (sh, w)) in shadow.iter_mut().zip(want.entries()).enumerate() {
            if d.addr & (1 << i) != 0 {
                sh.addr = w.addr;
            }
            if d.cfg[i / 4].is_some() {
                sh.cfg = w.cfg;
            }
        }
    }

    #[test]
    fn switching_between_two_app_views_writes_two_addresses_and_no_cfg() {
        let (a, b) = (app_view(0), app_view(1));
        let mut sh = *a.entries();
        let d = diff(&sh, &b);
        assert_eq!(d, Diff { addr: 0b11, cfg: [None; 4] });
        assert_eq!(d.writes(), 2);
        apply(&mut sh, &d, &b);
        assert!(holds(&sh, &b));
        assert!(!holds(&sh, &a));
    }

    #[test]
    fn the_same_view_again_writes_nothing() {
        let a = app_view(0);
        assert_eq!(diff(a.entries(), &a).writes(), 0);
        assert!(holds(a.entries(), &a));
    }

    #[test]
    fn a_smaller_view_switches_the_stale_entries_off() {
        let big = app_view(0);
        let text = slots::slot(0).unwrap().text;
        let small = View::new(
            plan(&[Region { base: text as u32, end: text as u64 + 0x1000, perm: R | X }], GRAN_P4).unwrap(),
            GRAN_P4,
        )
        .unwrap();
        let mut sh = *big.entries();
        let d = diff(&sh, &small);
        // Entry 1 (big's data, R+W) must go OFF: cfg word 0 is rewritten; its stale address does not matter.
        assert_eq!(d.cfg[0], Some(cfg_words(small.entries())[0]));
        apply(&mut sh, &d, &small);
        assert!(holds(&sh, &small));
        assert_eq!(sh[1].cfg, 0);
    }

    #[test]
    fn from_the_rom_state_every_used_register_is_written() {
        let a = app_view(1);
        let d = diff(&[Entry::OFF; ENTRIES], &a);
        assert_eq!(d.addr, 0b11 | 1 << WINDOW_INDEX | 1 << DENY_ALL_INDEX);
        assert!(d.cfg[0].is_some() && d.cfg[3].is_some() && d.cfg[1].is_none() && d.cfg[2].is_none());
    }

    #[test]
    fn a_view_is_only_built_from_a_safe_plan() {
        let a = app_view(0);
        assert_eq!(a.gran(), GRAN_P4);
        // The same plan at a granularity whose NAPOT readback spills over the window is refused (review L-c).
        let just_below = plan(&[Region { base: 0x1FFF_FFF8, end: 0x2000_0000, perm: R }], 4).unwrap();
        assert!(View::new(just_below, 4).is_some());
        assert!(View::new(just_below, 1 << 30).is_none());
    }

    #[test]
    fn psram_only_through_grants_of_one_hart_and_owner() {
        use crate::palloc::{Kind, Palloc, Scrub};
        struct Z;
        impl Scrub for Z {
            fn zero(&mut self, _: usize, _: usize, _: Kind) -> bool {
                true
            }
        }
        let mut a = Palloc::EMPTY;
        a.configure((0x28_0000, 0x4_0000), (0x100_0000, 0x10_0000)).unwrap();
        a.set_quota(0, 1 << 20).unwrap();
        a.set_quota(1, 1 << 20).unwrap();
        let (h0, _) = a.alloc(0, Kind::Data, 0x1000, &mut Z).unwrap();
        let (h1, _) = a.alloc(1, Kind::Data, 0x1000, &mut Z).unwrap();
        let g0 = a.grant(0, h0, 1).unwrap();
        let g0b = a.grant(0, h0, 1).unwrap();
        let g1 = a.grant(1, h1, 1).unwrap();
        let p = |rs: &[Region]| plan(rs, GRAN_P4).unwrap();
        let r0 = g0.region();
        // Before #664 any plan made a View: a PSRAM region without a grant must now be refused.
        assert!(View::new(p(&[r0]), GRAN_P4).is_none(), "PSRAM without a grant");
        let unc = Region { base: (r0.base as usize - CACHED_BASE + UNCACHED_BASE) as u32, end: 0, perm: R };
        let unc = Region { end: unc.base as u64 + 0x1000, ..unc };
        assert!(View::new(p(&[unc]), GRAN_P4).is_none(), "the uncached alias");
        let v = View::with_grants(p(&[r0]), GRAN_P4, &[g0, g0b], 0).unwrap();
        assert_eq!(v.tag(), Some(g0b.tag()), "tagged with the newest grant");
        assert_eq!((v.tag().unwrap().hart(), v.tag().unwrap().owner()), (1, 0));
        assert!(View::with_grants(p(&[r0, g1.region()]), GRAN_P4, &[g0, g1], 0).is_none(), "two owners");
        assert!(View::with_grants(p(&[r0, g1.region()]), GRAN_P4, &[g0], 0).is_none(), "PSRAM no grant covers");
        let wider = Region { end: r0.end + 0x1000, ..r0 };
        assert!(View::with_grants(p(&[wider]), GRAN_P4, &[g0], 0).is_none(), "past the grant");
        let rx = Region { perm: R | X, ..r0 };
        assert!(View::with_grants(p(&[rx]), GRAN_P4, &[g0], 0).is_none(), "more permission than granted");
        assert!(View::with_grants(p(&[]), GRAN_P4, &[], 0).is_none(), "no grants");
        assert!(View::new(p(&[]), GRAN_P4).is_some_and(|v| v.tag().is_none()));
    }

    #[test]
    fn addr_readback_applies_the_granularity() {
        let a = app_view(0);
        for i in 0..ENTRIES {
            assert_eq!(addr_readback(&a, i), readback(a.entries()[i], GRAN_P4).addr);
        }
    }
}
