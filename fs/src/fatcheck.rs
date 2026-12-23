//! The structural check of a FAT volume, and the one place that takes the "not closed" mark off a card (#960).
//!
//! After a power cut the mark stays: the engine never clears one it found at the mount, so every boot counts the free
//! clusters again. Clearing it says "nothing is damaged" to this system and to every computer that gets the card, so it
//! happens only here, and only after the engine's own check went through the whole of this very volume and found
//! nothing. Everything else leaves the mark and writes nothing: a finding, a read error, a stop, another card, a write by
//! anyone since the check began, a mount that fails.
//!
//! **What counts as a finding.** The engine names 20 kinds (`Detail`). Two say nothing about damage, and only as the
//! notices the engine gives them as: `Dirty`, the mark itself, and `FreeCount`, a stored number that is out of date after
//! every power cut and that is written anew here. All others block ([`blocks`]), and so does a kind this list does not know:
//!
//! - lost or shared data: `CrossLink`, `BrokenChain`, `CyclicChain`, `InvalidCluster`, `BadCluster`, `SizeMismatch`;
//! - tables that contradict each other, so that a computer may read another volume than we do: `FatCopiesDiffer`,
//!   `BootSector`, `BackupBootSector`, `ReservedEntries`, `FsInfo`;
//! - `LostClusters`: room that is gone until a repair, the usual trace of a cut write;
//! - directories another system may read differently or refuse: `DotEntries`, `BadName`, `LfnChecksum`, `OrphanLfn`,
//!   `DirectorySize`, `Label`.
//!
//! **The free count.** On a volume without the mark the engine trusts the stored count, and its own recount never reaches
//! the card. So the right number is written before the mark goes: it is counted here from the FAT sectors the check
//! reads, and must agree with what the check says about the stored one.

use crate::block::{BlockDevice, BlockError, Stamp, Window, SECTOR};
use crate::dev::Adapter;
use crate::fat::{locate, MountToken};
use crate::freecount::{Counted, Guard, Table, SLICE};
use core::cell::RefCell;
use hadris_fat::embedded::sync::Fat;
use hadris_fat::embedded::{MountToken as Engine, Options};
use hadris_fat::{Detail, FatKind, Geometry};
use hadris_fs::Severity;
use hadris_storage::sync::BlockDevice as EngineDevice;
use hadris_storage::BlockIndex;

/// Bytes the check wants: 1 KiB for a path and one bit for each cluster. With less it walks the tree once for every
/// part of the clusters that fits. A 32 GB card with 32 KiB clusters fits.
pub const SCRATCH: usize = 128 * 1024;

/// With less the engine does not start.
const SCRATCH_MIN: usize = 1536;
/// Offset of the free count in the FSInfo sector, and the value that says "unknown".
const FREE_COUNT: usize = 488;
const UNKNOWN: u32 = u32::MAX;

/// Asked between two reads, every [`SLICE`] sectors (about 20 ms on the card).
pub trait Watch {
    /// How far the check is, in thousandths. False stops it.
    fn go_on(&mut self, permille: u16) -> bool;
}

/// How a check ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The whole volume was looked at and nothing is wrong; it carries no mark (any more).
    Clean,
    /// Something is damaged. Nothing was written.
    Found,
    /// Nothing is wrong, but the mark could not be taken off: the card takes no writes, or failed at that last step.
    Kept,
    /// Stopped on request before the end. Nothing was written.
    Stopped,
    /// The check could not be finished: a read failed, or the card changed. Nothing was written.
    Failed,
}

/// What a check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inspected {
    pub verdict: Verdict,
    /// Findings that block, so not the mark itself nor the free count.
    pub findings: u32,
    /// The engine's code of the first of them, 0 for none (or one without a code).
    pub first: u16,
}

impl Inspected {
    pub(crate) const fn of(verdict: Verdict) -> Self {
        Self { verdict, findings: 0, first: 0 }
    }
    fn note(&mut self, detail: Option<Detail>) {
        if self.findings == 0 {
            self.first = detail.map_or(0, |d| d as u16);
        }
        self.findings = self.findings.saturating_add(1);
    }
}

/// Whether a finding keeps the mark on the card (see the module docs). Named are the two that do not.
pub(crate) fn blocks(detail: Option<Detail>, severity: Severity) -> bool {
    !matches!((detail, severity), (Some(Detail::Dirty | Detail::FreeCount), Severity::Notice))
}

/// Why the device gives nothing any more.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Stopped,
    /// A transfer failed, the card is another one, or somebody wrote to it.
    Broken,
}

/// The tables of the volume, for the count and the progress.
#[derive(Clone, Copy)]
struct Tables {
    /// The copy in use, on FAT32 only: the others have no stored count.
    active: Option<Table>,
    /// All copies: first sector and one past the last.
    area: (u64, u64),
    /// Sectors of them the check reads at least: both copies side by side, then the one in use again.
    expected: u64,
}

