//! PMP planner (#612 checkpoint 2): regions in, 16 PMP entries out, plus discovery and reload diffing. Pure logic.
//!
//! Layout: the dynamic window is entries `0..DYN_BUDGET` (the app's regions, lowest index wins), entries in between
//! stay OFF for static kernel use, and entry 15 is the static deny-all (NAPOT over 4 GiB, no permissions). Entries are
//! never locked: they bind U-mode only and M keeps full access (a locked PMP M-store hangs, #608 run 6).
//!
//! Rejected with an error, never planned partially: W+X (W^X), W without R (reserved encoding), empty or unaligned
//! regions, overlaps (so "a byte is granted iff it lies in a region" is unambiguous) and plans over the budget.

pub const R: u8 = 1;
pub const W: u8 = 2;
pub const X: u8 = 4;
pub const PERM_MASK: u8 = R | W | X;
pub const TOR: u8 = 0x08;
pub const NAPOT: u8 = 0x18;
pub const MODE_MASK: u8 = 0x18;
pub const LOCK: u8 = 0x80;

pub const ENTRIES: usize = 16;
/// At most this many entries per app (the issue's budget); the window is `0..DYN_BUDGET`.
pub const DYN_BUDGET: usize = 8;
pub const DENY_ALL_INDEX: usize = ENTRIES - 1;
/// The CPU-subsystem window (CLINT, CLIC, other core's CLIC, user CLIC, holes). A PMP-DENIED U load there hangs the
/// P4 with no trap (#646, bench 5223aad5), while a PMP-allowed one is refused cleanly by the hardware privilege
/// check and a PMP-denied store or fetch is clean. So every U view carries this fixed R-only entry: U loads reach the
/// hardware check, stores and fetches are denied by the PMP. Index 14: after the dynamic window, before deny-all.
pub const WINDOW_INDEX: usize = ENTRIES - 2;
pub const WINDOW_BASE: u64 = 0x2000_0000;
pub const WINDOW_END: u64 = 0x3000_0000;
/// The P4's PMP granularity (pmpaddr0 reads back 0x3fffffe0 in ROM state, #612 bench).
pub const GRAN_P4: u32 = 128;
const SPACE: u64 = 1 << 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Entry {
    pub cfg: u8,
    /// pmpaddr: the byte address >> 2.
    pub addr: u32,
}
impl Entry {
    pub const OFF: Entry = Entry { cfg: 0, addr: 0 };
    pub const DENY_ALL: Entry = Entry { cfg: NAPOT, addr: 0x1FFF_FFFF };
    /// NAPOT over 0x2000_0000..0x3000_0000 (256 MiB), R only.
    pub const WINDOW: Entry = Entry { cfg: NAPOT | R, addr: 0x09FF_FFFF };
    fn mode(self) -> u8 {
        self.cfg & MODE_MASK
    }
}

/// Does every entry of `entries` (as the hardware holds it at `gran`) that gives U a permission on some byte of
/// `[lo, hi)` lie inside one of `allowed`, with no permission `allowed` does not give there? (#664: a view reaches
/// PSRAM only through the grants it was built from.)
pub fn grants_only_within(entries: &[Entry; ENTRIES], gran: u32, lo: u64, hi: u64, allowed: &[Region]) -> bool {
    let rb: [Entry; ENTRIES] = core::array::from_fn(|i| readback(entries[i], gran));
    (0..ENTRIES).all(|i| {
        let perm = rb[i].cfg & PERM_MASK;
        match entry_range(&rb, i) {
            Some((a, b)) if perm != 0 && a < hi && lo < b => {
                allowed.iter().any(|r| r.base as u64 <= a && b <= r.end && perm & !r.perm == 0)
            }
            _ => true,
        }
    })
}

/// One U-visible region: bytes `base..end` (end exclusive, up to 4 GiB) with R/W/X bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region {
    pub base: u32,
    pub end: u64,
    pub perm: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlanError {
    /// Empty region, or ends past 4 GiB.
    BadRange,
    /// Base or end not a multiple of the granularity.
    Unaligned,
    /// No permission bits, or bits outside R/W/X.
    BadPerm,
    /// W and X together.
    WriteExec,
    /// W without R: reserved in the PMP encoding.
    WriteOnly,
    Overlap,
    /// More regions than the budget, or the plan needs more than `DYN_BUDGET` entries.
    Budget,
    /// A region touches the CPU-subsystem window, which only the fixed entry may cover (#646).
    CoreLocal,
    /// A TOR top the pmpaddr cannot hold (the top 128 B of the address space).
    TopOfSpace,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Plan {
    entries: [Entry; ENTRIES],
    /// Entries used in the dynamic window.
    used: usize,
    /// Windows 2 and 3 (entries 6 and 7) are the framebuffer pair of `set_fb_window` (#790), not shm windows.
    pair: bool,
}
impl Plan {
    /// Only `plan()` builds a Plan, so every Plan has passed the region checks and carries the fixed entries.
    pub fn entries(&self) -> &[Entry; ENTRIES] {
        &self.entries
    }
    pub fn used(&self) -> usize {
        self.used
    }
    /// The #646 hang reproducer: the same plan without the window entry. Probe builds only.
    #[cfg(feature = "probe-646")]
    pub fn without_window(mut self) -> Plan {
        self.entries[WINDOW_INDEX] = Entry::OFF;
        self
    }
}

/// The first of the entries a shared-memory window takes (#626). Entries 0-1 hold text and data, 2-3 stack and heap
/// (#750); the four windows are pinned to 4-7, so a revoked window is one cfg byte going OFF in pmpcfg1 and a free
/// slot is always the same entry.
pub const WINDOW_FIRST: usize = 4;
pub const WINDOWS: usize = 4;
const _: () = assert!(WINDOW_FIRST + WINDOWS <= DYN_BUDGET);

impl Plan {
    /// The plan with entries `WINDOW_FIRST..` OFF.
    pub fn cleared_windows(mut self) -> Plan {
        (WINDOW_FIRST..WINDOW_FIRST + WINDOWS).for_each(|i| self.entries[i] = Entry::OFF);
        self.pair = false;
        self
    }
    /// Put `windows` in entries `WINDOW_FIRST..`: each is one NAPOT entry (R or R+W, never X) or OFF. Atomic: on an
    /// error the plan is unchanged. Refused when the base plan reaches into those entries (`used() > WINDOW_FIRST`),
    /// when a window is not NAPOT-shaped at `gran`, or overlaps a base entry or another window (so "a byte is granted
    /// iff it lies in a region" stays unambiguous). Entries OFF in a base plan stay the planner's.
    pub fn set_windows(&mut self, windows: &[Option<Region>; WINDOWS], gran: u32) -> Result<(), PlanError> {
        if self.used > WINDOW_FIRST {
            // those entries are the base plan's: leave them, unless a window wants one
            return if windows.iter().all(Option::is_none) { Ok(()) } else { Err(PlanError::Budget) };
        }
        let mut next = self.entries;
        let mut seen = [(0u64, 0u64); WINDOWS];
        for (k, w) in windows.iter().enumerate() {
            if self.pair && k >= WINDOWS - FB_PAIR {
                // the framebuffer pair holds these entries; an shm window cannot
                if w.is_some() {
                    return Err(PlanError::Budget);
                }
                continue;
            }
            next[WINDOW_FIRST + k] = Entry::OFF;
            let Some(r) = w else { continue };
            check_region(r, gran)?;
            if r.perm & X != 0 {
                return Err(PlanError::BadPerm);
            }
            let e = napot_entry(r, gran).ok_or(PlanError::Unaligned)?;
            let range = (r.base as u64, r.end);
            let base_hit =
                (0..self.used).any(|i| entry_range(&self.entries, i).is_some_and(|(a, b)| a < range.1 && range.0 < b));
            let pair_hit = self.pair_range().is_some_and(|(a, b)| a < range.1 && range.0 < b);
            if base_hit || pair_hit || seen[..k].iter().any(|&(a, b)| a < range.1 && range.0 < b) {
                return Err(PlanError::Overlap);
            }
            seen[k] = range;
            next[WINDOW_FIRST + k] = e;
        }
        self.entries = next;
        Ok(())
    }
}

/// Why `back_range` refused (#632a): every refusal leaves the gfx process with no framebuffer window at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BackError {
    /// `front` is not 0 or 1.
    BadFront,
    /// The back buffer is not one NAPOT block at `gran`: a power of two, at least the granule, aligned to its size.
    NotNapot,
    /// The two buffers share a byte, so the window would reach the one on the glass.
    Overlap,
    /// A buffer's end does not fit the address type (offset plus length wraps): refused, never wrapped.
    BadRange,
}

