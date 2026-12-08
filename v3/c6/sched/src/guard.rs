//! Stack guards (#754): a no-access PMP region at the low end of every thread stack, so an overflow faults at its first
//! store into the guard instead of silently corrupting the next stack or the kernel state.
//!
//! The C6's PMP (TRM "PMP/PMA"; IDF esp32c6 cpu_region_protect.c): 16 entries, 4-byte granularity
//! (`SOC_CPU_PMP_REGION_GRANULARITY`), no overlapping regions ("ESP32-C6 CPU doesn't support overlapping PMP regions").
//! M-mode accesses are checked only against *locked* entries (RISC-V privileged spec, PMP L bit), so each guard is a
//! locked NAPOT entry with R, W and X clear: it holds until the next reset, which suits stacks that never move (the
//! kernel's static stacks today, esp-radio's stack-pool slots later). Entries the ROM may have left active or locked
//! are skipped, never reused, and a plan is refused when one of them sits at a lower index over a guard: the lowest
//! matching entry decides an access, so it would grant what the guard denies (rev-754 L1).
//!
//! A guard only catches a store that lands in it: a frame that moves `sp` down by more than `GUARD` before its first
//! store can step over it. 256 B covers the 144 B trap frame and the kernel's own frames; esp-radio's blob threads
//! get their guard size from the measured frames of the blob calls.

/// Guard size in bytes: a power of two, at least 8 (NAPOT), and the stacks are aligned to it.
pub const GUARD: u32 = 256;
pub const PMP_ENTRIES: usize = 16;

/// pmpcfg byte fields (RISC-V privileged spec): L, A = NAPOT, R/W/X clear.
pub const CFG_L: u8 = 0x80;
pub const CFG_A_MASK: u8 = 0x18;
pub const CFG_NAPOT: u8 = 0x18;
pub const CFG_TOR: u8 = 0x08;
pub const CFG_NA4: u8 = 0x10;
pub const CFG_GUARD: u8 = CFG_L | CFG_NAPOT;

/// One planned entry: the PMP index, its pmpaddr value and the guarded range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub index: usize,
    pub pmpaddr: u32,
    pub base: u32,
    pub size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    /// Stack `i` does not start on a `GUARD` boundary, or is not longer than its guard.
    Layout(usize),
    /// Two guards overlap (the C6 PMP does not allow it), or a guard overlaps a stack's usable part.
    Overlap(usize),
    /// Not enough free PMP entries.
    Entries,
    /// An active entry at a lower index than stack `i`'s guard covers part of it: that entry would decide the access.
    Shadowed(usize),
}

/// pmpaddr for a NAPOT region of `size` bytes at `base` (both a power of two and aligned): base >> 2 with the low
/// (size / 8 - 1) bits set.
pub const fn napot(base: u32, size: u32) -> u32 {
    (base >> 2) | ((size >> 3) - 1)
}

/// The NAPOT region a pmpaddr value encodes: (base, size).
pub const fn napot_region(pmpaddr: u32) -> (u32, u32) {
    let ones = pmpaddr.trailing_ones();
    let size = 8u32 << ones;
    let base = (pmpaddr & !((1u32 << ones) - 1)) << 2;
    (base, size)
}

/// Is PMP entry `i` free to take: A = OFF and not locked, in the cfg bytes as read (pmpcfg0..3, little-endian bytes),
/// and entry i+1 not TOR: its range starts at pmpaddr i, so a guard there would move it (or, locked, ignore the write).
pub fn entry_free(cfg: &[u8; PMP_ENTRIES], i: usize) -> bool {
    cfg[i] & (CFG_L | CFG_A_MASK) == 0 && cfg.get(i + 1).is_none_or(|&n| n & CFG_A_MASK != CFG_TOR)
}

/// The byte range [lo, hi) active entry `i` matches, from the cfg bytes and pmpaddr values as read; `None` for an OFF
/// entry or an empty TOR range. u64, since NAPOT with every address bit set covers all 2^34 bytes.
pub fn region(cfg: &[u8; PMP_ENTRIES], addr: &[u32; PMP_ENTRIES], i: usize) -> Option<(u64, u64)> {
    let a = addr[i] as u64;
    let (lo, hi) = match cfg[i] & CFG_A_MASK {
        CFG_TOR => (if i == 0 { 0 } else { (addr[i - 1] as u64) << 2 }, a << 2),
        CFG_NA4 => (a << 2, (a << 2) + 4),
        CFG_NAPOT => {
            let ones = addr[i].trailing_ones();
            let base = (a & !((1u64 << ones) - 1)) << 2;
            // all ones (32): the whole 34-bit physical space
            (base, (base + (8u64 << ones)).min(1u64 << 34))
        }
        _ => return None,
    };
    (lo < hi).then_some((lo, hi))
}

