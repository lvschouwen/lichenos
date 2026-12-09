//! PMA manager logic (#612 checkpoint 2). Pure: encoding, decoding, the table the kernel wants and the checks that
//! decide whether it may be programmed.
//!
//! PMA binds M-mode as well as U, so a wrong entry can kill the kernel itself. The table is therefore additive: the
//! kernel adds explicit cacheable entries for L2MEM, flash and PSRAM, plus unlocked no-permission fences over the two unused
//! holes inside the whitelist, at indices below the ROM's whitelist (entry 15,
//! `0xc000001d` / `0x11ffffff` = NAPOT 0x4000_0000 + 256 MiB, RWX, cacheable) and leaves that one in place, so no
//! address the kernel already uses changes attributes. One more entry covers the uncached PSRAM alias read-only and
//! non-cacheable for M as well (#662): single-word stores through it corrupt data (#620), so a stray one traps instead.
//! Both harts program the same table (`core1_entries`); none of it changes the cacheability of a window the L2 cache
//! serves (`l2_sync_needed`), so programming it needs no L2 maintenance beyond the boot-time invalidate that
//! `psram::up` does before the first PSRAM map. Entries are never locked (L, bit 29, stays clear): the bench has
//! not yet shown whether a locked PMA fence traps or hangs.

pub const EN: u32 = 1;
pub const R: u32 = 1 << 4;
pub const W: u32 = 1 << 3;
pub const X: u32 = 1 << 2;
pub const RWX: u32 = R | W | X;
pub const LOCK: u32 = 1 << 29;
/// Bit 27: non-cacheable. Clear = cacheable.
pub const NONCACHEABLE: u32 = 1 << 27;
pub const MODE_SHIFT: u32 = 30;
pub const TOR: u32 = 1 << MODE_SHIFT;
pub const NAPOT: u32 = 3 << MODE_SHIFT;
pub const ENTRIES: usize = 16;
/// The ROM's whitelist entry.
pub const ROM_ENTRY: usize = 15;
pub const ROM_CFG: u32 = 0xC000_001D;
pub const ROM_ADDR: u32 = 0x11FF_FFFF;

pub const L2MEM_BASE: u32 = 0x4FF0_0000;
pub const L2MEM_LEN: u64 = 1 << 20;
pub const FLASH_BASE: u32 = 0x4000_0000;
pub const FLASH_LEN: u64 = 64 << 20;
pub const PSRAM_BASE: u32 = 0x4800_0000;
pub const PSRAM_LEN: u64 = 64 << 20;
/// The non-cacheable alias of a cached window is the same bytes this far up (SOC_NON_CACHEABLE_OFFSET_*).
pub const UNCACHED_OFFSET: u32 = 0x4000_0000;
pub const PSRAM_NC_BASE: u32 = PSRAM_BASE + UNCACHED_OFFSET;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Entry {
    pub cfg: u32,
    pub addr: u32,
}

pub const fn napot(base: u32, len: u64, attrs: u32) -> Entry {
    Entry { cfg: NAPOT | EN | attrs, addr: ((base as u64 | (len / 2 - 1)) >> 2) as u32 }
}

/// Holes inside the ROM whitelist that nothing uses: flash window end to PSRAM, and PSRAM end to the mask ROM.
pub const GAP1_BASE: u32 = 0x4400_0000;
pub const GAP1_LEN: u64 = 64 << 20;
pub const GAP2_BASE: u32 = 0x4C00_0000;
pub const GAP2_TOP: u32 = 0x4FC0_0000;
/// Valid, no permissions (a fence: access faults). Never locked.
pub const FENCE: u32 = EN;