impl Tables {
    fn of(geo: &Geometry) -> Self {
        let sectors = |bytes: u64| bytes / SECTOR as u64;
        let (start, size) = (sectors(geo.fat_start()), sectors(geo.fat_size()));
        let fat32 = geo.kind() == FatKind::Fat32;
        let active = Table { start: sectors(geo.fat_copy(geo.active_fat())), entries: geo.max_cluster() + 1 };
        let used = if fat32 { u64::from(active.sectors()) } else { size };
        Self {
            active: fat32.then_some(active),
            area: (start, start + size * u64::from(geo.fat_count())),
            expected: used * if geo.copies() > 1 { 3 } else { 1 },
        }
    }
}

/// What the check knows of its card, asked at every transfer (`Guard`).
struct State<'w> {
    watch: &'w mut dyn Watch,
    /// The medium as it was before the first read.
    stamp: Option<Stamp>,
    /// Set once and for good: every later transfer is refused.
    end: Option<End>,
    /// The check is done and clean: writes pass, and nothing asks `watch` any more.
    marking: bool,
    /// Sectors read since `watch` was asked.
    since: u32,
    tables: Option<Tables>,
    /// Table sectors read so far.
    done: u64,
    /// Sectors `0..next` of the table in use are counted and hold `free` free clusters.
    next: u32,
    free: u32,
}

impl State<'_> {
    /// `now` is the medium the check began on, and nobody but this check wrote to it.
    fn same(&self, now: Option<Stamp>) -> bool {
        match (self.stamp, now) {
            (Some(a), Some(b)) => a.generation == b.generation && (self.marking || a.writes == b.writes),
            (a, b) => a == b,
        }
    }

    /// Never the whole: folders and chains come on top of the tables, and what they cost is not known before.
    fn permille(&self) -> u16 {
        let expected = self.tables.map_or(1, |t| t.expected.max(1));
        (self.done * 1000 / expected).min(990) as u16
    }

    fn ask(&mut self) {
        self.since = 0;
        let at = self.permille();
        if self.end.is_none() && !self.watch.go_on(at) {
            self.end = Some(End::Stopped);
        }
    }

    /// The free clusters, once the whole table in use went by.
    fn counted(&self) -> Option<u32> {
        self.tables?.active.filter(|t| t.sectors() == self.next).map(|_| self.free)
    }

    /// Books the sectors `data` from `lba` on, for the progress and the count.
    fn book(&mut self, lba: u64, data: &[u8]) {
        self.since += (data.len() / SECTOR) as u32;
        let Some(t) = self.tables else { return };
        for (at, data) in (lba..).zip(data.as_chunks::<SECTOR>().0) {
            self.done += u64::from((t.area.0..t.area.1).contains(&at));
            // the next sector of the table in use, whoever asked for it: every sector is counted once, in order
            if let Some(table) = t.active
                && table.index(at) == Some(self.next)
            {
                self.free += table.free_in(self.next, data);
                self.next += 1;
            }
        }
    }
}

impl Guard for RefCell<State<'_>> {
    fn before(&self, stamp: Option<Stamp>, write: bool) -> Result<(), BlockError> {
        let mut s = self.borrow_mut();
        if !s.marking {
            if write {
                return Err(BlockError::ReadOnly);
            }
            if s.since >= SLICE {
                s.ask();
            }
        }
        if s.end.is_none() && !s.same(stamp) {
            s.end = Some(End::Broken);
        }
        s.end.map_or(Ok(()), |_| Err(BlockError::Io))
    }

    /// The first failure is the last transfer: a card that comes back may be another one.
    fn after(&self, lba: u64, done: Result<&[u8], BlockError>) {
        let mut s = self.borrow_mut();
        match done {
            Ok(data) => s.book(lba, data),
            Err(_) => s.end = Some(End::Broken),
        }
    }
}

/// Checks the FAT volume of the card `dev`, on which nothing is mounted, and takes the mark off when nothing is wrong
/// (see the module docs). `scratch`: [`SCRATCH`]. `FILES` as the ordinary mount's, so that the engine is there once.
pub(crate) fn inspect<D: BlockDevice, const FILES: usize>(
    mut dev: D,
    token: &mut MountToken,
    scratch: &mut [u8],
    watch: &mut dyn Watch,
) -> Inspected {
    if scratch.len() < SCRATCH_MIN {
        return Inspected::of(Verdict::Failed);
    }
    // before the first read, so that nothing which happens during the check goes unseen
    let stamp = dev.stamp();
    let Ok(part) = locate(&mut dev) else { return Inspected::of(Verdict::Failed) };
    let state = RefCell::new(State {
        watch,
        stamp,
        end: None,
        marking: false,
        since: 0,
        tables: None,
        done: 0,
        next: 0,
        free: 0,
    });
    token.count.reset();
    let window = Window { dev, start: part.start, count: part.count };
    let dev = Counted { dev: Adapter(window), count: &token.count, guard: Some(&state) };
    let mut result = Inspected::of(Verdict::Clean);
    match check::<_, FILES>(dev, &mut token.engine, &state, scratch, &mut result) {
        Ok(verdict) => result.verdict = verdict,
        Err(Over) if state.borrow().end == Some(End::Stopped) => result.verdict = Verdict::Stopped,
        Err(Over) => result.verdict = Verdict::Failed,
    }
    result
}