/// The guard entries for `stacks` (low address, length in bytes) into `out`: one locked NAPOT no-access entry over each
/// stack's lowest `GUARD` bytes, on the lowest free PMP entries. `cfg` and `addr` are the PMP as found. Returns how
/// many; refuses a layout it cannot protect.
pub fn plan(
    stacks: &[(u32, u32)],
    cfg: &[u8; PMP_ENTRIES],
    addr: &[u32; PMP_ENTRIES],
    out: &mut [Entry],
) -> Result<usize, PlanError> {
    if out.len() < stacks.len() {
        return Err(PlanError::Entries);
    }
    let mut next = 0;
    for (i, &(lo, len)) in stacks.iter().enumerate() {
        if !lo.is_multiple_of(GUARD) || len <= GUARD {
            return Err(PlanError::Layout(i));
        }
        for (j, &(lo2, len2)) in stacks.iter().enumerate() {
            if i != j && lo < lo2.saturating_add(len2) && lo2 < lo.saturating_add(len) {
                return Err(PlanError::Overlap(i));
            }
        }
        while next < PMP_ENTRIES && !entry_free(cfg, next) {
            next += 1;
        }
        if next == PMP_ENTRIES {
            return Err(PlanError::Entries);
        }
        let (g_lo, g_hi) = (lo as u64, lo as u64 + GUARD as u64);
        if (0..next).filter_map(|j| region(cfg, addr, j)).any(|(a, b)| a < g_hi && g_lo < b) {
            return Err(PlanError::Shadowed(i));
        }
        out[i] = Entry { index: next, pmpaddr: napot(lo, GUARD), base: lo, size: GUARD };
        next += 1;
    }
    Ok(stacks.len())
}

/// The pmpcfg word `w` (entries 4w..4w+3) with entry `i`'s byte set to `byte`.
pub const fn cfg_word_with(word: u32, i: usize, byte: u8) -> u32 {
    let shift = (i % 4) * 8;
    (word & !(0xFF << shift)) | ((byte as u32) << shift)
}