/// The entries the kernel adds, as (index, entry): cacheable RWX for L2MEM, flash and PSRAM, unlocked
/// no-permission fences over the two unused holes (the second is a TOR pair: base holder, then top), and the
/// uncached PSRAM alias read-only and non-cacheable (the one write path to PSRAM is the cached alias, or DMA).
pub const fn kernel_entries() -> [(usize, Entry); 7] {
    [
        (0, napot(L2MEM_BASE, L2MEM_LEN, RWX)),
        (1, napot(FLASH_BASE, FLASH_LEN, RWX)),
        // The one broad PSRAM entry sits at index 7, after the reserved `KCOLD_INDEX`: the lowest matching entry wins,
        // so the R+X entry for the cold region (#793) installed later at index 2 beats it without rewriting any entry
        // the kernel is running under (L2MEM is entry 0). Nothing else overlaps cached PSRAM, so moving it up changes
        // no address's attributes.
        (PSRAM_INDEX, napot(PSRAM_BASE, PSRAM_LEN, RWX)),
        (3, napot(GAP1_BASE, GAP1_LEN, 0)),
        (4, Entry { cfg: FENCE, addr: GAP2_BASE >> 2 }),
        (5, Entry { cfg: TOR | FENCE, addr: GAP2_TOP >> 2 }),
        (6, napot(PSRAM_NC_BASE, PSRAM_LEN, R | NONCACHEABLE)),
    ]
}

/// The entry the cold region's R+X attributes are written to after the copy (#793): free in `kernel_entries`, below the
/// PSRAM entry (`PSRAM_INDEX`). One CSR write per hart; programmed on each hart that executes cold code.
pub const KCOLD_INDEX: usize = 2;
/// The broad cached PSRAM entry's index.
pub const PSRAM_INDEX: usize = 7;
const _: () = assert!(KCOLD_INDEX < PSRAM_INDEX && PSRAM_INDEX < ROM_ENTRY);

/// Core 1's table: the same as core 0's, so no address has different attributes depending on the hart. PMA CSRs are
/// per hart; core 1 programs these itself before it touches flash or PSRAM (#619 L6, W2-A).
pub const fn core1_entries() -> [(usize, Entry); 7] {
    kernel_entries()
}

/// The entry for the cold kernel code in PSRAM (#741 W1-b, #793): R+X and cacheable with no W for M, at base `base`, length
/// `len`. NAPOT can only encode a power-of-two `len` of at least 8 bytes at a `base` aligned to it; anything else would
/// silently decode to a different region, so it is refused (None).
///
/// Once installed (`kcold_lock`), M has no write path to the region (the uncached alias is read-only too, the cached one is
/// R+X): the code is copied in before the entry is written, followed by an L2 write-back and `fence.i` on each hart.
pub const fn kcold_entry(base: u32, len: u64) -> Option<Entry> {
    if len < 8 || !len.is_power_of_two() || !(base as u64).is_multiple_of(len) || base as u64 + len > 1 << 32 {
        return None;
    }
    Some(napot(base, len, R | X))
}

/// The one write that locks the cold region R+X on a hart: `(KCOLD_INDEX, entry)`. None when `kcold_entry` refuses it.
pub const fn kcold_lock(base: u32, len: u64) -> Option<(usize, Entry)> {
    match kcold_entry(base, len) {
        Some(e) => Some((KCOLD_INDEX, e)),
        None => None,
    }
}

/// The kernel's table with the cold entry added: what a hart holds after `kcold_lock` was written.
pub fn kernel_entries_with_kcold(base: u32, len: u64) -> Option<[(usize, Entry); 8]> {
    let (i, cold) = kcold_lock(base, len)?;
    let k = kernel_entries();
    Some(core::array::from_fn(|n| if n < 7 { k[n] } else { (i, cold) }))
}

/// The windows the L2 cache serves (flash and PSRAM, cached aliases); L2MEM itself is behind L1 only.
pub const L2_WINDOWS: [(u32, u64); 2] = [(FLASH_BASE, FLASH_LEN), (PSRAM_BASE, PSRAM_LEN)];
/// The resolution the table checks below probe at: the PSRAM MMU page, smaller than any entry the kernel writes.
pub const PROBE_STEP: u32 = 0x1_0000;

/// Does going from table `before` to `after` change the cacheability of any address the L2 cache serves? Then lines
/// cached under the old attributes would be stale, and the change needs a write-back and invalidate of that range.
pub fn l2_sync_needed(before: &[Entry; ENTRIES], after: &[Entry; ENTRIES]) -> bool {
    let cacheable = |t: &[Entry; ENTRIES], a: u32| lookup(t, a).map(|d| d.cacheable);
    L2_WINDOWS.iter().any(|&(base, len)| {
        (0..(len / PROBE_STEP as u64) as u32).any(|i| {
            let a = base + i * PROBE_STEP;
            cacheable(before, a) != cacheable(after, a)
        })
    })
}