/// The one physical range the gfx system process may write: the back buffer of `bufs` (physical `(offset, bytes)`)
/// while `front` is scanned out or queued to be. NAPOT only, so it is one entry of the process's view (ADR-001 Q5),
/// and it never contains a byte of the front buffer. The kernel calls it again after every flip lands and re-points
/// the window; between a queued flip and its landing it must not hand out either buffer (`Flip` says which).
pub const fn back_range(bufs: [(usize, usize); 2], front: usize, gran: u32) -> Result<(usize, usize), BackError> {
    if front > 1 {
        return Err(BackError::BadFront);
    }
    let (back, shown) = (bufs[1 - front], bufs[front]);
    let (off, len) = back;
    if len == 0 || !len.is_power_of_two() || len < gran as usize || off % len != 0 {
        return Err(BackError::NotNapot);
    }
    let (Some(shown_end), Some(end)) = (shown.0.checked_add(shown.1), off.checked_add(len)) else {
        return Err(BackError::BadRange);
    };
    if off < shown_end && shown.0 < end {
        return Err(BackError::Overlap);
    }
    Ok(back)
}

/// `back_range` as the gfx view's R+W region on the cached alias at `cached_base`.
pub fn back_window(bufs: [(usize, usize); 2], front: usize, cached_base: u32, gran: u32) -> Result<Region, BackError> {
    let (off, len) = back_range(bufs, front, gran)?;
    let base = cached_base as u64 + off as u64;
    Ok(Region { base: base as u32, end: base + len as u64, perm: R | W })
}

/// Windows the framebuffer pair takes: the last two, entries `FB_ENTRY` (the base address, OFF) and `FB_ENTRY + 1` (TOR).
/// Last, so shm's first-free choice (windows 0 and 1) never meets it: a third map is refused by the planner.
pub const FB_PAIR: usize = 2;
pub const FB_ENTRY: usize = WINDOW_FIRST + WINDOWS - FB_PAIR;

impl Plan {
    fn pair_range(&self) -> Option<(u64, u64)> {
        if self.pair {
            entry_range(&self.entries, FB_ENTRY + 1)
        } else {
            None
        }
    }

    /// The gfx system process's framebuffer window (#790, ADR-001 Q5): `r` as one TOR pair in windows 2-3 (a NAPOT
    /// entry cannot name a framebuffer, which sits on a 64 KB page, not at a multiple of its size), R+W, never X.
    /// `None` takes the pair away but keeps windows 2-3 reserved, so shm never lands in them and the kernel
    /// re-points the window with one pair write. Refused when the base plan reaches into entry 4 on, when `r` overlaps
    /// a base entry or an shm window, or is not granule aligned. Atomic. The shm windows left are 0 and 1.
    pub fn set_fb_window(&mut self, r: Option<Region>, gran: u32) -> Result<(), PlanError> {
        let taken = !self.pair && self.entries[FB_ENTRY..FB_ENTRY + FB_PAIR].iter().any(|e| *e != Entry::OFF);
        if self.used > WINDOW_FIRST || taken {
            return Err(PlanError::Budget);
        }
        let mut next = self.entries;
        next[FB_ENTRY] = Entry::OFF;
        next[FB_ENTRY + 1] = Entry::OFF;
        if let Some(r) = r {
            check_region(&r, gran)?;
            if r.perm != R | W {
                return Err(PlanError::BadPerm);
            }
            if r.end > 0xFFFF_FFFF - gran as u64 + 1 {
                return Err(PlanError::TopOfSpace);
            }
            let range = (r.base as u64, r.end);
            let hit =
                |e: &[Entry; ENTRIES], i: usize| entry_range(e, i).is_some_and(|(a, b)| a < range.1 && range.0 < b);
            if (0..self.used).any(|i| hit(&self.entries, i)) || (WINDOW_FIRST..FB_ENTRY).any(|i| hit(&self.entries, i))
            {
                return Err(PlanError::Overlap);
            }
            next[FB_ENTRY] = Entry { cfg: 0, addr: r.base >> 2 };
            next[FB_ENTRY + 1] = Entry { cfg: TOR | r.perm, addr: (r.end >> 2) as u32 };
        }
        self.entries = next;
        self.pair = true;
        Ok(())
    }
}

fn check_region(r: &Region, gran: u32) -> Result<(), PlanError> {
    if r.end <= r.base as u64 || r.end > SPACE {
        return Err(PlanError::BadRange);
    }
    if !r.base.is_multiple_of(gran) || !r.end.is_multiple_of(gran as u64) {
        return Err(PlanError::Unaligned);
    }
    if r.perm == 0 || r.perm & !PERM_MASK != 0 {
        return Err(PlanError::BadPerm);
    }
    if r.perm & W != 0 && r.perm & X != 0 {
        return Err(PlanError::WriteExec);
    }
    if r.perm & W != 0 && r.perm & R == 0 {
        return Err(PlanError::WriteOnly);
    }
    if (r.base as u64) < WINDOW_END && r.end > WINDOW_BASE {
        return Err(PlanError::CoreLocal);
    }
    Ok(())
}

