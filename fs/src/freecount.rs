//! The free-cluster count of a FAT32 volume, taken in slices (#958).
//!
//! The engine trusts the stored count (FSInfo) only on a volume that was closed cleanly. After a power cut it scans the
//! whole FAT in one call: 7,400 sectors on a 31 GB card, ten seconds in which the filesystem service answers nobody.
//! This module counts [`SLICE`] sectors at a time instead, and keeps the count right while files change: it sits
//! between the engine and the device and sees every FAT sector that is written.
//!
//! The engine does not lend its device out, so a slice goes in through the engine: [`FreeCount::arm`], then a call that
//! needs the count. If the engine knows it, the device is not asked and nothing is counted here. If not, the first read
//! of its scan does one slice and is refused, which ends the scan; the engine keeps no state of it.

use crate::block::{BlockDevice, BlockError, Stamp, SECTOR};
use crate::dev::{map, Adapter};
use core::cell::Cell;
use hadris_io::{Error, ErrorType};
use hadris_storage::sync::BlockDevice as EngineDevice;
use hadris_storage::{BlockIndex, BlockSize};

/// Sectors a slice reads: about 20 ms over the block service, the longest a request waits for it.
pub(crate) const SLICE: u32 = 16;

/// Entries in one sector of a FAT32.
const ENTRIES: u32 = (SECTOR / 4) as u32;
/// The bits of a FAT32 entry that count; the upper four are reserved.
const MASK: u32 = 0x0FFF_FFFF;
/// Entries 0 and 1 name no cluster.
const FIRST: u32 = 2;

/// Where the FAT that is read lies, in sectors of the volume, and how many entries it has.
#[derive(Clone, Copy, Default)]
pub(crate) struct Table {
    pub start: u64,
    pub entries: u32,
}

impl Table {
    pub fn sectors(&self) -> u32 {
        self.entries.div_ceil(ENTRIES)
    }

    /// The index within the table of the volume's sector `lba`.
    pub fn index(&self, lba: u64) -> Option<u32> {
        let i = u32::try_from(lba.checked_sub(self.start)?).ok()?;
        (i < self.sectors()).then_some(i)
    }

    /// Free clusters in the table's sector `index`, whose bytes are `data`.
    pub fn free_in(&self, index: u32, data: &[u8]) -> u32 {
        let first = index * ENTRIES;
        let mut free = 0;
        for (entry, raw) in (first..self.entries).zip(data.as_chunks::<4>().0) {
            free += u32::from(entry >= FIRST && u32::from_le_bytes(*raw) & MASK == 0);
        }
        free
    }
}

/// What became of the slice that `arm` asked for.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
enum Ran {
    #[default]
    No = 0,
    Done,
    Failed,
}

/// All zero at the start: this is part of the static mount memory (21 KB in fs-svc), which one other byte would move from
/// `.bss` into the image. So no `Option` around a type with a niche here: its `None` is not zero.
#[derive(Clone, Copy, Default)]
struct State {
    /// The next read is a slice.
    armed: bool,
    ran: Ran,
    /// `None` until a first slice was asked for: until then nothing is watched and nothing costs.
    table: Option<Table>,
    /// Sectors `0..next` are counted, and hold `free` free clusters as they are on the device now.
    next: u32,
    free: u32,
    /// The table sector last read or written and its free clusters: the engine reads a sector before it changes it, so
    /// the old count is nearly always at hand.
    seen: Option<(u32, u32)>,
}

/// The count, shared by the backend (which asks) and the device under the engine (which counts).
pub(crate) struct FreeCount(Cell<State>);

impl FreeCount {
    pub const fn new() -> Self {
        Self(Cell::new(State { armed: false, ran: Ran::No, table: None, next: 0, free: 0, seen: None }))
    }

    /// Forgets everything: a new mount.
    pub fn reset(&self) {
        self.0.set(State::default());
    }

    /// The next read does a slice of the FAT that starts at byte `start` and has `entries` entries.
    pub fn arm(&self, start: u64, entries: u32) {
        let mut s = self.0.get();
        s.table.get_or_insert(Table { start: start / SECTOR as u64, entries });
        (s.armed, s.ran) = (true, Ran::No);
        self.0.set(s);
    }

    /// Reads pass again. `None` when no slice ran since `arm`: the engine knew the count, so nothing is watched further.
    pub fn disarm(&self) -> Option<Result<(), BlockError>> {
        let mut s = self.0.get();
        s.armed = false;
        if s.ran == Ran::No {
            s.table = None;
        }
        self.0.set(s);
        match s.ran {
            Ran::No => None,
            Ran::Done => Some(Ok(())),
            Ran::Failed => Some(Err(BlockError::Io)),
        }
    }

    /// The number of free clusters, once every sector is counted.
    pub fn total(&self) -> Option<u32> {
        let s = self.0.get();
        s.table.filter(|t| s.next == t.sectors()).map(|_| s.free)
    }