/// The alias rule (#662) for PSRAM: M can write it through one path only. PSRAM is reachable at `PSRAM_BASE`
/// (cached) and `PSRAM_NC_BASE` (uncached); the uncached one must grant no W and be non-cacheable. No matching entry
/// counts as writable (the hardware default is not a rule). Uncached L2MEM has no PMA entry and is not covered.
pub fn alias_rule_ok(t: &[Entry; ENTRIES]) -> bool {
    (0..(PSRAM_LEN / PROBE_STEP as u64) as u32).all(|i| {
        let nc = PSRAM_NC_BASE + i * PROBE_STEP;
        lookup(t, nc).is_some_and(|d| d.perm & W == 0 && !d.cacheable)
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Decoded {
    pub lo: u64,
    pub hi: u64,
    pub perm: u32,
    pub cacheable: bool,
    pub locked: bool,
}

/// What an entry covers; None when it is OFF (valid bit clear or mode OFF) or an empty TOR.
pub fn decode(e: Entry, prev_addr: u32) -> Option<Decoded> {
    let (lo, hi) = match e.cfg >> MODE_SHIFT {
        1 => ((prev_addr as u64) << 2, (e.addr as u64) << 2),
        3 => {
            let ones = (!e.addr).trailing_zeros().min(31);
            let base = (((e.addr as u64) >> (ones + 1)) << (ones + 1)) << 2;
            (base, base + (1u64 << (ones + 3)))
        }
        _ => return None,
    };
    if e.cfg & EN == 0 || lo >= hi {
        return None;
    }
    Some(Decoded { lo, hi, perm: e.cfg & RWX, cacheable: e.cfg & NONCACHEABLE == 0, locked: e.cfg & LOCK != 0 })
}

/// The attributes at byte `a`: the lowest matching entry wins; None = no entry matches (hardware default applies).
pub fn lookup(t: &[Entry; ENTRIES], a: u32) -> Option<Decoded> {
    (0..ENTRIES).find_map(|i| {
        let d = decode(t[i], if i == 0 { 0 } else { t[i - 1].addr })?;
        ((a as u64) >= d.lo && (a as u64) < d.hi).then_some(d)
    })
}

/// Does entry 15 look like the ROM's whitelist (NAPOT 0x4000_0000 + 256 MiB, RWX, cacheable, unlocked)?
pub fn rom_anchor_ok(t: &[Entry; ENTRIES]) -> bool {
    matches!(decode(t[ROM_ENTRY], 0), Some(d)
        if d.lo == 0x4000_0000 && d.hi == 0x5000_0000 && d.perm == RWX && d.cacheable && !d.locked)
}

/// May the kernel program its entries? Its slots must be unlocked and OFF, and entry 15 must be the ROM's. Anything
/// else (a bootloader left its locked table) means the kernel does not touch PMA and reports instead.
pub fn programmable(t: &[Entry; ENTRIES]) -> bool {
    programmable_with(t, &kernel_entries())
}

/// The slot reserved for the cold region's lock (`KCOLD_INDEX`) must be unlocked and OFF too, or the later write would
/// not be the one write it is meant to be.
fn kcold_slot_free(t: &[Entry; ENTRIES]) -> bool {
    t[KCOLD_INDEX].cfg & (LOCK | EN) == 0 && t[KCOLD_INDEX].cfg >> MODE_SHIFT == 0
}

/// `programmable` for any entry list (core 1's table, W2-A).
pub fn programmable_with(t: &[Entry; ENTRIES], entries: &[(usize, Entry)]) -> bool {
    rom_anchor_ok(t)
        && kcold_slot_free(t)
        && entries.iter().all(|(i, _)| t[*i].cfg & (LOCK | EN) == 0 && t[*i].cfg >> MODE_SHIFT == 0)
}

/// `t` with `entries` written over it: what the hart's table is after programming.
pub fn applied(t: &[Entry; ENTRIES], entries: &[(usize, Entry)]) -> [Entry; ENTRIES] {
    let mut out = *t;
    for &(i, e) in entries {
        out[i] = e;
    }
    out
}

/// Core 1's PMA outcome (#659 W2-A); the values are smp.rs's `PMA_*` status words.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum Core1Pma {
    /// `core1_entries` written and every one read back.
    Ok = 1,
    /// The table was not the ROM's: left alone.
    NotRom = 2,
    /// Written, but an entry did not read back.
    Mismatch = 3,
}

/// The mask of `entries` that `t` holds as written (bit n = entries[n]).
pub fn readback_mask(t: &[Entry; ENTRIES], entries: &[(usize, Entry)]) -> u32 {
    entries.iter().enumerate().fold(0, |m, (n, &(i, e))| m | ((t[i] == e) as u32) << n)
}

/// Core 1's decision on the table it read before programming (review-662a L2: core 1's ROM state is read, not
/// assumed): None = program `core1_entries`, Some(NotRom) = leave it alone.
pub fn core1_plan(before: &[Entry; ENTRIES]) -> Option<Core1Pma> {
    (!programmable_with(before, &core1_entries())).then_some(Core1Pma::NotRom)
}

/// Core 1's outcome from the table it read back after programming.
pub fn core1_outcome(after: &[Entry; ENTRIES]) -> Core1Pma {
    let e = core1_entries();
    if readback_mask(after, &e) == (1 << e.len()) - 1 {
        Core1Pma::Ok
    } else {
        Core1Pma::Mismatch
    }
}

/// What core 1 saw before programming, for the `core1.pma` row: bit 31 = `core1_plan` would program, bits 0..15 =
/// the entries in use (valid or a mode set; the ROM's is entry 15 alone).
pub fn core1_seen(before: &[Entry; ENTRIES]) -> u32 {
    let in_use = |e: &Entry| e.cfg & EN != 0 || e.cfg >> MODE_SHIFT != 0;
    let used = before.iter().enumerate().fold(0, |m, (i, e)| m | (in_use(e) as u32) << i);
    ((core1_plan(before).is_none() as u32) << 31) | used
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rom_table() -> [Entry; ENTRIES] {
        let mut t = [Entry { cfg: NONCACHEABLE, addr: 0 }; ENTRIES];
        t[ROM_ENTRY] = Entry { cfg: ROM_CFG, addr: ROM_ADDR };
        t
    }

    #[test]
    fn rom_entry_decodes_to_the_whitelist() {
        let d = decode(Entry { cfg: ROM_CFG, addr: ROM_ADDR }, 0).unwrap();
        assert_eq!((d.lo, d.hi, d.perm, d.cacheable, d.locked), (0x4000_0000, 0x5000_0000, RWX, true, false));
        assert!(rom_anchor_ok(&rom_table()));
        assert!(programmable(&rom_table()));
    }

    #[test]
    fn rom_table_with_nc_off_entries_matches_nothing_else() {
        let t = rom_table();
        assert_eq!(lookup(&t, 0x3FFF_FFFF), None);
        assert_eq!(lookup(&t, 0x5000_0000), None);
        assert!(lookup(&t, 0x4FF7_0000).is_some());
    }

    #[test]
    fn kernel_entries_are_cacheable_rwx_and_never_locked() {
        for (_, e) in &kernel_entries()[..3] {
            assert_eq!(e.cfg & LOCK, 0);
            assert_eq!(e.cfg & NONCACHEABLE, 0);
            assert_eq!(e.cfg & RWX, RWX);
        }
        let d = decode(kernel_entries()[2].1, 0).unwrap();
        assert_eq!((d.lo, d.hi), (0x4800_0000, 0x4C00_0000));
        let d = decode(kernel_entries()[1].1, 0).unwrap();
        assert_eq!((d.lo, d.hi), (0x4000_0000, 0x4400_0000));
        let d = decode(kernel_entries()[0].1, 0).unwrap();
        assert_eq!((d.lo, d.hi), (0x4FF0_0000, 0x5000_0000));
    }

    /// Everything the kernel touches keeps its attributes: PMA applies to M-mode too.
    #[test]
    fn every_kernel_address_is_unchanged_by_the_plan() {
        let before = rom_table();
        let mut after = before;
        for (i, e) in kernel_entries() {
            after[i] = e;
        }
        let touched = [
            0x4FF0_0000, // the handoff page (BootInfo), #740
            0x4FF0_1000, // the kernel's load window, #740
            0x4FF1_0000,
            0x4FF4_0000,
            0x4FF7_0000,
            0x4FFB_FFFF,
            0x4FC0_0000,
            0x4FFF_FFFF, // L2MEM and ROM
            0x4000_0000,
            0x4300_0000,
            0x4800_0000,
            0x4BFF_FFFF, // flash, PSRAM windows
            0x5000_0000,
            0x500C_A01C,
            0x5010_8000,
            0x2080_0000,
            0x2000_0000,
            0x3FF1_0000,
            0x8FF7_0000, // outside
        ];
        for a in touched {
            let (b, n) = (lookup(&before, a), lookup(&after, a));
            assert_eq!(b.map(|d| (d.perm, d.cacheable)), n.map(|d| (d.perm, d.cacheable)), "{a:#x}");
        }
        // And the new entries do cover the three regions explicitly.
        for a in [0x4FF7_0000u32, 0x4000_0000, 0x4800_0000] {
            let i = (0..ENTRIES)
                .find(|&i| {
                    decode(after[i], if i == 0 { 0 } else { after[i - 1].addr })
                        .is_some_and(|d| (a as u64) >= d.lo && (a as u64) < d.hi)
                })
                .unwrap();
            assert!(i < 2 || i == PSRAM_INDEX, "{a:#x} matched entry {i}");
        }
    }

    #[test]
    fn fences_cover_only_the_two_unused_holes_and_never_lock() {
        let mut t = rom_table();
        for (i, e) in kernel_entries() {
            assert_eq!(e.cfg & LOCK, 0);
            t[i] = e;
        }
        for a in [0x4400_0000u32, 0x45AB_CDEF, 0x47FF_FFFF, 0x4C00_0000, 0x4E00_0000, 0x4FBF_FFFF] {
            assert_eq!(lookup(&t, a).map(|d| d.perm), Some(0), "{a:#x}");
        }
        // The edges next to them stay RWX and cacheable.
        for a in [0x43FF_FFFFu32, 0x4800_0000, 0x4BFF_FFFF, 0x4FC0_0000, 0x4FF7_0000] {
            let d = lookup(&t, a).unwrap();
            assert_eq!((d.perm, d.cacheable), (RWX, true), "{a:#x}");
        }
    }

    #[test]
    fn a_locked_or_foreign_table_is_not_programmed() {
        let mut t = rom_table();
        t[1].cfg = LOCK | NAPOT | EN | RWX;
        assert!(!programmable(&t));
        let mut t = rom_table();
        t[ROM_ENTRY].cfg |= LOCK;
        assert!(!programmable(&t));
        let mut t = rom_table();
        t[ROM_ENTRY] = Entry { cfg: LOCK | NAPOT | EN, addr: 0 };
        assert!(!rom_anchor_ok(&t));
    }

    fn programmed(entries: &[(usize, Entry)]) -> [Entry; ENTRIES] {
        applied(&rom_table(), entries)
    }

    /// #662: the uncached PSRAM alias is read-only and non-cacheable for M; the cached alias stays RWX.
    #[test]
    fn uncached_psram_is_read_only_for_m() {
        let t = programmed(&kernel_entries());
        for a in [0x8800_0000u32, 0x8954_0000, 0x8BFF_FFFC] {
            let d = lookup(&t, a).unwrap();
            assert_eq!((d.perm, d.cacheable, d.locked), (R, false, false), "{a:#x}");
        }
        for a in [0x4800_0000u32, 0x4BFF_FFFC] {
            assert_eq!(lookup(&t, a).map(|d| (d.perm, d.cacheable)), Some((RWX, true)), "{a:#x}");
        }
        // Next to it nothing changes: the flash alias below and the ROM/L2MEM aliases above keep the default.
        for a in [0x87FF_FFFCu32, 0x8C00_0000, 0x8FF7_0000] {
            assert_eq!(lookup(&t, a), None, "{a:#x}");
        }
    }

    /// The alias rule holds only with the kernel's entries: the ROM table leaves the uncached alias at the hardware
    /// default, which counts as writable.
    #[test]
    fn alias_rule_needs_the_uncached_entry() {
        assert!(!alias_rule_ok(&rom_table()));
        assert!(alias_rule_ok(&programmed(&kernel_entries())));
        let without: [(usize, Entry); 6] = core::array::from_fn(|i| kernel_entries()[i]);
        assert!(!alias_rule_ok(&programmed(&without)));
        // A writable or cacheable uncached entry breaks it too.
        for attrs in [R | W, R | X | W, R] {
            let mut e = kernel_entries();
            e[6].1 = napot(PSRAM_NC_BASE, PSRAM_LEN, attrs);
            assert!(!alias_rule_ok(&programmed(&e)), "{attrs:#x}");
        }
        // Covering only half the alias leaves the upper half writable.
        let mut e = kernel_entries();
        e[6].1 = napot(PSRAM_NC_BASE, PSRAM_LEN / 2, R | NONCACHEABLE);
        assert!(!alias_rule_ok(&programmed(&e)));
    }

    /// Core 1's table, judged against literal attributes rather than against core 0's function (review-662a L2: the
    /// old comparison of `core1_entries` with `kernel_entries` could not fail), and its decisions over tables that are
    /// not the ROM's.
    #[test]
    fn core1_programs_the_expected_attributes_or_refuses() {
        let t1 = applied(&rom_table(), &core1_entries());
        let at = |a: u32| lookup(&t1, a).map(|d| (d.perm, d.cacheable, d.locked));
        assert_eq!(at(0x4FF0_0000), Some((RWX, true, false)), "L2MEM");
        assert_eq!(at(0x4FFF_FFFC), Some((RWX, true, false)), "L2MEM end");
        assert_eq!(at(0x4000_0000), Some((RWX, true, false)), "flash");
        assert_eq!(at(0x4800_0000), Some((RWX, true, false)), "PSRAM cached");
        assert_eq!(at(0x4BFF_FFFC), Some((RWX, true, false)), "PSRAM cached end");
        assert_eq!(at(0x4400_0000), Some((0, true, false)), "gap 1 fenced");
        assert_eq!(at(0x4C00_0000), Some((0, true, false)), "gap 2 fenced");
        assert_eq!(at(0x4FBF_FFFC), Some((0, true, false)), "gap 2 end fenced");
        assert_eq!(at(0x8800_0000), Some((R, false, false)), "PSRAM uncached alias read-only");
        assert_eq!(at(0x4FC0_0000), Some((RWX, true, false)), "the ROM whitelist above gap 2");
        assert_eq!(at(0x6000_0000), None, "outside every entry");
        assert!(alias_rule_ok(&t1));

        // the ROM state: programmed, and read back whole
        assert_eq!(core1_plan(&rom_table()), None);
        assert_eq!(core1_outcome(&t1), Core1Pma::Ok);
        assert_eq!(core1_seen(&rom_table()), 1 << 31 | 1 << ROM_ENTRY);
        // not the ROM's: entry 15 different, a kernel slot used, a kernel slot locked
        let mut other = rom_table();
        other[ROM_ENTRY] = napot(0x4000_0000, 128 << 20, RWX);
        let mut used = rom_table();
        used[6] = napot(0x4FF0_0000, 0x1000, RWX);
        let mut locked = rom_table();
        locked[1].cfg |= LOCK;
        for t in [other, used, locked] {
            assert_eq!(core1_plan(&t), Some(Core1Pma::NotRom), "{t:x?}");
            assert_eq!(core1_seen(&t) >> 31, 0);
        }
        assert_eq!(core1_seen(&used) & 0xFFFF, 1 << 6 | 1 << ROM_ENTRY);
        // an entry that did not read back
        let mut bad = t1;
        bad[6].cfg |= W;
        assert_eq!(core1_outcome(&bad), Core1Pma::Mismatch);
        assert_eq!(readback_mask(&bad, &core1_entries()), 0x3F);
        assert_eq!(core1_outcome(&rom_table()), Core1Pma::Mismatch);
    }

    /// #647 item 3: programming the table changes no cacheability L2 serves, so neither hart needs L2 maintenance for
    /// it (core 1 programs its own while core 0 already has PSRAM live, W2-A). A change that does is detected.
    #[test]
    fn programming_needs_no_l2_sync_and_a_flip_is_detected() {
        let rom = rom_table();
        assert!(!l2_sync_needed(&rom, &programmed(&kernel_entries())));
        assert!(!l2_sync_needed(&rom, &programmed(&core1_entries())));
        let mut e = kernel_entries();
        e[2].1 = napot(PSRAM_BASE, PSRAM_LEN, RWX | NONCACHEABLE);
        assert!(l2_sync_needed(&rom, &programmed(&e)));
        // One noncacheable 64 KB page at the end of the flash window is enough (entry 0: the lowest match wins).
        let mut t = programmed(&kernel_entries());
        t[7] = t[0];
        t[0] = napot(0x43FF_0000, 0x1_0000, RWX | NONCACHEABLE);
        assert!(l2_sync_needed(&rom, &t));
        // Outside the L2 windows (the uncached alias itself) it is not an L2 matter.
        let mut t = programmed(&kernel_entries());
        t[7] = napot(0x8C00_0000, 0x1_0000, RWX | NONCACHEABLE);
        assert!(!l2_sync_needed(&programmed(&kernel_entries()), &t));
    }

    #[test]
    fn programmable_with_refuses_a_used_slot() {
        let mut t = rom_table();
        t[6] = napot(0x4FF0_0000, 0x1000, RWX);
        assert!(!programmable(&t));
        assert!(!programmable_with(&t, &core1_entries()));
        let five: [(usize, Entry); 6] = core::array::from_fn(|i| kernel_entries()[i]);
        assert!(programmable_with(&t, &five));
    }

    /// #743: owner-decided region (#741 O2: physical 0x240000, 256 KiB); the planned entry is R+X without W, the alias rule and
    /// L2 neutrality hold with it, and the prod table is pinned.
    const COLD_BASE: u32 = PSRAM_BASE + crate::palloc::KCOLD.0 as u32;
    const COLD_LEN: u64 = crate::palloc::KCOLD.1 as u64;

    #[test]
    fn kcold_is_read_execute_no_write_for_m() {
        let t = programmed(&kernel_entries_with_kcold(COLD_BASE, COLD_LEN).unwrap());
        let at = |a: u32| lookup(&t, a).map(|d| (d.perm, d.cacheable, d.locked));
        for a in [COLD_BASE, COLD_BASE + 0x2_0000, COLD_BASE + (COLD_LEN as u32) - 4] {
            assert_eq!(at(a), Some((R | X, true, false)), "{a:#x}");
        }
        // just past the region the cached PSRAM stays RWX
        assert_eq!(at(COLD_BASE + COLD_LEN as u32), Some((RWX, true, false)));
        assert_eq!(at(0x4FF0_0000), Some((RWX, true, false)), "L2MEM unchanged");
        assert_eq!(at(0x4400_0000), Some((0, true, false)), "fence unchanged");
        assert_eq!(kcold_entry(COLD_BASE, COLD_LEN).unwrap().cfg & (W | LOCK | NONCACHEABLE), 0);
    }

    #[test]
    fn kcold_keeps_the_alias_rule_and_needs_no_l2_sync() {
        let t = programmed(&kernel_entries_with_kcold(COLD_BASE, COLD_LEN).unwrap());
        assert!(alias_rule_ok(&t));
        assert!(!l2_sync_needed(&rom_table(), &t));
        assert!(!l2_sync_needed(&programmed(&kernel_entries()), &t));
        assert!(programmable_with(&rom_table(), &kernel_entries_with_kcold(COLD_BASE, COLD_LEN).unwrap()));
    }

    #[test]
    fn kcold_refuses_regions_napot_cannot_encode() {
        assert!(kcold_entry(COLD_BASE, COLD_LEN).is_some());
        // 256 KiB at a 128 KiB boundary would decode to 0x48200000..0x48280000
        assert_eq!(kcold_entry(PSRAM_BASE + 0x22_0000, 256 << 10), None);
        assert!(kcold_entry(PSRAM_BASE + 0x22_0000, 128 << 10).is_some());
        assert_eq!(kcold_entry(COLD_BASE, 3 << 16), None);
        assert_eq!(kcold_entry(COLD_BASE, 0), None);
        assert_eq!(kcold_entry(COLD_BASE, 4), None);
        assert_eq!(kernel_entries_with_kcold(PSRAM_BASE + 0x22_0000, 256 << 10), None);
        assert_eq!(kcold_entry(0x8000_0000, 1 << 32), None);
    }

    #[test]
    fn kcold_decodes_to_exactly_its_region_and_leaves_the_alias_alone() {
        let d = decode(kcold_entry(COLD_BASE, COLD_LEN).unwrap(), 0).unwrap();
        assert_eq!((d.lo, d.hi), (COLD_BASE as u64, COLD_BASE as u64 + COLD_LEN));
        let t = programmed(&kernel_entries_with_kcold(COLD_BASE, COLD_LEN).unwrap());
        for a in [COLD_BASE, COLD_BASE + COLD_LEN as u32 - 4] {
            let d = lookup(&t, a + UNCACHED_OFFSET).unwrap();
            assert_eq!((d.perm, d.cacheable), (R, false), "{a:#x}");
        }
    }

    /// The prod table must not change until the entry is installed on purpose: this pins every literal word.
    #[test]
    fn prod_kernel_entries_are_pinned_without_kcold() {
        let want: [(usize, u32, u32); 7] = [
            (0, 0xC000_001D, 0x13FD_FFFF),
            (1, 0xC000_001D, 0x107F_FFFF),
            (PSRAM_INDEX, 0xC000_001D, 0x127F_FFFF),
            (3, 0xC000_0001, 0x117F_FFFF),
            (4, 0x0000_0001, 0x1300_0000),
            (5, 0x4000_0001, 0x13F0_0000),
            (6, 0xC800_0011, 0x227F_FFFF),
        ];
        for ((i, e), (wi, cfg, addr)) in kernel_entries().into_iter().zip(want) {
            assert_eq!((i, e.cfg, e.addr), (wi, cfg, addr), "entry {i}");
        }
        assert_eq!(core1_entries(), kernel_entries());
    }

    /// #793: the cold region's lock is one write to a reserved slot below the broad PSRAM entry, and the layout is pinned.
    #[test]
    fn the_kcold_slot_is_reserved_below_the_psram_entry_and_the_lock_is_one_write() {
        assert!(kernel_entries().iter().all(|&(i, _)| i != KCOLD_INDEX), "the kernel never writes the reserved slot");
        assert_eq!(kernel_entries().map(|(i, _)| i), [0, 1, 7, 3, 4, 5, 6]);
        let (i, e) = kcold_lock(COLD_BASE, COLD_LEN).unwrap();
        assert_eq!(i, KCOLD_INDEX);
        // literal words: R+X, enabled, NAPOT, 256 KiB at 0x48240000
        assert_eq!((e.cfg, e.addr), (NAPOT | EN | R | X, ((COLD_BASE as u64 | (COLD_LEN / 2 - 1)) >> 2) as u32));
        // a hart that holds only kernel_entries, then takes the lock: exactly one entry differs, and it is the reserved one
        let before = programmed(&kernel_entries());
        let mut after = before;
        after[i] = e;
        assert_eq!(
            core::array::from_fn::<bool, ENTRIES, _>(|n| before[n] != after[n]),
            core::array::from_fn(|n| n == KCOLD_INDEX)
        );
        // ... and it wins over the PSRAM entry only inside the region
        let at = |t: &[Entry; ENTRIES], a: u32| lookup(t, a).map(|d| d.perm);
        assert_eq!(at(&before, COLD_BASE), Some(RWX));
        assert_eq!(at(&after, COLD_BASE), Some(R | X));
        assert_eq!(at(&after, COLD_BASE - 4), Some(RWX));
        assert_eq!(at(&after, COLD_BASE + COLD_LEN as u32), Some(RWX));
        // the slot must be free before the kernel programs, or the table is not the ROM's
        let mut used = rom_table();
        used[KCOLD_INDEX] = napot(0x4FF0_0000, 0x1000, RWX);
        assert!(!programmable(&used));
        assert!(!programmable_with(&used, &core1_entries()));
    }
}
