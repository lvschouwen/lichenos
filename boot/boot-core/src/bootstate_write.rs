//! The bootstate writer (#665): the kernel's half of `bootstate`. Feature `writer`, which only the kernel enables; the
//! stage never gets a `FlashWrite` and stays flash-read-only (boot/check.sh guards its dependency tree).
//!
//! Two operations, both safe against power loss at any point:
//! - `burn_attempt`: program the next attempt bit of the current record (one byte, 1 -> 0, no erase). The bitmap is
//!   outside the CRC, so the record stays valid whether the bit made it or not.
//! - `update`: a new record at seq + 1 in the sector the reader did NOT pick (the older one, or A when neither is
//!   valid). Order: erase, verify erased; program bytes 0..32 and the bitmap units that hold a carried attempt bit
//!   (an all-erased unit is not programmed), verify; program the unit 32..48 (slot 1's last four bytes, the CRC, the
//!   erased gap) as one program, last; verify that the reader now picks the new record. No 16-byte unit is
//!   programmed twice in an update (#698), so a NOR part with on-die ECC takes the record as well.
//!
//! Why a cut leaves the previous record standing (host-tested op by op, `tests::every_cut_point`):
//! - The picked sector is never erased or programmed by `update`, and `burn_attempt` only clears one bitmap bit there.
//! - Until the last program starts, the target's CRC field is erased (0xFFFF_FFFF), and `Record::parse` refuses that
//!   value outright, so no partial erase or partial field program can parse, whatever the field bytes hold. The writer
//!   never produces a record whose CRC is 0xFFFF_FFFF (it skips that seq).
//! - A program only clears bits, so a partial last program reads as the CRC with some 1 bits still set and bytes
//!   32..36 with some bits not yet cleared. Bytes 0..32 and the bitmap are complete and read back by then. A torn
//!   last unit parses only when its CRC matches its own partial field bytes: the same 2^-32 chance as a garbled
//!   record, whichever order the part lands the bits in (the cut tests tear in ascending byte order, so they see the
//!   fields whole before any CRC bit).
//! - Residual: a torn erase of the target can leave its OLD record (seq - 1, older than the picked one) intact or
//!   garbled; intact it still loses to the newer seq, garbled it fails the CRC (2^-32 chance of a collision).
use crate::bootinfo::{self, BootInfo};
use crate::bootstate::{pick, Reason, Record, SlotRecord, State, BITMAP_LEN, BITMAP_OFF, CRC_END, RECORD_LEN, SECTOR};
use crate::crc::crc32_le;
use crate::flash::{FlashError, FlashRead};
use crate::layout::{BOOTSTATE, LAYOUT_ID};

/// The program unit of NOR parts with on-die ECC (#665 review L4, #698).
const UNIT: usize = 16;
/// The start of the unit that holds the CRC (32..48: slot 1's last four bytes, the CRC, the gap).
const CRC_UNIT: usize = CRC_END / UNIT * UNIT;
const _: () = assert!(CRC_UNIT == 32 && CRC_END + 4 <= BITMAP_OFF && BITMAP_OFF.is_multiple_of(UNIT));

/// Erase and program for the bootstate driver. NOR semantics: an erase sets a 4 KB sector to 0xFF; a program can only
/// clear bits (each byte becomes old & new).
pub trait FlashWrite: FlashRead {
    /// Erase the sector that starts at `offset` (4 KB aligned).
    fn erase_sector(&mut self, offset: u32) -> Result<(), FlashError>;
    /// Program `data` at `offset`. Any length inside one sector; the implementation splits at its page boundaries.
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteError {
    /// The driver refused the range, timed out or lost the flash.
    Flash,
    /// A read-back did not show what was just written.
    Verify,
    /// `burn_attempt` needs a valid current record.
    NoRecord,
    /// The current record's seq is not the one the caller expected (BootInfo's).
    Stale,
    /// All 256 attempt bits are used.
    BitmapFull,
    /// BAD with a reason that never marks BAD (`Reason::marks_bad`: NONE, FLASH, UNCONFIRMED); `parse` would refuse it.
    NotBad,
}

impl From<FlashError> for WriteError {
    fn from(_: FlashError) -> Self {
        WriteError::Flash
    }
}

/// What the reader sees now: the picked record and its sector, plus that sector's raw bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Current {
    pub rec: Option<Record>,
    /// The sector `rec` came from (0 = A, 1 = B); 0 without a record.
    pub sector: u8,
    pub raw: [u8; RECORD_LEN],
}

/// The flash offset of bootstate sector `s` (0 = A at 0x9000, 1 = B at 0xA000).
pub const fn sector_offset(s: u8) -> u32 {
    BOOTSTATE.offset + (s as u32 & 1) * SECTOR
}

/// Read both sectors and pick, for a write: any failed read is `Err(Flash)` (review-665 M3). The writer must not
/// act on a partial view: with the newest record unreadable for a moment, the older record would look current and the
/// next update would overwrite the newest one (a confirmed GOOD) with a successor of the older.
pub fn read_current<F: FlashRead>(f: &mut F) -> Result<Current, WriteError> {
    let mut raw = [[0u8; RECORD_LEN]; 2];
    for (s, r) in raw.iter_mut().enumerate() {
        f.read(sector_offset(s as u8), r)?;
    }
    Ok(current_of(raw))
}

/// What the stage sees: a sector whose read fails counts as erased (review-665 L3). For display and checks only;
/// never the base of a write (`read_current`).
pub fn read_view<F: FlashRead>(f: &mut F) -> Current {
    let mut raw = [[0u8; RECORD_LEN]; 2];
    for (s, r) in raw.iter_mut().enumerate() {
        if f.read(sector_offset(s as u8), r).is_err() {
            r.fill(0xFF);
        }
    }
    current_of(raw)
}

fn current_of(raw: [[u8; RECORD_LEN]; 2]) -> Current {
    match pick(&raw[0], &raw[1]) {
        Some((rec, s)) => Current { rec: Some(rec), sector: s, raw: raw[s as usize] },
        None => Current { rec: None, sector: 0, raw: raw[0] },
    }
}