/// The check cannot go on; `State::end` says why.
struct Over;

type Device<'a, D> = Counted<'a, Window<D>>;

/// The volume as a mount sees it and whether it carries the mark, and the device back. Reads only.
fn look<'a, D: BlockDevice, const FILES: usize>(
    dev: Device<'a, D>,
    engine: &mut Engine,
) -> Result<(Geometry, bool, Device<'a, D>), Over> {
    // the token is lent for this mount alone, the device outlives it
    let fat = Fat::<_, FILES>::mount_with(dev, engine, Options::new()).map_err(|_| Over)?;
    Ok((*fat.info(), fat.was_dirty(), fat.into_inner())) // without a sync
}

fn check<D: BlockDevice, const FILES: usize>(
    dev: Device<'_, D>,
    engine: &mut Engine,
    state: &RefCell<State<'_>>,
    scratch: &mut [u8],
    found: &mut Inspected,
) -> Result<Verdict, Over> {
    let (geo, dirty, mut dev) = look::<D, FILES>(dev, engine)?;
    state.borrow_mut().tables = Some(Tables::of(&geo));
    let mut stale = false;
    let whole = hadris_fat::sync::check(&mut dev, scratch, |f| {
        let detail = Detail::from_code(f.detail());
        if blocks(detail, f.severity()) {
            found.note(detail);
        }
        stale |= detail == Some(Detail::FreeCount);
    });
    if let Err(e) = whole {
        if state.borrow().end.is_some() {
            return Err(Over);
        }
        // no transfer failed, so the structure is what the check could not follow
        found.note(Detail::of(&e));
    }
    if found.findings > 0 {
        return Ok(Verdict::Found);
    }
    let count = wrong_count(&mut dev, state, &geo, stale)?;
    if !dirty && count.is_none() {
        return Ok(Verdict::Clean);
    }
    if state.borrow().stamp.is_none() || !dev.writable() {
        return Ok(if dirty { Verdict::Kept } else { Verdict::Clean });
    }
    state.borrow_mut().ask(); // the last moment to stop
    let (again, marked, dev) = look::<D, FILES>(dev, engine)?;
    if (again, marked) != (geo, dirty) {
        return Err(Over);
    }
    state.borrow_mut().marking = true;
    let done = close::<D, FILES>(dev, engine, count, dirty);
    Ok(if done.is_some() || !dirty { Verdict::Clean } else { Verdict::Kept })
}

/// The sector with the stored free count as it must be, when the count is wrong. The count made here and the check's must
/// agree on whether it is: two counts that differ mean that something was not read right.
fn wrong_count<D: BlockDevice>(
    dev: &mut Device<'_, D>,
    state: &RefCell<State<'_>>,
    geo: &Geometry,
    stale: bool,
) -> Result<Option<(BlockIndex, [u8; SECTOR])>, Over> {
    let Some(at) = geo.fs_info_sector() else { return Ok(None) };
    let lba = BlockIndex::new(u64::from(at) * u64::from(geo.sector_size()) / SECTOR as u64);
    let mut info = [0u8; SECTOR];
    dev.read_blocks(lba, &mut info).map_err(|_| Over)?;
    let stored = info[FREE_COUNT..].first_chunk().map_or(UNKNOWN, |b| u32::from_le_bytes(*b));
    let free = state.borrow().counted().ok_or(Over)?;
    // the check says nothing about a count that is not known
    if stale != (stored != free && stored != UNKNOWN) {
        return Err(Over);
    }
    info[FREE_COUNT..FREE_COUNT + 4].copy_from_slice(&free.to_le_bytes());
    Ok((stored != free).then_some((lba, info)))
}

/// Writes what is wrong after a check that found nothing: the stored count first, on the card before the mark goes.
/// The mount the mark goes through is thrown away: a mark that could not be written must not wait in a volume that stays
/// mounted, whose next sync might be on another card.
fn close<D: BlockDevice, const FILES: usize>(
    mut dev: Device<'_, D>,
    engine: &mut Engine,
    count: Option<(BlockIndex, [u8; SECTOR])>,
    dirty: bool,
) -> Option<()> {
    if let Some((lba, info)) = count {
        dev.write_blocks(lba, &info).ok()?;
        dev.flush().ok()?;
    }
    if dirty {
        let mut fat = Fat::<_, FILES>::mount_with(dev, engine, Options::new()).ok()?;
        fat.mark_clean().ok()?;
        fat.sync().ok()?;
    }
    Some(())
}

#[cfg(test)]
mod tests;