/// Which guard holds `addr` (a faulting access's mtval): its index in the plan.
pub fn guard_of(entries: &[Entry], addr: u32) -> Option<usize> {
    entries.iter().position(|e| addr >= e.base && addr - e.base < e.size)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREE: [u8; PMP_ENTRIES] = [0; PMP_ENTRIES];
    const NOADDR: [u32; PMP_ENTRIES] = [0; PMP_ENTRIES];

    #[test]
    fn napot_encodes_and_decodes() {
        assert_eq!(napot(0x4080_1000, 256), (0x4080_1000 >> 2) | 0x1F);
        for (base, size) in [(0x4080_1000u32, 256u32), (0x4086_0000, 8), (0x4080_0000, 0x1_0000)] {
            assert_eq!(napot_region(napot(base, size)), (base, size), "{base:#x} {size}");
        }
    }

    #[test]
    fn each_stack_gets_its_own_locked_no_access_entry() {
        let stacks = [(0x4080_2000, 0x500), (0x4080_2600, 0x400), (0x4080_3000, 0xD00)];
        let mut p = [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; 3];
        assert_eq!(plan(&stacks, &FREE, &NOADDR, &mut p), Ok(3));
        for (i, e) in p.iter().enumerate() {
            assert_eq!(e.index, i);
            assert_eq!((e.base, e.size), (stacks[i].0, GUARD));
            assert_eq!(napot_region(e.pmpaddr), (e.base, e.size));
        }
        assert_eq!(CFG_GUARD & 0x07, 0, "R, W and X clear");
        assert_eq!(CFG_GUARD & CFG_L, CFG_L, "locked: M-mode is checked");
        assert_eq!(guard_of(&p, 0x4080_2600 + 255), Some(1));
        assert_eq!(guard_of(&p, 0x4080_2600 + 256), None, "the usable stack");
        assert_eq!(guard_of(&p, 0x4080_2000 - 4), None);
    }

    #[test]
    fn entries_the_rom_left_in_use_are_skipped() {
        let mut cfg = FREE;
        cfg[0] = 0x9F; // locked NAPOT RWX
        cfg[2] = 0x08; // TOR, unlocked but active
        let mut p = [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; 2];
        plan(&[(0x4080_2000, 0x500), (0x4080_3000, 0x500)], &cfg, &NOADDR, &mut p).unwrap();
        // entry 1 is OFF but holds the bottom of entry 2's TOR range
        assert_eq!((p[0].index, p[1].index), (3, 4));
        assert!(!entry_free(&cfg, 1) && entry_free(&cfg, 3) && entry_free(&FREE, PMP_ENTRIES - 1));
        let mut full = [CFG_L; PMP_ENTRIES];
        full[15] = 0;
        assert_eq!(
            plan(&[(0x4080_2000, 0x500), (0x4080_3000, 0x500)], &full, &NOADDR, &mut p),
            Err(PlanError::Entries)
        );
        assert_eq!(
            plan(&[(0x4080_2000, 0x500), (0x4080_3000, 0x500)], &FREE, &NOADDR, &mut p[..1]),
            Err(PlanError::Entries)
        );
    }

    #[test]
    fn a_layout_the_guard_cannot_cover_is_refused() {
        let mut p = [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; 2];
        assert_eq!(plan(&[(0x4080_2010, 0x500)], &FREE, &NOADDR, &mut p), Err(PlanError::Layout(0)), "not 256-aligned");
        assert_eq!(
            plan(&[(0x4080_2000, GUARD)], &FREE, &NOADDR, &mut p),
            Err(PlanError::Layout(0)),
            "nothing usable above it"
        );
        assert_eq!(
            plan(&[(0x4080_2000, 0x500), (0x4080_2400, 0x400)], &FREE, &NOADDR, &mut p),
            Err(PlanError::Overlap(0)),
            "overlapping stacks"
        );
    }

    #[test]
    fn an_active_lower_entry_over_a_guard_refuses_the_plan() {
        let stacks = [(0x4080_2000, 0x500), (0x4080_3000, 0x500)];
        let mut p = [Entry { index: 0, pmpaddr: 0, base: 0, size: 0 }; 2];
        let mut cfg = FREE;
        let mut addr = NOADDR;
        // entry 0: unlocked NAPOT RWX over all of SRAM (0x4080_0000, 512 KB), below both guards' entries
        cfg[0] = 0x1F;
        addr[0] = napot(0x4080_0000, 0x8_0000);
        assert_eq!(plan(&stacks, &cfg, &addr, &mut p), Err(PlanError::Shadowed(0)));
        // TOR from entry 0's address up to entry 1's: covers the second guard only
        let mut cfg = FREE;
        let mut addr = NOADDR;
        addr[0] = 0x4080_2800 >> 2;
        cfg[1] = CFG_L | CFG_TOR | 0x07;
        addr[1] = 0x4080_4000 >> 2;
        assert_eq!(plan(&stacks, &cfg, &addr, &mut p), Err(PlanError::Shadowed(1)));
        // NA4 on the last word of a guard
        let mut cfg = FREE;
        let mut addr = NOADDR;
        cfg[0] = CFG_NA4 | 0x01;
        addr[0] = (0x4080_3000 + GUARD - 4) >> 2;
        assert_eq!(plan(&stacks, &cfg, &addr, &mut p), Err(PlanError::Shadowed(1)));
        // active entries elsewhere, or with a higher index than every guard, leave the plan alone
        let mut cfg = FREE;
        let mut addr = NOADDR;
        cfg[0] = 0x1F;
        addr[0] = napot(0x5000_0000, 0x4000);
        cfg[15] = 0x1F;
        addr[15] = u32::MAX; // all memory, but checked after the guards
        assert_eq!(plan(&stacks, &cfg, &addr, &mut p), Ok(2));
        assert_eq!((p[0].index, p[1].index), (1, 2));
    }

    #[test]
    fn regions_decode_each_address_mode() {
        let mut cfg = FREE;
        let mut addr = NOADDR;
        cfg[0] = CFG_TOR;
        addr[0] = 0x1000 >> 2;
        cfg[1] = CFG_TOR;
        addr[1] = 0x800 >> 2; // below entry 0's address: empty
        cfg[2] = CFG_NA4;
        addr[2] = 0x4080_0010 >> 2;
        cfg[3] = CFG_NAPOT;
        addr[3] = u32::MAX;
        addr[4] = 0x1234; // OFF
        assert_eq!(region(&cfg, &addr, 0), Some((0, 0x1000)));
        assert_eq!(region(&cfg, &addr, 1), None);
        assert_eq!(region(&cfg, &addr, 2), Some((0x4080_0010, 0x4080_0014)));
        assert_eq!(region(&cfg, &addr, 3), Some((0, 1u64 << 34)));
        assert_eq!(region(&cfg, &addr, 4), None);
    }

    #[test]
    fn cfg_bytes_land_in_their_word() {
        assert_eq!(cfg_word_with(0, 0, CFG_GUARD), 0x98);
        assert_eq!(cfg_word_with(0x1111_1111, 6, CFG_GUARD), 0x1198_1111);
        assert_eq!(cfg_word_with(0xFFFF_FFFF, 3, 0), 0x00FF_FFFF);
    }
}