/// Burn the next attempt bit of the current record, which must have seq `expect_seq`. Returns the attempts now used.
pub fn burn_attempt<F: FlashWrite>(f: &mut F, expect_seq: u32) -> Result<u32, WriteError> {
    let cur = read_current(f)?;
    let rec = cur.rec.ok_or(WriteError::NoRecord)?;
    if rec.seq != expect_seq {
        return Err(WriteError::Stale);
    }
    let (i, v) = crate::bootstate::next_attempt(&cur.raw).ok_or(WriteError::BitmapFull)?;
    let at = sector_offset(cur.sector) + i as u32;
    f.program(at, &[v])?;
    let mut back = [0u8; 1];
    f.read(at, &mut back)?;
    let after = read_current(f)?;
    match after.rec {
        Some(r) if back[0] == v && after.sector == cur.sector && r.seq == rec.seq && r.attempts == rec.attempts + 1 => {
            Ok(r.attempts)
        }
        _ => Err(WriteError::Verify),
    }
}

/// A change to the bootstate. Slots are 0 (kernel_a) or 1 (kernel_b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The slot confirmed: GOOD, bound to its sha256[0..8], and preferred from now on. The attempt count restarts.
    Good { slot: u8, sha8: [u8; 8] },
    /// The slot failed: BAD with the reason (SHA, HEADER, SEGMENT, ERASED: corrupt; ATTEMPTS: runtime). The
    /// preference stays and the attempt count is carried over, at least `min_attempts`, so a running trial of the
    /// other slot keeps its count: the new seq also resets the LP_STORE backstop, so the caller passes what that
    /// counted (BootInfo attempts + 1 on a trial boot). `sha8` binds the image that failed (BootInfo's
    /// `skipped_sha8`, review-665 M1); `None` keeps the recorded binding (no claim was read).
    Bad { slot: u8, reason: Reason, sha8: Option<[u8; 8]>, min_attempts: u32 },
    /// A new image to try: TRIAL, bound to its sha, preferred, attempts from 0 (the installer's step, #615 rule 1).
    Trial { slot: u8, sha8: [u8; 8] },
}

/// The record `change` makes of `base` (seq not yet assigned), or `None` when `base` already says it (no write).
pub fn apply(base: Option<&Record>, change: Change) -> Option<Record> {
    let empty = SlotRecord { state: State::Empty, bad_reason: Reason::None, sha8: [0; 8] };
    let mut r = base.copied().unwrap_or(Record { seq: 0, preferred: 0, slots: [empty; 2], attempts: 0 });
    match change {
        Change::Good { slot, sha8 } => {
            let s = (slot & 1) as usize;
            r.slots[s] = SlotRecord { state: State::Good, bad_reason: Reason::None, sha8 };
            r.preferred = slot & 1;
            r.attempts = 0;
        }
        Change::Bad { slot, reason, sha8, min_attempts } => {
            let s = &mut r.slots[(slot & 1) as usize];
            s.state = State::Bad;
            s.bad_reason = reason;
            s.sha8 = sha8.unwrap_or(s.sha8);
            r.attempts = r.attempts.max(min_attempts);
        }
        Change::Trial { slot, sha8 } => {
            r.slots[(slot & 1) as usize] = SlotRecord { state: State::Trial, bad_reason: Reason::None, sha8 };
            r.preferred = slot & 1;
            r.attempts = 0;
        }
    }
    match base {
        Some(b) if b.slots == r.slots && b.preferred == r.preferred && b.attempts == r.attempts => None,
        _ => Some(r),
    }
}

/// The bitmap that reads back as `n` attempts (lowest bits first, as `next_attempt` burns them).
pub fn bitmap_for(n: u32) -> [u8; BITMAP_LEN] {
    let mut b = [0xFFu8; BITMAP_LEN];
    let mut left = n.min(BITMAP_LEN as u32 * 8);
    for x in b.iter_mut() {
        let k = left.min(8);
        *x = if k == 8 { 0 } else { 0xFF << k };
        left -= k;
    }
    b
}

/// The bytes for `rec` at the first seq after `prev` whose CRC is not 0xFFFF_FFFF (which `parse` refuses, so an
/// erased CRC field can never look valid). The attempt bitmap holds `rec.attempts`.
pub fn record_bytes(rec: &Record, prev: u32) -> (Record, [u8; RECORD_LEN]) {
    let mut r = *rec;
    r.seq = prev.wrapping_add(1);
    loop {
        let mut b = r.to_bytes();
        if crc32_le(u32::MAX, &b[..CRC_END]) != u32::MAX {
            b[BITMAP_OFF..].copy_from_slice(&bitmap_for(r.attempts));
            return (r, b);
        }
        r.seq = r.seq.wrapping_add(1);
    }
}

/// Apply `change` and write the result to the older sector, the CRC's unit last. `Ok(None)` when nothing had to change.
pub fn update<F: FlashWrite>(f: &mut F, change: Change) -> Result<Option<Record>, WriteError> {
    if let Change::Bad { reason, .. } = change {
        if !reason.marks_bad() {
            return Err(WriteError::NotBad);
        }
    }
    let cur = read_current(f)?;
    let Some(next) = apply(cur.rec.as_ref(), change) else { return Ok(None) };
    let target = if cur.rec.is_some() { cur.sector ^ 1 } else { 0 };
    let (want, bytes) = record_bytes(&next, cur.rec.map_or(0, |r| r.seq));
    let off = sector_offset(target);
    let mut back = [0u8; RECORD_LEN];

    f.erase_sector(off)?;
    f.read(off, &mut back)?;
    if back.iter().any(|&x| x != 0xFF) {
        return Err(WriteError::Verify);
    }
    // Each 16-byte unit is programmed at most once (#698): bytes 0..32, then the bitmap's units that hold a burnt bit,
    // and last the unit with the CRC (fields 32..36, the CRC, the erased gap) in one program. Until that one lands
    // the CRC field reads 0xFFFF_FFFF (refused).
    f.program(off, &bytes[..CRC_UNIT])?;
    for (k, unit) in bytes[BITMAP_OFF..].chunks(UNIT).enumerate() {
        if unit.iter().any(|&x| x != 0xFF) {
            f.program(off + (BITMAP_OFF + k * UNIT) as u32, unit)?;
        }
    }
    f.read(off, &mut back)?;
    if back[..CRC_UNIT] != bytes[..CRC_UNIT] || back[BITMAP_OFF..] != bytes[BITMAP_OFF..] {
        return Err(WriteError::Verify);
    }
    f.program(off + CRC_UNIT as u32, &bytes[CRC_UNIT..BITMAP_OFF])?;
    let after = read_current(f)?;
    if after.rec != Some(want) || after.sector != target || after.raw != bytes {
        return Err(WriteError::Verify);
    }
    Ok(Some(want))
}