/// Validate, sort by base, reject overlaps and merge touching regions of equal permission.
fn normalise(regions: &[Region], gran: u32, out: &mut [Region; DYN_BUDGET]) -> Result<usize, PlanError> {
    if regions.len() > DYN_BUDGET {
        return Err(PlanError::Budget);
    }
    let mut n = 0;
    for r in regions {
        check_region(r, gran)?;
        let mut i = n;
        while i > 0 && out[i - 1].base > r.base {
            out[i] = out[i - 1];
            i -= 1;
        }
        out[i] = *r;
        n += 1;
    }
    let mut m = 0;
    for i in 0..n {
        if m > 0 && (out[i].base as u64) < out[m - 1].end {
            return Err(PlanError::Overlap);
        }
        if m > 0 && out[i].base as u64 == out[m - 1].end && out[i].perm == out[m - 1].perm {
            out[m - 1].end = out[i].end;
        } else {
            out[m] = out[i];
            m += 1;
        }
    }
    Ok(m)
}

fn napot_entry(r: &Region, gran: u32) -> Option<Entry> {
    let len = r.end - r.base as u64;
    // NAPOT needs a power of two of at least 8 bytes (NA4 is unavailable at coarse granularity) and the granule.
    if !len.is_power_of_two() || len < (gran as u64).max(8) || !(r.base as u64).is_multiple_of(len) {
        return None;
    }
    Some(Entry { cfg: NAPOT | r.perm, addr: ((r.base as u64 | (len / 2 - 1)) >> 2) as u32 })
}

/// Plan `regions` for U-mode at granularity `gran` (a power of two, 128 on the P4).
pub fn plan(regions: &[Region], gran: u32) -> Result<Plan, PlanError> {
    let mut sorted = [Region { base: 0, end: 0, perm: 0 }; DYN_BUDGET];
    let n = normalise(regions, gran, &mut sorted)?;
    let mut entries = [Entry::OFF; ENTRIES];
    entries[WINDOW_INDEX] = Entry::WINDOW;
    entries[DENY_ALL_INDEX] = Entry::DENY_ALL;
    let mut used = 0usize;
    // The byte address the previous entry's pmpaddr holds, when the next TOR entry may take it as its base.
    let mut tor_base: Option<u64> = None;
    for r in &sorted[..n] {
        if let Some(e) = napot_entry(r, gran) {
            if used >= DYN_BUDGET {
                return Err(PlanError::Budget);
            }
            entries[used] = e;
            used += 1;
            tor_base = None;
            continue;
        }
        if r.end > 0xFFFF_FFFF - gran as u64 + 1 {
            return Err(PlanError::TopOfSpace);
        }
        // Entry 0 in TOR mode starts at address 0 on its own; any other entry takes pmpaddr[i-1].
        let shared = tor_base == Some(r.base as u64) || (used == 0 && r.base == 0);
        if used + 1 + usize::from(!shared) > DYN_BUDGET {
            return Err(PlanError::Budget);
        }
        if !shared {
            entries[used] = Entry { cfg: 0, addr: r.base >> 2 };
            used += 1;
        }
        entries[used] = Entry { cfg: TOR | r.perm, addr: (r.end >> 2) as u32 };
        used += 1;
        tor_base = Some(r.end);
    }
    Ok(Plan { entries, used, pair: false })
}

/// Is this a safe U view (#646)? It carries the fixed entries and no earlier entry touches the window. The kernel
/// refuses to load any other view.
///
/// Decoded as the hardware holds it at granularity `gran` (`readback`, review L-c): a small NAPOT entry just below the
/// window reads back with its low bits forced to ones, and can grow over the window that way.
pub fn view_ok(entries: &[Entry; ENTRIES], gran: u32) -> bool {
    let entries: [Entry; ENTRIES] = core::array::from_fn(|i| readback(entries[i], gran));
    let entries = &entries;
    if entries[WINDOW_INDEX] != Entry::WINDOW || entries[DENY_ALL_INDEX] != Entry::DENY_ALL {
        return false;
    }
    // No entry in front of the window entry may touch the window: a perm-0 or W/X entry there would win over it and
    // bring back the hang (a PMP-denied U load) or open the window to U.
    (0..WINDOW_INDEX).all(|i| entry_range(entries, i).is_none_or(|(lo, hi)| hi <= WINDOW_BASE || lo >= WINDOW_END))
}

/// The byte range entry `i` matches (TOR takes its base from entry i-1; an empty TOR matches nothing).
fn entry_range(entries: &[Entry; ENTRIES], i: usize) -> Option<(u64, u64)> {
    let e = entries[i];
    let (lo, hi) = match e.mode() {
        TOR => ((if i == 0 { 0 } else { (entries[i - 1].addr as u64) << 2 }), (e.addr as u64) << 2),
        NAPOT => {
            let ones = (!e.addr).trailing_zeros().min(31);
            let size = 1u64 << (ones + 3);
            let base = (((e.addr as u64) >> (ones + 1)) << (ones + 1)) << 2;
            (base, base + size)
        }
        _ => return None,
    };
    (lo < hi).then_some((lo, hi))
}

/// Does any entry of `entries` give U a permission on some byte of `[lo, hi)`? Conservative: an entry counts even when
/// a lower one would shadow it. The kernel asks this before it zeroes memory a view might still reach (#621).
pub fn grants_any(entries: &[Entry; ENTRIES], lo: u64, hi: u64) -> bool {
    (0..ENTRIES)
        .any(|i| entries[i].cfg & PERM_MASK != 0 && entry_range(entries, i).is_some_and(|(a, b)| a < hi && lo < b))
}

/// What U-mode may do at byte `a` under `entries` (spec semantics: the lowest matching entry decides, no match = deny).
/// This is the oracle the tests compare plans against; the kernel never calls it on the hot path.
pub fn u_perms(entries: &[Entry; ENTRIES], a: u32) -> u8 {
    let a = a as u64;
    for (i, e) in entries.iter().enumerate() {
        if let Some((lo, hi)) = entry_range(entries, i) {
            if a >= lo && a < hi {
                return e.cfg & PERM_MASK;
            }
        }
    }
    0
}

/// What the hardware reads back for `e` at index `i`: low pmpaddr bits are forced by the granularity. A plan whose
/// entries read back unchanged can be verified by a plain read.
pub fn readback(e: Entry, gran: u32) -> Entry {
    let g_mask = (gran / 4).wrapping_sub(1); // bits [G-1:0] of pmpaddr
    let addr = match e.mode() {
        NAPOT => e.addr | (g_mask >> 1),
        _ => e.addr & !g_mask,
    };
    Entry { cfg: e.cfg, addr }
}

/// Must pmpaddr of entry `i` be written to reach `want`, given what is loaded? An OFF entry's address only matters
/// when the next entry is TOR (it is that entry's base). Entries a smaller plan leaves alone are reused as they are.
pub fn needs_write(cur: &Entry, want: &[Entry; ENTRIES], i: usize) -> (bool, bool) {
    let w = want[i];
    let cfg = cur.cfg != w.cfg;
    let addr_matters = w.mode() != 0 || (i + 1 < ENTRIES && want[i + 1].mode() == TOR);
    (cfg, addr_matters && cur.addr != w.addr)
}