    fn slice(&self, dev: &mut impl BlockDevice) -> Result<(), BlockError> {
        let mut s = self.0.get();
        let Some(t) = s.table else { return Ok(()) };
        let mut data = [0u8; SECTOR];
        for index in s.next..t.sectors().min(s.next + SLICE) {
            dev.read_sectors(t.start + u64::from(index), &mut data)?;
            s.free += t.free_in(index, &data);
            s.next = index + 1;
            self.0.set(s);
        }
        Ok(())
    }

    fn read(&self, dev: &mut impl BlockDevice, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        if self.0.get().armed {
            let ran = if self.slice(dev).is_ok() { Ran::Done } else { Ran::Failed };
            self.0.set(State { armed: false, ran, ..self.0.get() });
            // refused either way: the engine's own scan ends here
            return Err(BlockError::Io);
        }
        dev.read_sectors(lba, buf)?;
        let mut s = self.0.get();
        if let Some(t) = s.table {
            for (at, data) in (lba..).zip(buf.as_chunks::<SECTOR>().0) {
                if let Some(index) = t.index(at) {
                    s.seen = Some((index, t.free_in(index, data)));
                }
            }
            self.0.set(s);
        }
        Ok(())
    }

    fn write(&self, dev: &mut impl BlockDevice, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let sectors = (buf.len() / SECTOR) as u64;
        let touches = |t: &Table| lba < t.start + u64::from(t.sectors()) && lba + sectors > t.start;
        let Some(t) = self.0.get().table.filter(touches) else {
            return dev.write_sectors(lba, buf);
        };
        for (at, data) in (lba..).zip(buf.as_chunks::<SECTOR>().0) {
            match t.index(at) {
                Some(index) => self.write_entry_sector(dev, t, index, data)?,
                None => dev.write_sectors(at, data)?,
            }
        }
        Ok(())
    }

    /// One sector of the table: the count moves by what the write frees or takes. When that cannot be told (the old
    /// sector does not read, or the write failed and may have landed in part), counting starts over.
    fn write_entry_sector(
        &self,
        dev: &mut impl BlockDevice,
        t: Table,
        index: u32,
        data: &[u8; SECTOR],
    ) -> Result<(), BlockError> {
        let mut s = self.0.get();
        let at = t.start + u64::from(index);
        let old = match s.seen {
            _ if index >= s.next => Some(0), // not counted yet: nothing to correct
            Some((seen, free)) if seen == index => Some(free),
            _ => {
                let mut before = [0u8; SECTOR];
                dev.read_sectors(at, &mut before).ok().map(|()| t.free_in(index, &before))
            }
        };
        let new = t.free_in(index, data);
        let written = dev.write_sectors(at, data);
        s.seen = written.is_ok().then_some((index, new));
        match old {
            _ if index >= s.next => {}
            Some(old) if written.is_ok() => s.free = (s.free + new).saturating_sub(old),
            _ => (s.next, s.free) = (0, 0),
        }
        self.0.set(s);
        written
    }
}

/// Asked around every transfer of a mount that is not everybody's: the structural check's (`fatcheck`).
pub(crate) trait Guard {
    /// Whether this transfer may go to the medium, which is in the state `stamp`.
    fn before(&self, stamp: Option<Stamp>, write: bool) -> Result<(), BlockError>;
    /// What became of it: the sectors from `lba` on that were read, or nothing for a write or a flush that went well.
    fn after(&self, lba: u64, done: Result<&[u8], BlockError>);
}

/// The device the engine mounts: every transfer passes the count. The one type the engine is compiled for: a second one
/// costs fs-svc another copy of the engine, for which its text place has no room (#960).
pub(crate) struct Counted<'m, D> {
    pub dev: Adapter<D>,
    pub count: &'m FreeCount,
    pub guard: Option<&'m dyn Guard>,
}

impl<D: BlockDevice> Counted<'_, D> {
    fn before(&self, write: bool) -> Result<(), BlockError> {
        self.guard.map_or(Ok(()), |g| g.before(self.dev.0.stamp(), write))
    }
    fn after(&self, lba: u64, done: Result<&[u8], BlockError>) {
        if let Some(g) = self.guard {
            g.after(lba, done);
        }
    }
}

impl<D> ErrorType for Counted<'_, D> {
    type Error = BlockError;
}

impl<D: BlockDevice> EngineDevice for Counted<'_, D> {
    fn block_size(&self) -> BlockSize {
        self.dev.block_size()
    }
    fn block_count(&self) -> u64 {
        self.dev.block_count()
    }
    fn writable(&self) -> bool {
        EngineDevice::writable(&self.dev)
    }
    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<BlockError>> {
        self.before(false).map_err(map)?;
        let r = self.count.read(&mut self.dev.0, first.get(), buf);
        self.after(first.get(), r.map(|()| &*buf));
        r.map_err(map)
    }
    fn write_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<BlockError>> {
        self.before(true).map_err(map)?;
        let r = self.count.write(&mut self.dev.0, first.get(), buf);
        self.after(first.get(), r.map(|()| &[][..]));
        r.map_err(map)
    }
    fn flush(&mut self) -> Result<(), Error<BlockError>> {
        let r = self.dev.0.flush();
        self.after(0, r.map(|()| &[][..]));
        r.map_err(map)
    }
}

#[cfg(test)]
mod tests;