/// The BAD the kernel writes for the slot BootInfo says the stage skipped, or `None` when there is nothing to mark:
/// no skip, a skip that is not the other slot, or a reason that does not mark BAD (`Reason::marks_bad`: never for a
/// flash read error, an unconfirmed slot or no reason). On a trial boot the count carries this boot's attempt.
///
/// #740 migration order (docs/v3-memory-map.md): the stage first. A kernel linked for the #740 window that lands in a
/// slot under a pre-#740 stage is refused there (`Reason::Segment`), and the kernel the stage falls back to marks that
/// slot BAD here; it stays refused until it is redeployed, after the stage update.
pub fn skipped_bad(info: &BootInfo) -> Option<Change> {
    if info.skipped_slot > 1 || info.skipped_slot == info.slot {
        return None;
    }
    let reason = Reason::from_u8(info.skip_reason).filter(|r| r.marks_bad())?;
    let trial = info.flags & bootinfo::FLAG_TRIAL != 0;
    Some(Change::Bad {
        slot: info.skipped_slot,
        reason,
        sha8: Some(info.skipped_sha8).filter(|s| *s != [0; 8]),
        min_attempts: if trial { info.attempts as u32 + 1 } else { 0 },
    })
}

/// What `confirm` did with the bootstate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Good {
    /// A SAFE or crash-loop (FLAG_CRASH) boot never marks its slot GOOD, but a healthy one clears the backstop like any
    /// other confirmed boot (#681: those boots must not count as unconfirmed jumps and push the slot aside).
    Safe,
    /// No BootInfo (load-ram): the stage did not boot this kernel, so neither its bootstate nor its LP_STORE13
    /// backstop is touched (review-659-2d M3).
    NoBootInfo,
    /// A foreign flash layout (layout_id 0): no bootstate write, the backstop is still cleared.
    NoWrite,
    Wrote(Record),
    Already,
    Failed(WriteError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirm {
    pub good: Good,
    pub backstop_cleared: bool,
}

/// Confirm a stable boot (#615 contract, review-615b C3): the booted slot GOOD when the layout is v3, then the LP_STORE
/// backstop cleared through `clear_backstop` (it writes `select::BACKSTOP_CONFIRMED` and says whether that read back),
/// on every stage boot that is not SAFE, UNKNOWN and foreign layouts included; never without a BootInfo (load-ram:
/// the backstop belongs to the stage and the kernel was not booted by it). The clear comes after the write and is
/// skipped when the write failed, so a kernel that cannot record GOOD keeps counting toward the stage's fallback.
/// `flash` is `None` when the driver handle could not be taken.
///
/// GOOD also makes the booted slot preferred, even when it booted as a fallback (the preferred slot was skipped, for
/// example UNCONFIRMED after its unconfirmed jumps ran out; review-665 L6, kept on purpose): the slot that just proved
/// itself stable for 10 s is the one to boot first, while the passed-over slot keeps its recorded state (a GOOD slot is
/// never rolled back automatically) and stays the fallback.
pub fn confirm<F: FlashWrite>(
    flash: Option<&mut F>,
    info: Option<&BootInfo>,
    clear_backstop: impl FnOnce() -> bool,
) -> Confirm {
    let Some(info) = info else { return Confirm { good: Good::NoBootInfo, backstop_cleared: false } };
    // A crash-loop boot (#681) marks nothing GOOD either: the preferred slot, and with it the stage's reference for
    // the run, stays put until a stable boot clears the count.
    if info.flags & (bootinfo::FLAG_SAFE | bootinfo::FLAG_CRASH) != 0 {
        return Confirm { good: Good::Safe, backstop_cleared: clear_backstop() };
    }
    let good = if info.layout_id == LAYOUT_ID { write_good(flash, info) } else { Good::NoWrite };
    let backstop_cleared = !matches!(good, Good::Failed(_)) && clear_backstop();
    Confirm { good, backstop_cleared }
}

/// The kernel's 10 s confirm (#682): `confirm`, where a `degraded` boot (the gate started no apps) counts as SAFE:
/// no GOOD for a slot whose apps never ran, the backstop still cleared. The kernel's `confirm_good` and the composed
/// crash-loop model (tests/crash_loop.rs) both call this, so neither keeps its own copy of the rule (review-681 L4).
pub fn confirm_boot<F: FlashWrite>(
    flash: Option<&mut F>,
    info: Option<&BootInfo>,
    degraded: bool,
    clear_backstop: impl FnOnce() -> bool,
) -> Confirm {
    let mut info = info.copied();
    if let Some(i) = info.as_mut().filter(|_| degraded) {
        i.flags |= bootinfo::FLAG_SAFE;
    }
    confirm(flash, info.as_ref(), clear_backstop)
}

/// At stable (`STABLE_MS` healthy, #681 K2): a crash-loop boot that ran its apps (FLAG_CRASH, not SAFE, not
/// `degraded`) is the slot the policy recovered to, typically the other slot from count 6. Its 10 s confirm wrote no
/// GOOD (`confirm`: the run's reference stays put while the run lasts); now that it is over, GOOD + preferred, so the
/// next reset boots this slot rather than the one that crashed. None when there is nothing to write: no BootInfo, not
/// such a boot, or a foreign layout.
pub fn stable<F: FlashWrite>(flash: Option<&mut F>, info: Option<&BootInfo>, degraded: bool) -> Option<Good> {
    let i = info?;
    let recovered = i.flags & bootinfo::FLAG_CRASH != 0 && i.flags & bootinfo::FLAG_SAFE == 0 && !degraded;
    if !recovered || i.layout_id != LAYOUT_ID {
        return None;
    }
    Some(write_good(flash, i))
}

/// The booted slot GOOD + preferred, bound to its sha256[0..8].
fn write_good<F: FlashWrite>(flash: Option<&mut F>, i: &BootInfo) -> Good {
    let mut sha8 = [0u8; 8];
    sha8.copy_from_slice(&i.sha256[..8]);
    match flash.map(|f| update(f, Change::Good { slot: i.slot & 1, sha8 })) {
        Some(Ok(Some(r))) => Good::Wrote(r),
        Some(Ok(None)) => Good::Already,
        Some(Err(e)) => Good::Failed(e),
        None => Good::Failed(WriteError::Flash),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstate::{next_attempt, tests::rec};
    use proptest::prelude::*;
    use std::vec::Vec;

    const BASE: u32 = BOOTSTATE.offset;
    const LEN: usize = 2 * SECTOR as usize;

    /// A NOR flash over the bootstate partition that loses power after `budget` byte operations. The op at the cut
    /// lands partly: a torn erase sets some bits toward 1 (`mask`), a torn program clears only some of its bits.
    /// Every later operation fails and changes nothing, as after a power cut.
    struct Nor {
        mem: Vec<u8>,
        ops: usize,
        budget: Option<usize>,
        mask: u8,
        dead: bool,
        /// Every program call as (offset, data), for the unit-sequence test.
        progs: Vec<(u32, Vec<u8>)>,
    }

    impl Nor {
        fn new(a: &[u8; RECORD_LEN], b: &[u8; RECORD_LEN]) -> Nor {
            let mut mem = std::vec![0xFFu8; LEN];
            mem[..RECORD_LEN].copy_from_slice(a);
            mem[SECTOR as usize..SECTOR as usize + RECORD_LEN].copy_from_slice(b);
            Nor { mem, ops: 0, budget: None, mask: 0, dead: false, progs: Vec::new() }
        }
        /// One byte operation: Ok(true) = complete, Ok(false) = the torn op (apply partly), Err = no power.
        fn step(&mut self) -> Result<bool, FlashError> {
            if self.dead {
                return Err(FlashError);
            }
            self.ops += 1;
            match self.budget {
                Some(n) if self.ops > n => {
                    self.dead = true;
                    Ok(false)
                }
                _ => Ok(true),
            }
        }
        fn idx(offset: u32, len: usize) -> Result<usize, FlashError> {
            let i = offset.checked_sub(BASE).ok_or(FlashError)? as usize;
            if i + len > LEN {
                return Err(FlashError);
            }
            Ok(i)
        }
        fn sector(&self, s: usize) -> [u8; RECORD_LEN] {
            self.mem[s * SECTOR as usize..s * SECTOR as usize + RECORD_LEN].try_into().unwrap()
        }
    }

    impl FlashRead for Nor {
        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
            let i = Nor::idx(offset, buf.len())?;
            buf.copy_from_slice(&self.mem[i..i + buf.len()]);
            Ok(())
        }
    }

    impl FlashWrite for Nor {
        fn erase_sector(&mut self, offset: u32) -> Result<(), FlashError> {
            assert_eq!(offset % SECTOR, 0, "erase must be sector aligned");
            let i = Nor::idx(offset, SECTOR as usize)?;
            let whole = self.step()?;
            for x in &mut self.mem[i..i + SECTOR as usize] {
                *x = if whole { 0xFF } else { *x | self.mask };
            }
            if whole {
                Ok(())
            } else {
                Err(FlashError)
            }
        }
        fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
            let i = Nor::idx(offset, data.len())?;
            self.progs.push((offset, data.to_vec()));
            for (k, &v) in data.iter().enumerate() {
                let old = self.mem[i + k];
                let whole = self.step()?;
                // complete: old & v; torn: the bits it should clear, minus those `mask` keeps at 1
                self.mem[i + k] = if whole { old & v } else { (old & v) | (self.mask & old) };
                if !whole {
                    return Err(FlashError);
                }
            }
            Ok(())
        }
    }

    fn two_records(seq: u32, attempts: u32) -> ([u8; RECORD_LEN], [u8; RECORD_LEN], Record) {
        let mut older = rec(seq.wrapping_sub(1), 0, State::Good, State::Empty);
        older.attempts = 0;
        let mut cur = rec(seq, 1, State::Good, State::Trial);
        cur.attempts = attempts;
        let (_, a) = record_bytes(&older, seq.wrapping_sub(2));
        let mut b = cur.to_bytes();
        b[BITMAP_OFF..].copy_from_slice(&bitmap_for(attempts));
        (a, b, cur)
    }

    fn pick_of(n: &Nor) -> Option<(Record, u8)> {
        pick(&n.sector(0), &n.sector(1))
    }

    /// Run `op` once uncut to count its byte ops, then cut it at every op with each mask and check what the reader sees.
    fn every_cut(a: [u8; RECORD_LEN], b: [u8; RECORD_LEN], masks: &[u8], op: impl Fn(&mut Nor) -> bool) {
        let mut full = Nor::new(&a, &b);
        assert!(op(&mut full), "the uncut write must succeed");
        let new = pick_of(&full).unwrap();
        let prev = pick_of(&Nor::new(&a, &b));
        for cut in 0..full.ops {
            for &mask in masks {
                let mut n = Nor::new(&a, &b);
                n.budget = Some(cut);
                n.mask = mask;
                assert!(!op(&mut n), "a cut write must report failure (cut {cut})");
                check_cut(&n, prev, new, cut, mask);
            }
        }
    }

    /// The reader sees exactly the previous record or exactly the new one; the new one only once its CRC is whole.
    fn check_cut(n: &Nor, prev: Option<(Record, u8)>, new: (Record, u8), cut: usize, mask: u8) {
        let got = pick_of(n);
        let crc_whole = {
            let s = new.1 as usize;
            let want = new.0.to_bytes();
            n.sector(s)[CRC_END..CRC_END + 4] == want[CRC_END..CRC_END + 4]
        };
        let burn = prev.is_some_and(|p| p.1 == new.1 && p.0.seq == new.0.seq);
        let ok = match prev {
            // a burn: same record, attempts either before or after the bit
            Some(p) if burn => matches!(got, Some((r, s)) if s == p.1 && r.seq == p.0.seq
                && (r.attempts == p.0.attempts || r.attempts == new.0.attempts)),
            _ => got == prev || (got == Some(new) && crc_whole),
        };
        assert!(ok, "cut {cut} mask {mask:#04x}: got {got:?}, prev {prev:?}, new {new:?}");
    }

    const MASKS: [u8; 5] = [0x00, 0xFF, 0x0F, 0xA5, 0x80];

    #[test]
    fn every_cut_point_of_an_update_leaves_a_valid_record() {
        let changes = [
            Change::Good { slot: 1, sha8: [0xB1; 8] },
            Change::Bad { slot: 1, reason: Reason::Attempts, sha8: None, min_attempts: 0 },
            Change::Bad { slot: 0, reason: Reason::Sha, sha8: None, min_attempts: 0 },
            Change::Trial { slot: 0, sha8: [0x77; 8] },
        ];
        for attempts in [0, 2, 9] {
            let (a, b, _) = two_records(40, attempts);
            for c in changes {
                every_cut(a, b, &MASKS, |n| update(n, c).is_ok());
                every_cut(b, a, &MASKS, |n| update(n, c).is_ok());
            }
        }
    }

    /// The first write ever (the badge today: nothing valid in A or B) and a write next to a garbage sector.
    #[test]
    fn every_cut_point_of_a_first_write_leaves_nothing_or_the_new_record() {
        let blank = [0xFFu8; RECORD_LEN];
        let mut garbage = [0x5Au8; RECORD_LEN];
        garbage[..4].copy_from_slice(b"LBS1");
        let (_, valid, _) = two_records(7, 1);
        let starts = [(blank, blank), (garbage, blank), (blank, garbage), (garbage, valid), (valid, garbage)];
        for (a, b) in starts {
            for c in [
                Change::Trial { slot: 1, sha8: [4; 8] },
                Change::Bad { slot: 0, reason: Reason::Header, sha8: Some([0xC4; 8]), min_attempts: 4 },
            ] {
                every_cut(a, b, &MASKS, |n| update(n, c).is_ok());
            }
        }
    }

    /// #698: an update programs no 16-byte unit twice (on-die-ECC NOR programs whole units, and a second program
    /// into one breaks its ECC) and never programs bytes that are all erased (0xFF), whatever the carried bitmap.
    #[test]
    fn an_update_programs_each_unit_once_and_never_an_erased_one() {
        const UNIT: u32 = 16;
        let blank = [0xFFu8; RECORD_LEN];
        for attempts in [0, 1, 2, 9, 128, 200] {
            let (a, b, _) = two_records(40, attempts);
            for (a, b) in [(a, b), (b, a), (blank, blank)] {
                let changes = [
                    Change::Good { slot: 1, sha8: [0xB1; 8] },
                    Change::Bad { slot: 0, reason: Reason::Sha, sha8: None, min_attempts: attempts },
                    Change::Trial { slot: 0, sha8: [0x77; 8] },
                ];
                for c in changes {
                    let mut n = Nor::new(&a, &b);
                    assert!(update(&mut n, c).is_ok());
                    let mut count = std::collections::BTreeMap::<u32, u32>::new();
                    for (off, data) in &n.progs {
                        assert!(data.iter().any(|&x| x != 0xFF), "an all-0xFF program at {off:#x} ({attempts}, {c:?})");
                        let (first, last) = (off / UNIT, (off + data.len() as u32 - 1) / UNIT);
                        for u in first..=last {
                            let lo = (u * UNIT).max(*off) - off;
                            let hi = ((u + 1) * UNIT).min(off + data.len() as u32) - off;
                            let part = &data[lo as usize..hi as usize];
                            assert!(part.iter().any(|&x| x != 0xFF), "an all-0xFF unit {u} ({attempts}, {c:?})");
                            *count.entry(u).or_default() += 1;
                        }
                    }
                    for (u, k) in count {
                        assert_eq!(k, 1, "unit {u} programmed {k} times ({attempts}, {c:?}): {:?}", n.progs);
                    }
                }
            }
        }
    }

    #[test]
    fn every_cut_point_of_a_burn_keeps_the_record() {
        for attempts in [0, 1, 7, 8, 200] {
            let (a, b, cur) = two_records(9, attempts);
            every_cut(a, b, &MASKS, |n| burn_attempt(n, cur.seq).is_ok());
        }
    }

    #[test]
    fn an_update_never_touches_the_picked_sector() {
        let (a, b, _) = two_records(5, 3);
        let mut n = Nor::new(&a, &b);
        let picked = pick_of(&n).unwrap().1 as usize;
        let before = n.mem[picked * SECTOR as usize..(picked + 1) * SECTOR as usize].to_vec();
        let r = update(&mut n, Change::Good { slot: 1, sha8: [0xB1; 8] }).unwrap().unwrap();
        assert_eq!(n.mem[picked * SECTOR as usize..(picked + 1) * SECTOR as usize], before[..]);
        assert_eq!(pick_of(&n), Some((r, picked as u8 ^ 1)));
        assert_eq!(r.seq, 6);
    }

    #[test]
    fn a_blank_partition_gets_seq_1_in_a() {
        let mut n = Nor::new(&[0xFF; RECORD_LEN], &[0xFF; RECORD_LEN]);
        let r = update(&mut n, Change::Trial { slot: 1, sha8: [3; 8] }).unwrap().unwrap();
        assert_eq!((r.seq, r.preferred, r.slots[1].state, r.slots[0].state), (1, 1, State::Trial, State::Empty));
        assert_eq!(pick_of(&n), Some((r, 0)));
        assert_eq!(burn_attempt(&mut n, 1), Ok(1));
        assert_eq!(burn_attempt(&mut n, 1), Ok(2));
        assert_eq!(burn_attempt(&mut n, 2), Err(WriteError::Stale));
        // BAD of the other slot keeps the running trial's count; GOOD restarts it and moves the preference
        let r =
            update(&mut n, Change::Bad { slot: 0, reason: Reason::Sha, sha8: None, min_attempts: 0 }).unwrap().unwrap();
        assert_eq!((r.seq, r.attempts, r.preferred, r.slots[0].bad_reason), (2, 2, 1, Reason::Sha));
        assert_eq!(pick_of(&n), Some((r, 1)));
        let r = update(&mut n, Change::Good { slot: 0, sha8: [9; 8] }).unwrap().unwrap();
        assert_eq!((r.seq, r.attempts, r.preferred, r.slots[0].state), (3, 0, 0, State::Good));
        assert_eq!(pick_of(&n), Some((r, 0)));
        // nothing to change: no erase
        let ops = n.ops;
        assert_eq!(update(&mut n, Change::Good { slot: 0, sha8: [9; 8] }), Ok(None));
        assert_eq!(n.ops, ops);
    }

    #[test]
    fn bad_carries_the_higher_count_and_refuses_skip_only_reasons() {
        let (a, b, cur) = two_records(12, 1);
        let mut n = Nor::new(&a, &b);
        // the backstop counted 3 trial jumps, the bitmap only 1: the new record keeps 3
        let r = update(&mut n, Change::Bad { slot: 0, reason: Reason::Segment, sha8: None, min_attempts: 3 })
            .unwrap()
            .unwrap();
        assert_eq!((r.attempts, r.seq), (3, cur.seq + 1));
        for reason in [Reason::None, Reason::Flash, Reason::Unconfirmed] {
            let ops = n.ops;
            assert_eq!(
                update(&mut n, Change::Bad { slot: 1, reason, sha8: None, min_attempts: 0 }),
                Err(WriteError::NotBad)
            );
            assert_eq!(n.ops, ops, "{reason:?} must not touch the flash");
        }
    }

    fn info(slot: u8, flags: u8, skipped: u8, reason: Reason) -> BootInfo {
        BootInfo {
            slot,
            flags,
            attempts: 1,
            skipped_slot: skipped,
            skip_reason: reason as u8,
            sha256: [0xB1; 32],
            bootstate_seq: 40,
            layout_id: LAYOUT_ID,
            skipped_sha8: [0x5C; 8],
            ..BootInfo::default()
        }
    }

    /// review-665 H1: only a reason that marks BAD makes a BAD; it binds the failed image's claim (M1).
    #[test]
    fn the_skipped_slot_is_marked_bad_only_for_marking_reasons() {
        for r in 0..8u8 {
            let reason = Reason::from_u8(r).unwrap();
            let got = skipped_bad(&info(1, 0, 0, reason));
            let want =
                reason.marks_bad().then_some(Change::Bad { slot: 0, reason, sha8: Some([0x5C; 8]), min_attempts: 0 });
            assert_eq!(got, want, "{reason:?}");
        }
        assert_eq!(skipped_bad(&info(1, 0, bootinfo::SKIPPED_NONE, Reason::Sha)), None);
        assert_eq!(skipped_bad(&info(1, 0, 1, Reason::Sha)), None, "the booted slot itself");
        let trial = skipped_bad(&info(1, bootinfo::FLAG_TRIAL, 0, Reason::Attempts));
        assert!(matches!(trial, Some(Change::Bad { min_attempts: 2, .. })), "a trial boot carries attempts + 1");
        let mut no_claim = info(1, 0, 0, Reason::Header);
        no_claim.skipped_sha8 = [0; 8];
        assert!(matches!(skipped_bad(&no_claim), Some(Change::Bad { sha8: None, .. })));
        // written, the BAD binds the claim, so the stage's effective state of that image is BAD
        let (a, b, _) = two_records(40, 1);
        let mut n = Nor::new(&a, &b);
        let r = update(&mut n, skipped_bad(&info(1, 0, 0, Reason::Sha)).unwrap()).unwrap().unwrap();
        assert_eq!((r.slots[0].state, r.slots[0].sha8, r.slots[0].bad_reason), (State::Bad, [0x5C; 8], Reason::Sha));
    }

    /// review-665 H2: GOOD first, then the backstop; no clear on SAFE or after a failed write; foreign layouts and
    /// load-ram still clear it.
    #[test]
    fn confirm_writes_good_then_clears_the_backstop() {
        use core::cell::RefCell;
        let (a, b, _) = two_records(40, 1);
        let log: RefCell<Vec<&str>> = RefCell::new(Vec::new());
        struct Logged<'a>(Nor, &'a RefCell<Vec<&'static str>>);
        impl FlashRead for Logged<'_> {
            fn read(&mut self, o: u32, b: &mut [u8]) -> Result<(), FlashError> {
                self.0.read(o, b)
            }
        }
        impl FlashWrite for Logged<'_> {
            fn erase_sector(&mut self, o: u32) -> Result<(), FlashError> {
                self.1.borrow_mut().push("erase");
                self.0.erase_sector(o)
            }
            fn program(&mut self, o: u32, d: &[u8]) -> Result<(), FlashError> {
                self.1.borrow_mut().push("program");
                self.0.program(o, d)
            }
        }
        let mut f = Logged(Nor::new(&a, &b), &log);
        let clear = || {
            log.borrow_mut().push("backstop");
            true
        };
        let c = confirm(Some(&mut f), Some(&info(1, 0, bootinfo::SKIPPED_NONE, Reason::None)), clear);
        assert!(matches!(c.good, Good::Wrote(r) if r.slots[1].state == State::Good && r.preferred == 1));
        assert!(c.backstop_cleared);
        let l = log.borrow().clone();
        assert_eq!(l.last(), Some(&"backstop"), "the clear comes last: {l:?}");
        assert_eq!(l.iter().filter(|x| **x == "backstop").count(), 1);
        assert!(l.iter().take(l.len() - 1).all(|x| *x != "backstop"));

        // SAFE: no bootstate write, but the backstop clear (#681)
        let safe = info(1, bootinfo::FLAG_SAFE, bootinfo::SKIPPED_NONE, Reason::None);
        let mut n = Nor::new(&a, &b);
        let c = confirm(Some(&mut n), Some(&safe), || true);
        assert_eq!((c, n.ops), (Confirm { good: Good::Safe, backstop_cleared: true }, 0));
        // a crash-loop boot of the other slot: the same, so the preferred slot stays the run's reference (#681)
        let other = info(1, bootinfo::FLAG_CRASH | bootinfo::FLAG_FALLBACK, 0, Reason::CrashLoop);
        let mut n = Nor::new(&a, &b);
        let c = confirm(Some(&mut n), Some(&other), || true);
        assert_eq!((c, n.ops), (Confirm { good: Good::Safe, backstop_cleared: true }, 0));
        // a foreign layout and load-ram: no write, but the clear
        let mut foreign = info(1, 0, bootinfo::SKIPPED_NONE, Reason::None);
        foreign.layout_id = 0;
        let mut n = Nor::new(&a, &b);
        let c = confirm(Some(&mut n), Some(&foreign), || true);
        assert_eq!((c.good, c.backstop_cleared, n.ops), (Good::NoWrite, true, 0));
        // load-ram (no BootInfo): neither bootstate nor the stage's backstop (review-659-2d M3)
        let c = confirm::<Nor>(None, None, || panic!("no clear without a BootInfo"));
        assert_eq!(c, Confirm { good: Good::NoBootInfo, backstop_cleared: false });
        let c = confirm(Some(&mut Nor::new(&a, &b)), None, || panic!("no clear without a BootInfo"));
        assert_eq!(c, Confirm { good: Good::NoBootInfo, backstop_cleared: false });
        // a foreign layout with no flash handle still clears: there is nothing to write first
        assert_eq!(
            confirm::<Nor>(None, Some(&foreign), || true),
            Confirm { good: Good::NoWrite, backstop_cleared: true }
        );
        // a failed write (power cut, or no driver handle): no clear
        let mut cut = Nor::new(&a, &b);
        cut.budget = Some(3);
        let ok = info(1, 0, bootinfo::SKIPPED_NONE, Reason::None);
        let c = confirm(Some(&mut cut), Some(&ok), || panic!("no clear after a failed write"));
        assert_eq!(c, Confirm { good: Good::Failed(WriteError::Flash), backstop_cleared: false });
        let c = confirm::<Nor>(None, Some(&ok), || panic!("no clear without the flash"));
        assert!(!c.backstop_cleared);
    }

    /// #681 K2: stable promotes only a crash-loop boot that ran its apps (FLAG_CRASH, not SAFE, not degraded).
    #[test]
    fn stable_promotes_only_a_recovered_crash_loop_boot() {
        let (a, b, _) = two_records(40, 1);
        let other = info(1, bootinfo::FLAG_CRASH | bootinfo::FLAG_FALLBACK, 0, Reason::CrashLoop);
        let mut n = Nor::new(&a, &b);
        assert!(matches!(stable(Some(&mut n), Some(&other), false),
            Some(Good::Wrote(r)) if r.slots[1].state == State::Good && r.preferred == 1));
        for (flags, degraded) in
            [(0, false), (bootinfo::FLAG_CRASH | bootinfo::FLAG_SAFE, false), (bootinfo::FLAG_CRASH, true)]
        {
            let i = info(1, flags, bootinfo::SKIPPED_NONE, Reason::None);
            let mut n = Nor::new(&a, &b);
            assert_eq!((stable(Some(&mut n), Some(&i), degraded), n.ops), (None, 0), "{flags:#x} {degraded}");
        }
        assert_eq!(stable::<Nor>(None, None, false), None);
        let mut foreign = other;
        foreign.layout_id = 0;
        assert_eq!(stable::<Nor>(None, Some(&foreign), false), None);
        assert_eq!(stable::<Nor>(None, Some(&other), false), Some(Good::Failed(WriteError::Flash)));
    }

    /// #682: a degraded boot is confirmed as SAFE (no write, the clear); a healthy one as `confirm` does; without a
    /// BootInfo degraded changes nothing.
    #[test]
    fn a_degraded_confirm_writes_no_good() {
        let (a, b, _) = two_records(40, 1);
        let ok = info(1, 0, bootinfo::SKIPPED_NONE, Reason::None);
        let mut n = Nor::new(&a, &b);
        let c = confirm_boot(Some(&mut n), Some(&ok), true, || true);
        assert_eq!((c, n.ops), (Confirm { good: Good::Safe, backstop_cleared: true }, 0));
        let mut n = Nor::new(&a, &b);
        let c = confirm_boot(Some(&mut n), Some(&ok), false, || true);
        assert!(matches!(c.good, Good::Wrote(r) if r.slots[1].state == State::Good) && c.backstop_cleared);
        let c = confirm_boot::<Nor>(None, None, true, || panic!("no clear without a BootInfo"));
        assert_eq!(c, Confirm { good: Good::NoBootInfo, backstop_cleared: false });
    }

    struct Flaky(Nor, u32);
    impl FlashRead for Flaky {
        fn read(&mut self, o: u32, b: &mut [u8]) -> Result<(), FlashError> {
            if o == self.1 {
                return Err(FlashError);
            }
            self.0.read(o, b)
        }
    }
    impl FlashWrite for Flaky {
        fn erase_sector(&mut self, o: u32) -> Result<(), FlashError> {
            self.0.erase_sector(o)
        }
        fn program(&mut self, o: u32, d: &[u8]) -> Result<(), FlashError> {
            self.0.program(o, d)
        }
    }

    /// review-665 L3: the view counts an unreadable sector as erased, as the stage does.
    #[test]
    fn the_view_reads_an_unreadable_sector_as_erased() {
        let (a, b, cur) = two_records(20, 0);
        // B holds the newer record; B unreadable: A is current, as the stage would see it
        let c = read_view(&mut Flaky(Nor::new(&a, &b), sector_offset(1)));
        assert_eq!((c.rec.map(|r| r.seq), c.sector), (Some(cur.seq - 1), 0));
        let c = read_view(&mut Flaky(Nor::new(&a, &b), sector_offset(0)));
        assert_eq!((c.rec, c.sector), (Some(cur), 1));
    }

    /// review-665 M3: a write never acts on a partial view. B (the newest record) unreadable during an update or a
    /// burn: Err(Flash), and nothing is erased or programmed, so the newest record survives the glitch.
    #[test]
    fn a_failed_sector_read_stops_every_write() {
        let (a, b, cur) = two_records(20, 1);
        for change in [Change::Good { slot: 0, sha8: [7; 8] }, Change::Trial { slot: 1, sha8: [8; 8] }] {
            let mut f = Flaky(Nor::new(&a, &b), sector_offset(1));
            assert_eq!(update(&mut f, change), Err(WriteError::Flash));
            assert_eq!(f.0.ops, 0, "no erase, no program");
        }
        let mut f = Flaky(Nor::new(&a, &b), sector_offset(1));
        assert_eq!(burn_attempt(&mut f, cur.seq), Err(WriteError::Flash));
        assert_eq!(f.0.ops, 0);
        assert_eq!(read_current(&mut Flaky(Nor::new(&a, &b), sector_offset(0))), Err(WriteError::Flash));
        // readable again: the update proceeds from the newest record
        let mut n = Nor::new(&a, &b);
        assert_eq!(update(&mut n, Change::Good { slot: 0, sha8: [7; 8] }).unwrap().unwrap().seq, cur.seq + 1);
    }

    #[test]
    fn burn_needs_a_record() {
        let mut n = Nor::new(&[0xFF; RECORD_LEN], &[0xFF; RECORD_LEN]);
        assert_eq!(burn_attempt(&mut n, 0), Err(WriteError::NoRecord));
        let (a, mut b, cur) = two_records(3, 0);
        b[BITMAP_OFF..].fill(0);
        let mut n = Nor::new(&a, &b);
        assert_eq!(burn_attempt(&mut n, cur.seq), Err(WriteError::BitmapFull));
    }

    #[test]
    fn a_flash_that_ignores_writes_is_caught() {
        struct Stuck(Nor);
        impl FlashRead for Stuck {
            fn read(&mut self, o: u32, b: &mut [u8]) -> Result<(), FlashError> {
                self.0.read(o, b)
            }
        }
        impl FlashWrite for Stuck {
            fn erase_sector(&mut self, _: u32) -> Result<(), FlashError> {
                Ok(()) // write-protected: the chip ignores it
            }
            fn program(&mut self, _: u32, _: &[u8]) -> Result<(), FlashError> {
                Ok(())
            }
        }
        let (a, b, cur) = two_records(3, 0);
        let mut s = Stuck(Nor::new(&a, &b));
        assert_eq!(update(&mut s, Change::Good { slot: 1, sha8: [1; 8] }), Err(WriteError::Verify));
        assert_eq!(burn_attempt(&mut s, cur.seq), Err(WriteError::Verify));
    }

    #[test]
    fn bitmaps_count_back() {
        for n in [0u32, 1, 7, 8, 9, 255, 256, 300] {
            let mut r = rec(1, 0, State::Trial, State::Empty).to_bytes();
            r[BITMAP_OFF..].copy_from_slice(&bitmap_for(n));
            assert_eq!(Record::parse(&r).unwrap().attempts, n.min(256));
            if n < 256 {
                // the next burn continues where the bitmap stops
                let (i, v) = next_attempt(&r).unwrap();
                r[i] = v;
                assert_eq!(Record::parse(&r).unwrap().attempts, n + 1);
            }
        }
    }

    #[test]
    fn the_writer_skips_a_seq_whose_crc_reads_erased() {
        // find a seq whose CRC is 0xFFFF_FFFF for this record, by search over a small window is hopeless (2^-32);
        // instead check the rule on the bytes: whatever seq record_bytes picks, its CRC is never the erased value
        for prev in [0u32, 1, u32::MAX, 0x7FFF_FFFF] {
            let (r, b) = record_bytes(&rec(0, 0, State::Good, State::Empty), prev);
            assert!(crate::bootstate::seq_newer(r.seq, prev));
            assert_ne!(u32::from_le_bytes(b[CRC_END..CRC_END + 4].try_into().unwrap()), u32::MAX);
            assert_eq!(Record::parse(&b), Some(r));
        }
    }

    fn arb_state() -> impl Strategy<Value = State> {
        prop_oneof![Just(State::Empty), Just(State::Trial), Just(State::Good), Just(State::Bad)]
    }

    fn arb_change() -> impl Strategy<Value = Change> {
        prop_oneof![
            (0u8..2, any::<[u8; 8]>()).prop_map(|(slot, sha8)| Change::Good { slot, sha8 }),
            // every reason, the skip-only ones (FLASH, UNCONFIRMED) included: those must never write (review-665 H1)
            (0u8..2, 1u8..8, any::<Option<[u8; 8]>>(), 0u32..9).prop_map(|(slot, r, sha8, min_attempts)| Change::Bad {
                slot,
                reason: Reason::from_u8(r).unwrap(),
                sha8,
                min_attempts
            }),
            (0u8..2, any::<[u8; 8]>()).prop_map(|(slot, sha8)| Change::Trial { slot, sha8 }),
        ]
    }

    proptest! {
        /// The cut tests tear the last program in ascending byte order, so they always see bytes 32..36 whole before
        /// any CRC bit. A part may land the unit's bits in any order and stop anywhere (#698): every partial landing
        /// of bytes 32..40 (some of the bits the program clears still 1, in fields and CRC alike) is refused, unless
        /// it happens to match the CRC (2^-32, the documented residual).
        #[test]
        fn a_torn_last_unit_does_not_parse(seq in any::<u32>(), sha8 in any::<[u8; 8]>(), keep in any::<[u8; 8]>()) {
            let (_, _, mut cur) = two_records(40, 3);
            cur.slots[1].sha8 = sha8;
            let (want, bytes) = record_bytes(&cur, seq);
            prop_assert_eq!(Record::parse(&bytes), Some(want));
            let mut torn = bytes;
            for (k, m) in keep.iter().enumerate() {
                torn[CRC_UNIT + k] |= m; // a bit of `keep` the program should clear stays 1
            }
            prop_assume!(torn != bytes);
            prop_assert_eq!(Record::parse(&torn), None);
        }

        /// Random records, change, cut point and partial mask: the reader still returns exactly the previous record
        /// or the complete new one.
        #[test]
        fn a_random_cut_leaves_prev_or_new(
            seq in any::<u32>(), attempts in 0u32..40, pref in 0u8..2, s0 in arb_state(), s1 in arb_state(),
            change in arb_change(), cut_frac in 0.0f64..1.0, mask in any::<u8>(), cur_in_b in any::<bool>(),
        ) {
            let mut cur = rec(seq, pref, s0, s1);
            cur.attempts = attempts;
            let (_, cb) = record_bytes(&cur, seq.wrapping_sub(1));
            let (_, ob) = record_bytes(&rec(0, 0, State::Good, State::Empty), seq.wrapping_sub(3));
            let (a, b) = if cur_in_b { (ob, cb) } else { (cb, ob) };
            let mut full = Nor::new(&a, &b);
            let Ok(Some(_)) = update(&mut full, change) else { return Ok(()) };
            let new = pick_of(&full).unwrap();
            let prev = pick_of(&Nor::new(&a, &b));
            let cut = ((full.ops as f64) * cut_frac) as usize;
            let mut n = Nor::new(&a, &b);
            n.budget = Some(cut);
            n.mask = mask;
            prop_assert!(update(&mut n, change).is_err());
            check_cut(&n, prev, new, cut, mask);
        }

        #[test]
        fn apply_only_touches_its_slot(base_s0 in arb_state(), base_s1 in arb_state(), change in arb_change()) {
            let base = rec(4, 0, base_s0, base_s1);
            let r = apply(Some(&base), change).unwrap_or(base);
            let slot = match change { Change::Good { slot, .. } | Change::Bad { slot, .. } | Change::Trial { slot, .. } => slot };
            prop_assert_eq!(r.slots[(slot ^ 1) as usize], base.slots[(slot ^ 1) as usize]);
        }
    }
}