/// Outcome of looking at the PMP in the ROM state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Discovery {
    /// Bit i set: entry i is unlocked and OFF, so the kernel can use it.
    pub free_mask: u16,
    /// Bit i set: entry i is locked (cannot be changed until reset).
    pub locked_mask: u16,
    /// Granularity in bytes, from the all-ones readback of pmpaddr0 (None: not writable, no PMP).
    pub gran: Option<u32>,
}
impl Discovery {
    pub fn free(&self) -> u32 {
        self.free_mask.count_ones()
    }
    /// Entries 0..DYN_BUDGET, the window entry and the deny-all entry are all free, which is what the planner's layout needs.
    pub fn layout_ok(&self) -> bool {
        let need: u16 = ((1u32 << DYN_BUDGET) - 1) as u16 | 1 << WINDOW_INDEX | 1 << DENY_ALL_INDEX;
        self.free_mask & need == need && self.locked_mask & need == 0
    }
}

pub fn discover(cfg: &[u8; ENTRIES], all_ones_readback: u32) -> Discovery {
    let (mut free_mask, mut locked_mask) = (0u16, 0u16);
    for (i, c) in cfg.iter().enumerate() {
        if c & LOCK != 0 {
            locked_mask |= 1 << i;
        } else if c & MODE_MASK == 0 {
            free_mask |= 1 << i;
        }
    }
    let gran = if all_ones_readback == 0 { None } else { Some(1u32 << (all_ones_readback.trailing_zeros() + 2)) };
    Discovery { free_mask, locked_mask, gran }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use proptest::prelude::*;
    use std::vec;
    use std::vec::Vec;

    const G: u32 = GRAN_P4;

    fn rg(base: u32, end: u64, perm: u8) -> Region {
        Region { base, end, perm }
    }

    #[test]
    fn napot_region_is_one_entry_and_deny_all_closes_the_table() {
        let p = plan(&[rg(0x4FF7_0000, 0x4FF7_1000, R | W)], G).unwrap();
        assert_eq!(p.used, 1);
        assert_eq!(p.entries[0], Entry { cfg: NAPOT | R | W, addr: (0x4FF7_0000 | 0x7FF) >> 2 });
        assert_eq!(p.entries[DENY_ALL_INDEX], Entry::DENY_ALL);
        assert!(p.entries[1..WINDOW_INDEX].iter().all(|e| *e == Entry::OFF));
        assert_eq!(p.entries[WINDOW_INDEX], Entry::WINDOW);
    }

    #[test]
    fn minimum_napot_is_the_granule() {
        let p = plan(&[rg(0x1000, 0x1080, R)], G).unwrap();
        assert_eq!(p.used, 1);
        assert_eq!(readback(p.entries[0], G), p.entries[0]);
    }

    #[test]
    fn tor_pair_for_an_unaligned_span() {
        // 0x1000..0x3000 (8 KiB at a 4 KiB boundary) is not NAPOT: OFF base + TOR top.
        let p = plan(&[rg(0x1000, 0x3000, R | X)], G).unwrap();
        assert_eq!(p.used, 2);
        assert_eq!(p.entries[0], Entry { cfg: 0, addr: 0x1000 >> 2 });
        assert_eq!(p.entries[1], Entry { cfg: TOR | R | X, addr: 0x3000 >> 2 });
    }

    #[test]
    fn tor_at_address_zero_in_entry_zero_needs_no_base() {
        let p = plan(&[rg(0, 0x3000, R)], G).unwrap();
        assert_eq!(p.used, 1);
        assert_eq!(p.entries[0].cfg, TOR | R);
        assert_eq!(u_perms(&p.entries, 0), R);
        assert_eq!(u_perms(&p.entries, 0x2FFF), R);
        assert_eq!(u_perms(&p.entries, 0x3000), 0);
    }

    #[test]
    fn tor_base_after_a_napot_entry_is_explicit() {
        // The NAPOT entry leaves its own address in pmpaddr[0]; the TOR region cannot borrow it as a base.
        let p = plan(&[rg(0x1000, 0x2000, R), rg(0x3000, 0x5000, R | W)], G).unwrap();
        assert_eq!(p.used, 3);
        assert_eq!(p.entries[1], Entry { cfg: 0, addr: 0x3000 >> 2 });
        assert_eq!(p.entries[2].cfg, TOR | R | W);
    }

    #[test]
    fn touching_tor_regions_share_the_boundary_entry() {
        let p = plan(&[rg(0x1000, 0x3000, R), rg(0x3000, 0x6000, R | W)], G).unwrap();
        // base holder, TOR top 0x3000, TOR top 0x6000.
        assert_eq!(p.used, 3);
        assert_eq!(p.entries[1].addr, 0x3000 >> 2);
        assert_eq!(p.entries[2].addr, 0x6000 >> 2);
        assert_eq!(u_perms(&p.entries, 0x2FFF), R);
        assert_eq!(u_perms(&p.entries, 0x3000), R | W);
        assert_eq!(u_perms(&p.entries, 0x5FFF), R | W);
        assert_eq!(u_perms(&p.entries, 0x6000), 0);
    }

    #[test]
    fn touching_regions_of_equal_permission_merge() {
        let p = plan(&[rg(0x3000, 0x6000, R), rg(0x1000, 0x3000, R)], G).unwrap();
        assert_eq!(p.used, 2);
        assert_eq!(u_perms(&p.entries, 0x2FFF), R);
        assert_eq!(u_perms(&p.entries, 0x3000), R);
        assert_eq!(u_perms(&p.entries, 0x6000), 0);
    }

    #[test]
    fn top_of_the_address_space() {
        // Aligned 4 GiB and the top half are NAPOT; an odd span reaching 4 GiB is not expressible as a TOR top.
        assert_eq!(plan(&[rg(0, SPACE, R)], G), Err(PlanError::CoreLocal)); // covers the window
        let top = plan(&[rg(0x8000_0000, SPACE, R)], G).unwrap();
        assert_eq!(u_perms(&top.entries, 0xFFFF_FFFF), R);
        assert_eq!(u_perms(&top.entries, 0x7FFF_FFFF), 0);
        assert_eq!(plan(&[rg(0xFFFF_F000, SPACE, R)], G).unwrap().used, 1); // 4 KiB at the top is aligned NAPOT
        assert_eq!(plan(&[rg(0xFFFF_D000, SPACE, R)], G), Err(PlanError::TopOfSpace)); // 8 KiB: TOR
                                                                                       // Just below the top: a TOR top of 0xFFFF_FF80 is the highest the hardware holds.
        assert!(plan(&[rg(0xFFFF_E000, 0xFFFF_FF80, R)], G).is_ok());
    }

    #[test]
    fn every_plan_carries_the_r_only_core_local_window() {
        let p = plan(&[rg(0x1000, 0x2000, R)], G).unwrap();
        assert!(view_ok(&p.entries, G));
        for a in [0x2000_0000u32, 0x2000_4000, 0x2081_0000, 0x20B0_0000, 0x2FFF_FFFF] {
            assert_eq!(u_perms(&p.entries, a), R, "{a:#x}");
        }
        for a in [0x1FFF_FFFFu32, 0x3000_0000, 0x3010_0000] {
            assert_eq!(u_perms(&p.entries, a), 0, "{a:#x}");
        }
        // The fixed entry is a real, decodable 256 MiB NAPOT, never locked.
        assert_eq!(Entry::WINDOW.cfg & LOCK, 0);
        assert_eq!(readback(Entry::WINDOW, G), Entry::WINDOW);
        let mut e = p.entries;
        e[WINDOW_INDEX] = Entry::OFF;
        assert!(!view_ok(&e, G));
        e[WINDOW_INDEX] = Entry::WINDOW;
        e[DENY_ALL_INDEX] = Entry::OFF;
        assert!(!view_ok(&e, G));
    }

    #[test]
    fn view_ok_refuses_an_earlier_entry_that_touches_the_window() {
        let base = *plan(&[rg(0x1000, 0x2000, R)], G).unwrap().entries();
        assert!(view_ok(&base, G));
        // A perm-0 NAPOT over the window in front of the fixed entry brings back the hang.
        let mut e = base;
        e[3] = Entry { cfg: NAPOT, addr: 0x09FF_FFFF };
        assert!(!view_ok(&e, G));
        // A writable TOR pair that straddles the lower edge.
        let mut e = base;
        e[3] = Entry { cfg: 0, addr: 0x1FFF_F000 >> 2 };
        e[4] = Entry { cfg: TOR | R | W, addr: 0x2000_1000 >> 2 };
        assert!(!view_ok(&e, G));
        // An empty TOR, or entries elsewhere, are fine.
        let mut e = base;
        e[3] = Entry { cfg: 0, addr: 0x5000_0000 >> 2 };
        e[4] = Entry { cfg: TOR | R, addr: 0x4000_0000 >> 2 };
        e[5] = Entry { cfg: NAPOT | R, addr: (0x4800_0000u32 | 0x7FF) >> 2 };
        assert!(view_ok(&e, G));
    }

    #[test]
    fn view_ok_decodes_the_granularity_readback() {
        // An 8-byte NAPOT at 0x1FFF_FFF8 lies below the window as written, but at G = 128 its low pmpaddr bits read
        // back as ones and it decodes to 0..1 GiB, over the window: the view must be refused (review L-c).
        let mut e = *plan(&[rg(0x1000, 0x2000, R)], G).unwrap().entries();
        e[3] = Entry { cfg: NAPOT, addr: (0x1FFF_FFF8u32 | 3) >> 2 };
        assert!(entry_range(&e, 3).is_some_and(|(_, hi)| hi <= WINDOW_BASE), "as written it stays below the window");
        assert!(!view_ok(&e, G));
        // At a 4-byte granularity it reads back unchanged and is harmless.
        assert!(view_ok(&e, 4));
    }

    #[test]
    fn regions_touching_the_window_are_refused() {
        assert_eq!(plan(&[rg(0x2000_0000, 0x2000_1000, R)], G), Err(PlanError::CoreLocal));
        assert_eq!(plan(&[rg(0x1FFF_F000, 0x2000_0080, R)], G), Err(PlanError::CoreLocal));
        assert_eq!(plan(&[rg(0x2FFF_F000, 0x3000_0000, R | W)], G), Err(PlanError::CoreLocal));
        assert!(plan(&[rg(0x3000_0000, 0x3000_1000, R)], G).is_ok());
        assert!(plan(&[rg(0x1FFF_F000, 0x2000_0000, R)], G).is_ok());
    }

    #[test]
    fn empty_and_backwards_regions_are_errors() {
        assert_eq!(plan(&[rg(0x1000, 0x1000, R)], G), Err(PlanError::BadRange));
        assert_eq!(plan(&[rg(0x2000, 0x1000, R)], G), Err(PlanError::BadRange));
        assert_eq!(plan(&[rg(0x1000, SPACE + 128, R)], G), Err(PlanError::BadRange));
    }

    #[test]
    fn granularity_is_enforced() {
        assert_eq!(plan(&[rg(0x1040, 0x2000, R)], G), Err(PlanError::Unaligned));
        assert_eq!(plan(&[rg(0x1000, 0x2040, R)], G), Err(PlanError::Unaligned));
        // The same region is fine at a finer granularity (qemu-virt).
        assert!(plan(&[rg(0x1040, 0x2000, R)], 4).is_ok());
    }

    #[test]
    fn w_xor_x_and_reserved_permissions() {
        assert_eq!(plan(&[rg(0x1000, 0x2000, W | X | R)], G), Err(PlanError::WriteExec));
        assert_eq!(plan(&[rg(0x1000, 0x2000, W | X)], G), Err(PlanError::WriteExec));
        assert_eq!(plan(&[rg(0x1000, 0x2000, W)], G), Err(PlanError::WriteOnly));
        assert_eq!(plan(&[rg(0x1000, 0x2000, 0)], G), Err(PlanError::BadPerm));
        assert_eq!(plan(&[rg(0x1000, 0x2000, 8)], G), Err(PlanError::BadPerm));
        assert!(plan(&[rg(0x1000, 0x2000, R | X)], G).is_ok());
    }

    #[test]
    fn overlaps_are_rejected_even_with_equal_permissions() {
        assert_eq!(plan(&[rg(0x1000, 0x3000, R), rg(0x2000, 0x4000, R)], G), Err(PlanError::Overlap));
        assert_eq!(plan(&[rg(0x1000, 0x5000, R), rg(0x2000, 0x3000, R | W)], G), Err(PlanError::Overlap));
    }

    #[test]
    fn budget_is_eight_dynamic_entries() {
        // Eight NAPOT regions fit exactly.
        let eight: [Region; 8] =
            core::array::from_fn(|i| rg(0x10_0000 + i as u32 * 0x2000, 0x10_1000 + i as u64 * 0x2000, R));
        let p = plan(&eight, G).unwrap();
        assert_eq!(p.used, 8);
        assert_eq!(p.entries[DENY_ALL_INDEX], Entry::DENY_ALL);
        // Nine regions, or eight where one needs a TOR pair, do not.
        let nine = [rg(0x1000, 0x2000, R); 9];
        assert_eq!(plan(&nine, G), Err(PlanError::Budget));
        let mut tor8 = eight;
        tor8[7] = rg(0x30_0000, 0x30_3000, R); // 12 KiB: TOR pair
        assert_eq!(plan(&tor8, G), Err(PlanError::Budget));
    }

    #[test]
    fn nothing_is_ever_locked_and_plans_read_back_unchanged() {
        let p = plan(&[rg(0x1000, 0x3000, R | X), rg(0x4FF7_0000, 0x4FF7_1000, R | W)], G).unwrap();
        for e in p.entries {
            assert_eq!(e.cfg & LOCK, 0);
            assert_eq!(readback(e, G), e);
        }
    }

    #[test]
    fn readback_matches_the_rom_dump() {
        // pmpaddr0 all ones reads back 0x3fffffe0 on the P4 (OFF: low G-1 bits zero, upper bits unimplemented).
        assert_eq!(discover(&[0; 16], 0x3FFF_FFE0).gran, Some(128));
        assert_eq!(discover(&[0; 16], 0xFFFF_FFFF).gran, Some(4));
        assert_eq!(discover(&[0; 16], 0).gran, None);
    }

    #[test]
    fn rom_state_has_sixteen_free_entries() {
        let d = discover(&[0; 16], 0x3FFF_FFE0);
        assert_eq!((d.free(), d.locked_mask, d.layout_ok()), (16, 0, true));
        let mut cfg = [0u8; 16];
        cfg[WINDOW_INDEX] = NAPOT | R;
        assert!(!discover(&cfg, 0x3FFF_FFE0).layout_ok());
    }

    #[test]
    fn locked_or_used_entries_are_not_free() {
        let mut cfg = [0u8; 16];
        cfg[2] = LOCK | NAPOT | R; // locked
        cfg[9] = TOR | R; // used, unlocked
        cfg[15] = LOCK; // locked OFF (the bootloader's entry 15 shape)
        let d = discover(&cfg, 0x3FFF_FFE0);
        assert_eq!(d.free(), 13);
        assert_eq!(d.locked_mask, 1 << 2 | 1 << 15);
        assert!(!d.layout_ok());
        cfg[2] = 0;
        cfg[15] = 0;
        assert!(discover(&cfg, 0x3FFF_FFE0).layout_ok()); // entry 9 is outside the planner's layout
    }

    #[test]
    fn reload_reuses_what_already_matches() {
        let a = plan(&[rg(0x1000, 0x2000, R | X), rg(0x4FF7_0000, 0x4FF7_1000, R | W)], G).unwrap();
        let b = plan(&[rg(0x1000, 0x2000, R | X), rg(0x4FF8_0000, 0x4FF8_1000, R | W)], G).unwrap();
        let writes = (0..ENTRIES).filter(|&i| needs_write(&a.entries[i], &b.entries, i) != (false, false)).count();
        assert_eq!(writes, 1); // only the data entry's address
        let same = (0..ENTRIES).filter(|&i| needs_write(&a.entries[i], &a.entries, i) != (false, false)).count();
        assert_eq!(same, 0);
    }

    #[test]
    fn off_entry_address_is_ignored_unless_it_is_a_tor_base() {
        let mut cur = [Entry::OFF; ENTRIES];
        let want = plan(&[rg(0x1000, 0x2000, R)], G).unwrap();
        cur[5] = Entry { cfg: 0, addr: 0x1234 }; // stale address in an unused OFF entry
        assert_eq!(needs_write(&cur[5], &want.entries, 5), (false, false));
        let tor = plan(&[rg(0x1000, 0x3000, R)], G).unwrap();
        assert_eq!(needs_write(&Entry::OFF, &tor.entries, 0), (false, true)); // base holder: address matters
    }

    // ---- proptest: a byte is granted iff it lies in a region, with the right permissions ----

    const PERMS: [u8; 6] = [R, R | W, R | X, X, R | W | X & !X, R]; // never W+X

    fn arb_region() -> impl Strategy<Value = Region> {
        // Mix NAPOT-shaped (power-of-two, aligned) and TOR-shaped (any multiple of 128) regions near interesting
        // addresses, including the very bottom and top of the space.
        let anchors =
            prop_oneof![Just(0u32), Just(0x4FF7_0000u32), Just(0x8000_0000u32), Just(0xFFFF_0000u32), any::<u32>()];
        (anchors, 1u64..64, 0usize..PERMS.len(), any::<bool>(), 7u32..20).prop_map(|(a, units, pi, pow2, sh)| {
            let (base, len) = if pow2 {
                let len = 1u64 << sh;
                ((a as u64 & !(len - 1)) as u32, len)
            } else {
                (a & !(G - 1), units * G as u64)
            };
            let end = (base as u64 + len).min(SPACE);
            Region { base, end, perm: PERMS[pi] }
        })
    }

    fn probe_addrs(rs: &[Region], extra: &[u32]) -> Vec<u32> {
        let mut v: Vec<u32> = vec![
            0,
            1,
            0x7F,
            0x80,
            0xFFFF_FFFF,
            0xFFFF_FF80,
            0xFFFF_FF7F, // fixed edges: the window and its neighbours
            0x1FFF_FFFF,
            0x1FFF_FF80,
            0x2000_0000,
            0x2000_007F,
            0x2FFF_FFFF,
            0x2FFF_FF80,
            0x3000_0000,
            0x3000_007F,
        ];
        for r in rs {
            for d in [
                r.base.wrapping_sub(1),
                r.base,
                r.base + 1,
                r.base.wrapping_add(G),
                (r.end - 1) as u32,
                (r.end - 2) as u32,
            ] {
                v.push(d);
            }
            v.push(r.end as u32); // wraps to 0 for end = 4 GiB: still a valid probe
            v.push((r.end as u32).wrapping_sub(G).wrapping_add(1));
        }
        v.extend_from_slice(extra);
        v
    }

    /// Independent model of the planner's rules: Ok(entries used) or the error class.
    fn model(rs: &[Region]) -> Result<usize, PlanError> {
        if rs.len() > DYN_BUDGET {
            return Err(PlanError::Budget);
        }
        if rs.iter().any(|r| (r.base as u64) < WINDOW_END && r.end > WINDOW_BASE) {
            return Err(PlanError::CoreLocal);
        }
        let mut v = rs.to_vec();
        v.sort_by_key(|r| r.base);
        if v.windows(2).any(|w| (w[1].base as u64) < w[0].end) {
            return Err(PlanError::Overlap);
        }
        let mut merged: Vec<Region> = Vec::new();
        for r in v {
            match merged.last_mut() {
                Some(l) if l.end == r.base as u64 && l.perm == r.perm => l.end = r.end,
                _ => merged.push(r),
            }
        }
        let (mut used, mut tor_base) = (0usize, None::<u64>);
        for r in merged {
            let len = r.end - r.base as u64;
            if len.is_power_of_two() && len >= G as u64 && (r.base as u64).is_multiple_of(len) {
                used += 1;
                tor_base = None;
            } else {
                if r.end > 0xFFFF_FF80 {
                    return Err(PlanError::TopOfSpace);
                }
                let shared = tor_base == Some(r.base as u64) || (used == 0 && r.base == 0);
                used += 1 + usize::from(!shared);
                tor_base = Some(r.end);
            }
            if used > DYN_BUDGET {
                return Err(PlanError::Budget);
            }
        }
        Ok(used)
    }

    fn oracle(rs: &[Region], a: u32) -> u8 {
        if (WINDOW_BASE..WINDOW_END).contains(&(a as u64)) {
            return R;
        }
        rs.iter().filter(|r| (a as u64) >= r.base as u64 && (a as u64) < r.end).fold(0, |p, r| p | r.perm)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4000))]

        #[test]
        fn a_byte_is_granted_iff_it_lies_in_a_region(
            rs in proptest::collection::vec(arb_region(), 1..6),
            extra in proptest::collection::vec(any::<u32>(), 0..24),
        ) {
            match plan(&rs, G) {
                Ok(p) => {
                    prop_assert_eq!(model(&rs), Ok(p.used));
                    prop_assert!(p.used <= DYN_BUDGET);
                    for e in p.entries {
                        prop_assert_eq!(e.cfg & LOCK, 0);
                        prop_assert_eq!(readback(e, G), e);
                    }
                    for a in probe_addrs(&rs, &extra) {
                        prop_assert_eq!(u_perms(&p.entries, a), oracle(&rs, a), "addr {:#x}", a);
                    }
                    // W^X holds for every byte.
                    for a in probe_addrs(&rs, &extra) {
                        let g = u_perms(&p.entries, a);
                        prop_assert!(!(g & W != 0 && g & X != 0));
                    }
                }
                Err(e) => {
                    // The exact error class, from an independent model of the rules.
                    prop_assert_eq!(model(&rs), Err(e));
                }
            }
        }

        #[test]
        fn disjoint_regions_always_plan_unless_over_budget_or_at_the_top(
            n in 1usize..5, gap in 0u64..4, seed in any::<u32>(),
        ) {
            // n TOR-shaped regions laid out in order with `gap` granules between them, away from the top.
            let mut rs = Vec::new();
            let mut at = (seed & 0x0FFF_FF80) as u64;
            for i in 0..n {
                let len = (3 + i as u64) * G as u64;
                rs.push(rg(at as u32, at + len, if i % 2 == 0 { R | X } else { R | W }));
                at += len + gap * G as u64;
            }
            let p = plan(&rs, G).unwrap();
            for a in probe_addrs(&rs, &[]) {
                prop_assert_eq!(u_perms(&p.entries, a), oracle(&rs, a));
            }
        }

        #[test]
        fn reload_diff_reaches_the_wanted_state(
            a in proptest::collection::vec(arb_region(), 1..4),
            b in proptest::collection::vec(arb_region(), 1..4),
        ) {
            if let (Ok(pa), Ok(pb)) = (plan(&a, G), plan(&b, G)) {
                // Apply only the entries the diff asks for on top of A; U's view must equal B's.
                let mut cur = pa.entries;
                for (i, c) in cur.iter_mut().enumerate() {
                    let (cfg, addr) = needs_write(c, &pb.entries, i);
                    if cfg { c.cfg = pb.entries[i].cfg; }
                    if addr { c.addr = pb.entries[i].addr; }
                }
                for x in probe_addrs(&b, &[]) {
                    prop_assert_eq!(u_perms(&cur, x), u_perms(&pb.entries, x), "addr {:#x}", x);
                }
            }
        }
    }

    #[test]
    fn grants_any_sees_a_region_and_ignores_the_deny_all() {
        let p = plan(&[Region { base: 0x4800_0000, end: 0x4800_8000, perm: R | W }], GRAN_P4).unwrap();
        let e = p.entries();
        assert!(grants_any(e, 0x4800_7FFC, 0x4800_8004));
        assert!(!grants_any(e, 0x4800_8000, 0x4801_8000));
        assert!(!grants_any(e, 0x8800_0000, 0x8801_0000), "deny-all has no permission bits");
        // the fixed window entry is R: it counts for its own range
        assert!(grants_any(e, WINDOW_BASE, WINDOW_BASE + 4));
    }

    // --- #632a: the gfx process's back-buffer window ---
    use crate::palloc::CACHED_BASE;

    const MIB: usize = 0x10_0000;
    /// A layout the window can follow: two 1 MiB buffers, each aligned to its size.
    const ALIGNED: [(usize, usize); 2] = [(MIB, MIB), (2 * MIB, MIB)];

    #[test]
    fn back_window_is_the_other_buffer_never_the_front() {
        for front in 0..2 {
            let w = back_window(ALIGNED, front, CACHED_BASE as u32, G).unwrap();
            let (off, len) = ALIGNED[1 - front];
            assert_eq!((w.base as usize, w.end), (CACHED_BASE + off, (CACHED_BASE + off + len) as u64));
            assert_eq!(w.perm, R | W);
            let (fo, fl) = ALIGNED[front];
            assert!(w.end <= (CACHED_BASE + fo) as u64 || w.base as usize >= CACHED_BASE + fo + fl);
            // it plans as a shm window of the view: one NAPOT entry
            let mut p = plan(&[rg(0x4FF7_0000, 0x4FF7_1000, R | W)], G).unwrap().cleared_windows();
            p.set_windows(&[Some(w), None, None, None], G).unwrap();
            assert_eq!(p.entries()[WINDOW_FIRST].cfg & MODE_MASK, NAPOT);
            assert!(!grants_any(p.entries(), (CACHED_BASE + fo) as u64, (CACHED_BASE + fo + fl) as u64));
        }
    }

    #[test]
    fn back_window_refuses_bad_shapes() {
        assert_eq!(back_range(ALIGNED, 2, G), Err(BackError::BadFront));
        // unaligned base, non power of two, below the granule, empty
        assert_eq!(back_range([(MIB, MIB), (2 * MIB + 0x1_0000, MIB)], 0, G), Err(BackError::NotNapot));
        assert_eq!(back_range([(MIB, MIB), (2 * MIB, 3 * MIB / 2)], 0, G), Err(BackError::NotNapot));
        assert_eq!(back_range([(MIB, MIB), (64, 64)], 0, G), Err(BackError::NotNapot));
        assert_eq!(back_range([(MIB, MIB), (0, 0)], 0, G), Err(BackError::NotNapot));
        // buffers that share bytes
        assert_eq!(back_range([(MIB, 2 * MIB), (2 * MIB, MIB)], 0, G), Err(BackError::Overlap));
        assert_eq!(back_range([(2 * MIB, MIB), (2 * MIB, MIB)], 1, G), Err(BackError::Overlap));
        // an end that wraps the address type fails closed, for either buffer
        let top = usize::MAX - MIB + 1; // MiB-aligned, ends exactly at the wrap
        assert_eq!(back_range([(top, MIB), (2 * MIB, MIB)], 0, G), Err(BackError::BadRange));
        assert_eq!(back_range([(MIB, MIB), (top, MIB)], 0, G), Err(BackError::BadRange));
        assert_eq!(back_range([(MIB, usize::MAX), (2 * MIB, MIB)], 0, G), Err(BackError::BadRange));
    }

    // --- #790: the gfx process's framebuffer window as a TOR pair ---
    const FB_LO: u32 = 0x4830_0000; // an arbitrary frame-sized span, not the real one
    const FB_LEN: u64 = 1_036_800;

    /// A service view as the loader plans it: text, data, a stack block and a heap block, each one NAPOT entry (the
    /// worst case, 4 entries; a heapless service has 3).
    fn service_plan() -> Plan {
        let blocks = [
            rg(0x4850_0000, 0x4850_0000 + 0x1_0000, R | X),
            rg(0x4860_0000, 0x4860_0000 + 0x1_0000, R | W),
            rg(0x4870_0000, 0x4870_0000 + 0x1_0000, R | W),
            rg(0x4880_0000, 0x4880_0000 + 0x10_0000, R | W),
        ];
        plan(&blocks, G).unwrap().cleared_windows()
    }

    fn fb(len: u64) -> Region {
        rg(FB_LO, FB_LO as u64 + len, R | W)
    }

    #[test]
    fn the_gfx_view_budget_closes_with_two_client_windows() {
        let mut p = service_plan();
        assert_eq!(p.used(), 4, "text, data, stack, heap");
        p.set_fb_window(Some(fb(FB_LEN)), G).unwrap();
        // two shm windows are left (0 and 1, entries 4 and 5); windows 2 and 3 are the pair's
        let (a, b) = (rg(0x4890_0000, 0x4890_1000, R | W), rg(0x4891_0000, 0x4891_1000, R));
        p.set_windows(&[Some(a), Some(b), None, None], G).unwrap();
        assert!(view_ok(p.entries(), G));
        assert_eq!(
            p.entries().iter().filter(|e| e.cfg & PERM_MASK != 0).count(),
            4 + 1 + 2 + 1,
            "+ window and deny-all are perm 0 or R"
        );
        assert_eq!(u_perms(p.entries(), FB_LO), R | W);
        assert_eq!(u_perms(p.entries(), FB_LO + FB_LEN as u32 - 1), R | W);
        assert_eq!(u_perms(p.entries(), FB_LO + FB_LEN as u32), 0, "one byte past the frame: the ring slack");
        assert_eq!(u_perms(p.entries(), FB_LO - 1), 0);
        assert_eq!(u_perms(p.entries(), 0x4890_0000), R | W);
        // a third shm window does not fit: the pair holds windows 2 and 3
        let c = rg(0x4892_0000, 0x4892_1000, R);
        assert_eq!(p.set_windows(&[Some(a), Some(b), Some(c), None], G), Err(PlanError::Budget));
        assert_eq!(p.set_windows(&[Some(a), Some(b), None, Some(c)], G), Err(PlanError::Budget));
    }

    #[test]
    fn the_fb_window_is_repointed_and_taken_away_without_touching_shm() {
        let mut p = service_plan();
        let a = rg(0x4890_0000, 0x4890_1000, R | W);
        p.set_fb_window(None, G).unwrap();
        p.set_windows(&[Some(a), None, None, None], G).unwrap();
        assert_eq!(u_perms(p.entries(), FB_LO), 0, "reserved but off: no framebuffer access");
        p.set_fb_window(Some(fb(FB_LEN)), G).unwrap();
        assert_eq!(u_perms(p.entries(), FB_LO), R | W);
        assert_eq!(u_perms(p.entries(), 0x4890_0000), R | W, "the shm window survives the re-point");
        let other = rg(0x4820_0000, 0x4820_0000 + FB_LEN, R | W);
        p.set_fb_window(Some(other), G).unwrap();
        assert_eq!(u_perms(p.entries(), FB_LO), 0, "the old buffer is gone");
        assert_eq!(u_perms(p.entries(), 0x4820_0000), R | W);
        p.set_fb_window(None, G).unwrap();
        assert!(!grants_any(p.entries(), 0x4820_0000, 0x4830_0000));
        assert!(view_ok(p.entries(), G));
    }

    #[test]
    fn the_fb_window_refuses_what_could_open_more() {
        let mut p = service_plan();
        let before = p;
        assert_eq!(p.set_fb_window(Some(rg(FB_LO, FB_LO as u64 + FB_LEN, R)), G), Err(PlanError::BadPerm));
        assert_eq!(p.set_fb_window(Some(rg(FB_LO, FB_LO as u64 + FB_LEN, R | W | X)), G), Err(PlanError::WriteExec));
        assert_eq!(p.set_fb_window(Some(rg(FB_LO + 4, FB_LO as u64 + FB_LEN, R | W)), G), Err(PlanError::Unaligned));
        assert_eq!(p.set_fb_window(Some(rg(0x4880_0000, 0x4880_1000, R | W)), G), Err(PlanError::Overlap), "heap");
        assert_eq!(p.set_fb_window(Some(rg(0x2000_0000, 0x2000_1000, R | W)), G), Err(PlanError::CoreLocal));
        assert_eq!(p, before, "atomic");
        // an shm window may not sit on the framebuffer, nor the pair on an shm window
        p.set_fb_window(Some(fb(FB_LEN)), G).unwrap();
        let on_fb = rg(FB_LO, FB_LO as u64 + 0x1000, R);
        assert_eq!(p.set_windows(&[Some(on_fb), None, None, None], G), Err(PlanError::Overlap));
        let mut q = service_plan();
        q.set_windows(&[None, None, Some(rg(0x4890_0000, 0x4890_1000, R)), None], G).unwrap();
        assert_eq!(q.set_fb_window(Some(fb(FB_LEN)), G), Err(PlanError::Budget), "shm already holds window 2");
        let mut q = service_plan();
        q.set_windows(&[Some(rg(FB_LO, FB_LO as u64 + 0x1000, R)), None, None, None], G).unwrap();
        assert_eq!(q.set_fb_window(Some(fb(FB_LEN)), G), Err(PlanError::Overlap));
        // a base plan that already reaches entry 4 leaves no room for the pair
        let big: Vec<Region> = (0..5)
            .map(|i| rg(0x4850_0000 + i * 0x2_0000, 0x4850_0000u64 + i as u64 * 0x2_0000 + 0x1_0000, R | W))
            .collect();
        let mut r = plan(&big, G).unwrap();
        assert_eq!(r.set_fb_window(Some(fb(FB_LEN)), G), Err(PlanError::Budget));
    }

    #[test]
    fn a_heapless_service_leaves_entry_3_free() {
        // the number behind the ADR's "three windows": three base entries
        let p = plan(
            &[
                rg(0x4850_0000, 0x4850_1000, R | X),
                rg(0x4860_0000, 0x4860_1000, R | W),
                rg(0x4870_0000, 0x4870_1000, R | W),
            ],
            G,
        )
        .unwrap();
        assert_eq!(p.used(), 3);
    }
}
