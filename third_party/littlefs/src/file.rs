//! File data paths: inline files, CTZ files, copy-on-write flushes.

use crate::bd::{self, Cache};
use crate::ctz;
use crate::dir::{Attr, AttributeBatch, Bit, MDir, ReadDir, RecordKey, Src, StructureKind};
use crate::fs::{FILE, Fs, ParentState, Slot, bounded_index};
use crate::tag::*;
use crate::{Attribute, Buffer, Error, Result, SeekFrom, Storage};

pub(crate) const O_RDONLY: u16 = crate::OpenFlags::READ.bits() as u16;
pub(crate) const O_WRONLY: u16 = crate::OpenFlags::WRITE.bits() as u16;
pub(crate) const O_CREAT: u16 = crate::OpenFlags::CREATE.bits() as u16;
pub(crate) const O_EXCL: u16 = crate::OpenFlags::EXCL.bits() as u16;
pub(crate) const O_TRUNC: u16 = crate::OpenFlags::TRUNC.bits() as u16;
pub(crate) const O_APPEND: u16 = crate::OpenFlags::APPEND.bits() as u16;
pub(crate) const F_DIRTY: u16 = 0x4;
pub(crate) const F_DUSTY: u16 = 0x8;
pub(crate) const F_WRITING: u16 = 0x10;
pub(crate) const F_READING: u16 = 0x20;
pub(crate) const F_ERRED: u16 = 0x40;
/// After open the exclusive-create bit is free to track this file's attributes.
/// Rebinding clears this bit before a staged handle can publish again.
pub(crate) const F_ATTRS_CURRENT: u16 = O_EXCL;
/// After open the truncate bit records that this file has no stored attributes.
pub(crate) const F_ATTRS_FRESH: u16 = O_TRUNC;
/// Reserved across all slot types so pending edits can be found in one pass.
pub(crate) const F_PENDING_PARENT: u16 = 1 << 13;
/// This handle allocated the current CTZ block and knows its unwritten tail.
pub(crate) const F_ERASED_TAIL: u16 = 0x80;
/// A file pins its uncached inline source until the last byte is preserved.
/// Compaction tests this bit across all live slots, including directories.
pub(crate) const F_META_SOURCE: u16 = 1 << 12;

/// Per-handle private state (lives in the `File` handle).
#[repr(C)]
pub(crate) struct FileState<B> {
    /// Index of this handle in the mounted filesystem's table.
    pub slot: usize,
    pub off: u32,
    pub pos: u32,
    checkpoint: FileCheckpoint,
    pub cache: Cache<B>,
}

/// Positive offsets resume an interrupted suffix copy. A negative value
/// records a successful attribute sync and the limit used to check its buffers.
/// File offsets fit in 31 bits.
#[derive(Clone, Copy)]
struct FileCheckpoint(i32);

impl FileCheckpoint {
    const IDLE: Self = Self(0);
    fn synced_attributes(limit: u16) -> Self { Self(i32::MIN | i32::from(limit)) }

    fn attributes_valid_at(self, limit: u16) -> bool {
        // The sign-bit flip puts idle and resume offsets above every limit.
        ((self.0 ^ i32::MIN) as u32) <= u32::from(limit)
    }

    fn interrupted(self) -> bool { self.0 > 0 }

    fn attributes_match(self) -> bool { self.0 < 0 }

    fn forget_attributes(&mut self) { self.0 = self.0.max(0); }

    fn resume_at(self, pos: u32) -> u32 { (pos as i32).max(self.0) as u32 }

    fn finish_copy(&mut self) { self.0 = self.0.min(0); }
}

#[cfg(test)]
#[test]
fn attribute_validation_survives_only_compatible_limits() {
    let mut checkpoint = FileCheckpoint::synced_attributes(96);
    assert!(checkpoint.attributes_valid_at(96));
    assert!(checkpoint.attributes_valid_at(97));
    assert!(!checkpoint.attributes_valid_at(95));
    checkpoint.forget_attributes();
    assert!(!checkpoint.attributes_valid_at(96));
    assert_eq!(checkpoint.resume_at(12), 12);

    checkpoint = FileCheckpoint(72);
    checkpoint.forget_attributes();
    assert!(!checkpoint.attributes_valid_at(96));
    assert_eq!(checkpoint.resume_at(12), 72);
}

/// LOCAL: a name that no block of 128 bytes can hold is too long, on an empty volume; a short one is not.
#[cfg(test)]
#[test]
fn only_a_name_that_fits_nowhere_is_too_long() {
    use crate::{ram::RamStorage, Filesystem, OpenFlags};
    let mut image = std::vec![0u8; 128 * 64];
    let mut flash = RamStorage::<128>::new(&mut image);
    Filesystem::<_>::format(&mut flash).unwrap();
    let fs = Filesystem::<_>::mount(&mut flash).unwrap();
    let mut new = |len: usize| fs.open(std::string::String::from_utf8(std::vec![b'n'; len]).unwrap().as_str(), OpenFlags::WRITE | OpenFlags::CREATE).map(drop);
    assert_eq!(new(120), Err(Error::NameTooLong));
    assert_eq!(new(10), Ok(()));
}

impl<B: Buffer> FileState<B> {
    pub fn new(slot: usize) -> Self {
        FileState { slot, pos: 0, off: 0, checkpoint: FileCheckpoint::IDLE, cache: Cache::new() }
    }

    pub fn expose_attributes(&mut self) {
        self.checkpoint.forget_attributes();
    }

    // An inline buffer has no device window. Every real window starts
    // strictly before the end of a block, even on the largest geometry.
    const INLINE_OFFSET: u32 = u32::MAX;

    fn use_inline_buffer(&mut self) {
        self.cache.drop();
        self.cache.off = Self::INLINE_OFFSET;
    }

    fn is_inline(&self) -> bool {
        self.cache.off == Self::INLINE_OFFSET
    }
}

/// Resolve the entry and record its initial state before allocating a file cache.
pub(crate) struct OpenEntry {
    pub(crate) dir: ReadDir,
    pub(crate) id: u16,
    pub(crate) state: u16,
}

impl OpenEntry {
    pub const EMPTY: Self = Self { dir: MDir::NULL.cursor, id: 0, state: 0 };
}

struct OpenExtent {
    head: u32,
    size: u32,
    inline_off: u32,
}

enum OpenTarget<'a, B> {
    Handle(&'a mut FileState<B>),
    Entry(&'a mut OpenEntry),
}

type St<S> = FileState<<S as Storage>::Cache>;

/// Drain prepares for a cursor change. Sync publishes data and attributes.
pub(crate) enum FileAction<'a, 'buf> {
    Drain,
    Sync(&'a [Attribute<'buf>]),
}

pub(crate) type FileBarrier<'s, S, const N: usize> =
    fn(&mut Fs<'s, S, N>, &mut St<S>, FileAction<'_, '_>) -> Result<()>;

/// Whether the handle stays open after the synchronization barrier.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileEnd {
    Sync,
    Close,
}

/// The initial contents of a fresh file data block.
enum BlockSource<'a, B> {
    Data { block: u32, overlay: Option<&'a Cache<B>> },
    Inline(&'a FileState<B>),
    Links { head: u32 },
}

/// The same source extent is replayed if a destination block fails.
struct BlockCopy<'a, B> {
    src: BlockSource<'a, B>,
    range: core::ops::Range<u32>,
}

const ZEROS: [u8; 16] = [0; 16];

#[inline(never)]
fn validate_attr_sizes(max: u16, attrs: &[Attribute<'_>]) -> Result<()> {
    if attrs.iter().any(|a| a.buf.len() > usize::from(max)) {
        return Err(Error::NoSpace);
    }
    Ok(())
}

impl<'s, S: Storage, const N: usize> Fs<'s, S, N> {
    #[inline]
    fn fl(&mut self, i: usize) -> &mut u16 {
        &mut self.sl(i).flags
    }

    /// Mark the handle erred when `r` failed.
    fn erred(&mut self, i: usize, r: Result<()>) -> Result<()> {
        if r.is_err() {
            let flags = self.fl(i);
            *flags = (*flags & !F_ERASED_TAIL) | F_ERRED;
        }
        r
    }

    pub fn validate_attributes(&self, attrs: &[Attribute<'_>]) -> Result<()> {
        if attrs.is_empty() { return Ok(()); }
        validate_attr_sizes(self.attr_max, attrs)
    }

    pub fn file_open(&mut self, st: &mut St<S>, path: &[u8], flags: u16, attrs: &mut [Attribute<'_>]) -> Result<()> {
        self.resolve_open(OpenTarget::Handle(st), path, flags, attrs)
    }

    /// Complete the pathname lookup and any creation using only metadata state.
    #[inline(never)]
    pub fn open_entry(&mut self, path: &[u8], flags: u16, entry: &mut OpenEntry) -> Result<()> {
        self.resolve_open(OpenTarget::Entry(entry), path, flags, &mut [])
    }

    #[inline(always)]
    fn resolve_open(&mut self, mut out: OpenTarget<'_, S::Cache>, path: &[u8], flags: u16, read_attrs: &mut [Attribute<'_>]) -> Result<()> {
        // the caller has run `force_consistency` for writable opens
        let mut m = MDir::NULL;
        let mut id = 0u16;
        let mut name = path;
        let mut state = (flags & (O_RDONLY | O_WRONLY | O_APPEND)) | FILE;
        let mut inline_off = 0;
        let updating = flags & (O_WRONLY | O_CREAT | O_TRUNC) != 0;
        let (head, size) = match self.find_with_id(&mut m, &mut name, &mut id, updating) {
            Err(Error::NoEntry) if flags & O_CREAT != 0 => {
                self.create_file_entry(&mut m, &mut id, path, name)?;
                // A fresh entry has no attributes, including when it reuses
                // the ID of a removed file. Missing keys leave buffers alone.
                state |= F_ATTRS_FRESH;
                (INLINE, 0)
            }
            Err(e) => return Err(e),
            Ok(_) if flags & O_EXCL != 0 => return Err(Error::Exists),
            Ok(t) if t.type3() != REG => return Err(Error::IsDir),
            Ok(_) if flags & O_TRUNC != 0 => {
                state |= F_DIRTY;
                (INLINE, 0)
            }
            Ok(_) => match out {
                OpenTarget::Handle(ref mut st) => self.load_open_extent(st, &m, id, &mut state, &mut inline_off)?,
                OpenTarget::Entry(_) => (INLINE, 0),
            },
        };
        match out {
            OpenTarget::Handle(st) => self.bind_open(st, &m, id, state, OpenExtent { head, size, inline_off }, read_attrs),
            OpenTarget::Entry(entry) => {
                *entry = OpenEntry { dir: m.cursor, id, state };
                Ok(())
            }
        }
    }

    fn create_file_entry(&mut self, m: &mut MDir, id: &mut u16, path: &[u8], leaf: &[u8]) -> Result<()> {
        let name = self.new_name(leaf, false)?;
        let entry = u32::from(*id);
        let a = [
            Attr::tag(Tag::new(CREATE, entry, 0)),
            Attr::mem(Tag::new(REG, entry, name.len() as u32), name),
            Attr::tag(Tag::new(INLINESTRUCT, entry, 0)),
        ];
        // LOCAL: only a name that may not fit a pair of its own is to blame, which takes tiny blocks. 64: the entry's other
        // records and the end of the commit.
        let fits = name.len() + 64 <= Self::META_MAX as usize / 2;
        match self.commit_reach(m, &a) {
            Err(Error::NoSpace) if !fits => Err(Error::NameTooLong),
            Err(e) => Err(e),
            Ok(crate::dir::Reach::Local) => self.follow_split(m, id),
            Ok(_) => self.find_with_id(m, &mut { path }, id, true).map(|_| ()),
        }
    }

    #[inline(always)]
    fn load_inline_on_open(&mut self, st: &mut St<S>, dir: &ReadDir, offset: u32, len: u32) -> Result<()> {
        let dst = bd::head_mut(st.cache.buf.as_mut(), len as usize);
        self.read(dst.len() as u32, dir.pair[0], offset, dst)
    }

    #[inline(always)]
    fn load_open_extent(
        &mut self, st: &mut St<S>, dir: &ReadDir, id: u16, state: &mut u16, inline_off: &mut u32,
    ) -> Result<(u32, u32)> {
        let mut w = [0; 2];
        match self.entry_structure(dir, u32::from(id), &mut w)? {
            StructureKind::Inline => {
                let [offset, len] = w;
                if Slot::may_pin_inline::<S>() && len > Self::CACHE {
                    *inline_off = offset;
                    *state |= F_META_SOURCE;
                }
                self.load_inline_on_open(st, dir, offset, len)?;
                Ok((INLINE, len))
            }
            StructureKind::Ctz if w[0] != INLINE => Ok((w[0], w[1])),
            _ => Err(Error::Corrupt),
        }
    }

    /// Initialize the cache and publish the slot only after all reads succeed.
    pub fn open_contents(&mut self, st: &mut St<S>, entry: &OpenEntry, attrs: &mut [Attribute<'_>]) -> Result<()> {
        let OpenEntry { dir, id, mut state } = *entry;
        let mut inline_off = 0;
        let (head, size) = if state & (F_DIRTY | F_ATTRS_FRESH) != 0 {
            (INLINE, 0)
        } else {
            self.load_open_extent(st, &dir, id, &mut state, &mut inline_off)?
        };
        self.bind_open(st, &dir, id, state, OpenExtent { head, size, inline_off }, attrs)
    }

    #[inline(always)]
    fn bind_open(
        &mut self, st: &mut St<S>, dir: &ReadDir, id: u16, mut state: u16,
        extent: OpenExtent, read_attrs: &mut [Attribute<'_>],
    ) -> Result<()> {
        let OpenExtent { head, size, inline_off } = extent;
        if state & F_ATTRS_FRESH == 0 { self.read_file_attrs(dir, id, read_attrs)?; }
        // A new handle has an empty cache window. Only its kind changes.
        if head == INLINE { st.cache.off = FileState::<S::Cache>::INLINE_OFFSET; }
        let s = self.sl(st.slot);
        if s.flags == F_ERASED_TAIL && head == s.head && size == s.size {
            // A successfully closed writer left the erased frontier in this
            // slot. Allocation revokes it before the block can be reused.
            state |= F_ERASED_TAIL;
            st.off = s.write_size_or_dir_pos;
        }
        s.pair = dir.pair;
        s.id = id;
        s.flags = state;
        s.block = head;
        // A pinned source is the only open path that retains a payload offset.
        s.head = if inline_off != 0 { dir.pair[0] } else { head };
        s.whead = inline_off;
        s.size = size;
        Ok(())
    }

    pub fn read_file_attrs(&mut self, dir: &ReadDir, entry: u16, attrs: &mut [Attribute<'_>]) -> Result<()> {
        #[cfg(not(target_os = "none"))]
        if attrs.len() >= 4 {
            match self.read_attribute_batch(dir, entry, attrs) {
                // Preserve per-key handling if a device read reports NoEntry.
                Err(Error::NoEntry) => {}
                result => return result,
            }
        }
        let mut pending = attrs;
        while let Some((attr, rest)) = pending.split_first_mut() {
            if let Err(error) = self.get(dir, RecordKey::attribute(u32::from(entry), attr.ty), attr.buf) {
                if error != Error::NoEntry { return Err(error); }
            }
            pending = rest;
        }
        Ok(())
    }

    /// The inline cache always contains the prefix. A volume written with a
    /// larger cache may also have a suffix in the block pinned by this handle.
    fn get_read(&mut self, st: &St<S>, off: u32, out: &mut [u8]) -> Result<()> {
        let start = off as usize;
        // A wrapped end precedes the start and is rejected by the slice.
        if let Some(bytes) = st.cache.buf.as_ref().get(start..start.wrapping_add(out.len())) {
            bd::copy(out, bytes);
            return Ok(());
        }
        if !Slot::may_pin_inline::<S>() { return Err(Error::Corrupt); }
        let s = self.sl(st.slot);
        let (block, offset) = (s.head, s.whead + off);
        self.read(out.len() as u32, block, offset, out)
    }

    /// Materialize the selected range or a CTZ pointer table. Reads from the source
    /// propagate errors. Only a rejected destination retries on a new block.
    #[inline(always)]
    fn init_block<B: Buffer>(&mut self, dest: &mut Cache<B>, copy: &BlockCopy<'_, S::Cache>) -> Result<u32> {
        if bd::use_small_program_window::<S>() {
            self.initialize_block(&mut dest.program_view(), copy)
        } else {
            self.initialize_block(dest, copy)
        }
    }

    fn initialize_block(
        &mut self,
        dest: &mut impl bd::ProgramWindow,
        copy: &BlockCopy<'_, S::Cache>,
    ) -> Result<u32> {
        loop {
            let block = self.alloc()?;
            if self.program_block(dest, copy, block)?.is() {
                return Ok(block);
            }
        }
    }

    // Reserve the copy buffer after any allocation scan returns.
    #[inline(never)]
    fn program_block(
        &mut self,
        dest: &mut impl bd::ProgramWindow,
        copy: &BlockCopy<'_, S::Cache>,
        block: u32,
    ) -> Result<Bit> {
        match self.dev.erase(block) {
            Err(Error::Corrupt) => return Ok(Bit::No),
            result => result?,
        }
        let mut off = copy.range.start;
        let mut buf = [0; 16];
        while off < copy.range.end {
            let remaining = copy.range.end - off;
            let out = bd::head_mut(&mut buf, remaining as usize);
            let chunk: &[u8] = match &copy.src {
                BlockSource::Data { block, overlay } => {
                    bd::read(&mut self.dev, *overlay, &mut self.rcache, remaining, *block, off, out)?;
                    out
                }
                BlockSource::Inline(file) => {
                    self.get_read(file, off, out)?;
                    out
                }
                BlockSource::Links { head } => {
                    // Each link names the block from which to read the next.
                    let word = buf.first_chunk_mut::<4>().unwrap();
                    if off == 0 {
                        *word = head.to_le_bytes();
                    } else {
                        self.read(4, u32::from_le_bytes(*word), off - 4, word)?;
                    }
                    word
                }
            };
            match bd::prog_window(&mut self.dev, dest, Some(&mut self.rcache), block, off, chunk) {
                Err(Error::Corrupt) => {
                    dest.discard();
                    return Ok(Bit::No);
                }
                result => result?,
            }
            off += chunk.len() as u32;
        }
        Ok(Bit::Yes)
    }

    fn ctz_extend(&mut self, cache: &mut Cache<S::Cache>, head: u32, size: u32, off: &mut u32) -> Result<u32> {
        let mut end = size.saturating_sub(1);
        let index = ctz::index::<S>(&mut end);
        let used = if size == 0 { 0 } else { end + 1 };
        let (src, len) = if used == S::BLOCK_SIZE {
            (BlockSource::Links { head }, ctz::next_header_size(index))
        } else {
            (BlockSource::Data { block: head, overlay: None }, used)
        };
        let block = self.init_block(cache, &BlockCopy { src, range: 0..len })?;
        *off = len;
        Ok(block)
    }

    /// Before recycling a metadata member, move all outstanding snapshots of
    /// that member together. The old block remains readable until the last
    /// destination page has been verified.
    pub fn preserve_inline_block<B: Buffer>(&mut self, block: u32, cache: &mut Cache<B>) -> Result<()> {
        let pins = |s: &Slot| s.pins_inline::<S>() && s.head == block;
        let (mut start, mut end) = (S::BLOCK_SIZE, 0);
        for s in self.slots.iter().filter(|s| pins(s)) {
            start = start.min(s.whead);
            end = end.max(s.whead + s.size);
        }
        if end != 0 {
            // Advance the start to a program boundary if that saves an entire
            // cache window. The copy stays within the original physical span,
            // and the whole last window drains and verifies before rebinding.
            let capacity = B::SIZE as u32;
            let base = bd::align_down(start, capacity);
            let aligned = bd::align_down(start, S::PROG_SIZE);
            let len = bd::align_up(end - aligned, capacity);
            let start = if len >= end - base { base } else { aligned };
            let pages = start..start + len;
            let src = BlockSource::Data { block, overlay: None };
            let copy = self.init_block(cache, &BlockCopy { src, range: pages })?;
            for s in &mut self.slots {
                if pins(s) { s.head = copy; }
            }
        }
        Ok(())
    }

    /// Move the data written so far (`st.off` bytes) into a fresh block.
    fn file_relocate(&mut self, st: &mut St<S>) -> Result<()> {
        let slot_index = st.slot;
        let mut dest = Cache::new();
        let s = self.sl(slot_index);
        let inline = st.is_inline();
        let cached = inline && st.off < Self::CACHE;
        let source = if inline {
            BlockSource::Inline(st)
        } else {
            BlockSource::Data { block: s.block, overlay: Some(&st.cache) }
        };
        let prefix = if cached { 0 } else { st.off };
        let block = self.init_block(&mut dest, &BlockCopy { src: source, range: 0..prefix })?;
        if cached {
            // Reuse the old inline prefix as the first program window. A
            // smaller inline limit can force a middle edit into a data block.
            st.cache.block = block;
            st.cache.off = 0;
            st.cache.size = st.off;
        } else {
            st.cache = dest;
        }
        let s = self.sl(slot_index);
        if inline {
            s.write_size_or_dir_pos = 0;
        }
        s.block = block;
        s.flags |= F_WRITING | F_ERASED_TAIL;
        Ok(())
    }

    fn file_outline(&mut self, st: &mut St<S>, prefix: u32) -> Result<()> {
        st.off = prefix;
        self.alloc_ckpoint();
        self.file_relocate(st)
    }

    fn end_read(&mut self, st: &mut St<S>) -> u16 {
        let flags = self.fl(st.slot);
        let before = *flags;
        if before & F_READING != 0 {
            st.cache.drop();
            *flags &= !F_READING;
        }
        before
    }

    pub const READER: FileBarrier<'s, S, N> = Self::reader_barrier;
    pub const WRITER: FileBarrier<'s, S, N> = Self::plain_barrier;
    pub const WRITER_ATTRS: FileBarrier<'s, S, N> = Self::writer_barrier;

    fn reader_barrier(&mut self, st: &mut St<S>, _: FileAction<'_, '_>) -> Result<()> {
        self.end_read(st);
        Ok(())
    }

    fn plain_barrier(&mut self, st: &mut St<S>, action: FileAction<'_, '_>) -> Result<()> {
        match action {
            FileAction::Drain => self.file_flush(st),
            FileAction::Sync(_) => self.file_sync(st, &[]),
        }
    }

    fn writer_barrier(&mut self, st: &mut St<S>, action: FileAction<'_, '_>) -> Result<()> {
        match action {
            FileAction::Drain => self.file_flush(st),
            FileAction::Sync(attrs) => self.file_sync(st, attrs),
        }
    }

    pub fn file_flush(&mut self, st: &mut St<S>) -> Result<()> {
        let slot_index = st.slot;
        let flags = self.end_read(st);
        if flags & F_WRITING == 0 { return Ok(()); }
        self.resume_interrupted()?;
        let pos = st.pos;
        let size = self.sl(slot_index).size;
        st.pos = st.checkpoint.resume_at(pos);
        let result = self.finish_data(st, size);
        let end = core::mem::replace(&mut st.pos, pos);
        if let Err(error) = result {
            st.checkpoint = FileCheckpoint(end as i32);
            return Err(error);
        }
        st.checkpoint.finish_copy();
        let s = self.sl(slot_index);
        s.head = s.block;
        s.size = end;
        s.flags = (s.flags & !(F_WRITING | F_META_SOURCE)) | F_DIRTY;
        Ok(())
    }

    /// Bytes of the unmodified suffix that the next flush still has to copy.
    pub fn file_rest(&mut self, st: &St<S>) -> u32 {
        let s = self.sl(st.slot);
        if s.flags & F_WRITING == 0 { return 0; }
        s.size.saturating_sub(st.checkpoint.resume_at(st.pos))
    }

    /// Copy at most `max` bytes of that suffix. The place is kept as an
    /// interrupted copy keeps it, so every later flush goes on from there.
    pub fn file_settle(&mut self, st: &mut St<S>, max: u32) -> Result<()> {
        let rest = self.file_rest(st);
        // An inline value is in the cache whole; only a flush seals it.
        if rest <= max || self.sl(st.slot).head == INLINE { return Ok(()); }
        self.resume_interrupted()?;
        let pos = st.pos;
        let size = self.sl(st.slot).size;
        st.pos = st.checkpoint.resume_at(pos);
        let result = self.copy_suffix(st, size, size - rest + max);
        st.checkpoint = FileCheckpoint(core::mem::replace(&mut st.pos, pos) as i32);
        result
    }

    // Keep the suffix copy buffer off the stack while resuming a directory edit.
    #[inline(never)]
    fn finish_data(&mut self, st: &mut St<S>, size: u32) -> Result<()> {
        let s = self.sl(st.slot);
        if s.head == INLINE && st.pos < size {
            // An entire cached inline value is still in the first program
            // window. Include its unmodified suffix only when sealing it.
            st.cache.size = size;
            st.off = size;
            st.pos = size;
        }
        self.copy_suffix(st, size, size)?;
        loop {
            match bd::flush(&mut self.dev, &mut st.cache, Some(&mut self.rcache)) {
                Err(Error::Corrupt) => self.file_relocate(st)?,
                r => break r?,
            }
        }
        Ok(())
    }

    /// Copy the unmodified rest of the old file behind our writes, up to `end`.
    #[inline(never)]
    fn copy_suffix(&mut self, st: &mut St<S>, size: u32, end: u32) -> Result<()> {
        let s = self.sl(st.slot);
        let head = s.head;
        // An uncached inline payload occupies a range of one physical block.
        let start = if s.pins_inline::<S>() { s.whead } else { 0 };
        self.rcache.drop();
        let (mut rblock, mut roff) = (NULL, S::BLOCK_SIZE);
        let mut tmp = [0u8; 64];
        while st.pos < end {
            if roff == S::BLOCK_SIZE {
                roff = st.pos + start;
                rblock = ctz::find(&mut self.dev, &mut self.rcache, head, size + start, &mut roff)?;
            }
            // End the first chunk on a buffer boundary. CTZ skip pointers
            // often put the start of the payload a few bytes into a block.
            let room = tmp.len() as u32 - roff % tmp.len() as u32;
            let k = (end - st.pos).min(S::BLOCK_SIZE - roff).min(room);
            let chunk = bd::head_mut(&mut tmp, k as usize);
            bd::read(&mut self.dev, None, &mut self.rcache, k, rblock, roff, chunk)?;
            roff += k;
            self.flushed_write(st, chunk)?;
        }
        Ok(())
    }

    fn file_sync(&mut self, st: &mut St<S>, attrs: &[Attribute<'_>]) -> Result<()> {
        let slot_index = st.slot;
        // Access through File::attributes invalidates the proof. A lower
        // mounted limit also requires checking the borrowed buffers again.
        let limit = self.attr_max;
        let has_attributes = !attrs.is_empty();
        if has_attributes && !st.checkpoint.attributes_valid_at(limit) {
            validate_attr_sizes(limit, attrs)?;
        }
        let r = self.file_flush(st);
        self.erred(slot_index, r)?;
        let flags = *self.fl(slot_index);
        let dirty = flags & F_DIRTY != 0;
        if !dirty && !has_attributes {
            *self.fl(slot_index) &= !F_ERRED;
            return Ok(());
        }
        self.resume_interrupted()?;
        if self.sl(slot_index).pending_parent() { self.rebind_files()?; }
        // A successful sync covers this handle's buffers until the caller
        // exposes them or a directory edit invalidates the entry binding.
        // The parent descriptor may since have left the read cache.
        if pair_null(self.sl(slot_index).pair)
            || (!dirty && *self.fl(slot_index) & F_ATTRS_CURRENT != 0
                && st.checkpoint.attributes_match()) {
            *self.fl(slot_index) &= !F_ERRED;
            return Ok(());
        }
        if dirty && self.sl(slot_index).head != INLINE {
            // Make the CTZ data durable before publishing its head.
            self.rcache.drop();
            self.dev.inner.sync()?;
        }
        let r = if S::Cache::SIZE <= 32 {
            self.publish_after_recovery(st, flags, attrs)
        } else {
            self.publish_file(st, flags, attrs)
        };
        self.erred(slot_index, r)?;
        let mut state = *self.fl(slot_index);
        if has_attributes {
            // Publishing a fresh batch stages its parent binding. Finishing
            // that binding retires the proof that the entry had no attributes.
            st.checkpoint = FileCheckpoint::synced_attributes(limit);
            state |= F_ATTRS_CURRENT;
        }
        // A data commit fixes up other handles and consumes this writer's chain.
        let cleared = if dirty { F_DIRTY | F_ERRED | F_DUSTY } else { F_ERRED };
        *self.fl(slot_index) = state & !cleared;
        Ok(())
    }

    // Keep the metadata cursor and attribute batch out of the recovery frame
    // on small-cache builds.
    #[inline(never)]
    fn publish_after_recovery(&mut self, st: &St<S>, flags: u16, attrs: &[Attribute<'_>]) -> Result<()> {
        self.publish_file(st, flags, attrs)
    }

    /// Publish data and attributes together. An attribute-only change retains
    /// the current on-media structure, including data written by another handle.
    fn publish_file(&mut self, st: &St<S>, flags: u16, attrs: &[Attribute<'_>]) -> Result<()> {
        let mut m = MDir::NULL;
        let pair = self.sl(st.slot).pair;
        let parent = self.cached_parent(pair, &mut m);
        if parent.is_none() { self.fetch_view(&mut m, pair, true)?; }
        let slot = self.sl(st.slot);
        let id = u32::from(slot.id);
        let slot_flags = slot.flags;
        let mut values = AttributeBatch::new(attrs);
        let changed = !attrs.is_empty() && if slot_flags & F_ATTRS_FRESH != 0 {
            true
        } else if slot_flags & F_ATTRS_CURRENT != 0 && st.checkpoint.attributes_match() {
            false
        } else {
            self.select_attributes(&m, id, &mut values)?.is()
        };
        let dirty = flags & F_DIRTY != 0;
        if !dirty && !changed {
            // A fetched commit can be readable even after a failed barrier.
            if parent != Some(ParentState::Durable) {
                self.dev.inner.sync()?;
                self.cache_parent(&m, ParentState::Durable);
            }
            return Ok(());
        }
        let batch = Attr::batch(id, &values);
        let slot = self.sl(st.slot);
        let first = if !dirty {
            batch
        } else if slot.head == INLINE {
            Attr::mem(Tag::new(INLINESTRUCT, id, slot.size), bd::head(st.cache.buf.as_ref(), slot.size as usize))
        } else {
            Attr::new(Tag::new(CTZSTRUCT, id, 8), Src::Pair([slot.head, slot.size]))
        };
        if changed && dirty {
            self.commit(&mut m, &[first, batch])
        } else {
            self.commit(&mut m, &[first])
        }
    }

    pub fn file_finish(
        &mut self, st: &mut St<S>, attrs: &[Attribute<'_>], barrier: FileBarrier<'s, S, N>, end: FileEnd,
    ) -> Result<()> {
        let closing = end == FileEnd::Close;
        let slot_index = st.slot;
        // Close releases an erred handle. Explicit sync can retry the write.
        if closing && *self.fl(slot_index) & F_ERRED != 0 {
            *self.fl(slot_index) = 0;
            return Ok(());
        }
        let r = barrier(self, st, FileAction::Sync(attrs));
        if closing {
            let s = self.sl(slot_index);
            s.write_size_or_dir_pos = st.off;
            s.flags = if r.is_ok() { s.flags & F_ERASED_TAIL } else { 0 };
        }
        r
    }

    /// Release the handle as a close of an erred one does: nothing is written.
    pub fn file_abandon(&mut self, st: &St<S>) {
        *self.fl(st.slot) = 0;
    }

    pub fn file_read(&mut self, st: &mut St<S>, buf: &mut [u8], barrier: FileBarrier<'s, S, N>) -> Result<usize> {
        let slot_index = bounded_index(st.slot, N);
        let flags = self.slots[slot_index].flags;
        if flags & O_RDONLY == 0 {
            return Err(Error::BadFile);
        }
        if flags & F_WRITING != 0 {
            barrier(self, st, FileAction::Drain)?;
        }
        let slot = &mut self.slots[slot_index];
        slot.flags &= !F_ERASED_TAIL;
        let (head, fsize, inline) = (slot.head, slot.size, st.is_inline());
        if st.pos >= fsize {
            return Ok(0);
        }
        let size = buf.len().min((fsize - st.pos) as usize);
        let mut out = bd::head_mut(buf, size);
        if inline {
            self.get_read(st, st.pos, out)?;
            st.pos += size as u32;
            return Ok(size);
        }
        let mut block = slot.block;
        while !out.is_empty() {
            if slot.flags & F_READING == 0 || st.off == S::BLOCK_SIZE {
                let mut offset = st.pos;
                // Readers can share CTZ links without evicting their private payload windows.
                block = ctz::find(&mut self.dev, &mut self.rcache, head, fsize, &mut offset)?;
                slot.block = block;
                st.off = offset;
                slot.flags |= F_READING;
            }
            // Reload the saved block on Thumb-1 to keep fewer locals live.
            let source = if cfg!(armv6m) { slot.block } else { block };
            let n = bd::read_file_block(&mut self.dev, &mut st.cache, source, st.off, out)?;
            out = bd::tail_mut(out, n);
            st.off += n as u32;
            st.pos += n as u32;
        }
        Ok(size)
    }



    fn flushed_write(&mut self, st: &mut St<S>, data: &[u8]) -> Result<()> {
        // every failure while writing leaves the handle erred
        let r = self.flushed_write_raw(st, data);
        self.erred(st.slot, r)
    }

    #[inline(always)]
    fn flushed_write_raw(&mut self, st: &mut St<S>, data: &[u8]) -> Result<()> {
        let slot_index = st.slot;
        let inline_max = S::INLINE_MAX.min(self.attr_max.into());
        let s = self.sl(slot_index);
        let end = st.pos + data.len() as u32;
        if st.is_inline() {
            // The handle owns the complete value while it fits the inline limit.
            // Sync publishes its bytes and length in the same metadata commit.
            if end.max(s.size) <= inline_max {
                if !data.is_empty() {
                    let range = st.pos as usize..end as usize;
                    let dst = st.cache.buf.as_mut().get_mut(range).ok_or(Error::Corrupt)?;
                    dst.copy_from_slice(data);
                    s.size = s.size.max(end);
                    s.flags |= F_DIRTY;
                    st.pos = end;
                }
                return Ok(());
            }
            self.file_outline(st, st.pos)?;
        }
        let mut rest = data;
        while !rest.is_empty() {
            let s = self.sl(slot_index);
            // User data and a zero-filled gap may both start at the proven
            // frontier. The committed head owns the prefix of this block.
            if s.flags & F_WRITING == 0 && s.flags & F_ERASED_TAIL != 0 &&
                st.pos == s.size && bd::is_aligned(st.off, S::PROG_SIZE) {
                s.write_size_or_dir_pos = 0;
                s.flags |= F_WRITING;
            }
            if s.flags & F_WRITING == 0 || st.off == S::BLOCK_SIZE {
                if s.flags & F_WRITING == 0 && st.pos != 0 {
                    let (head, size) = (s.head, s.size);
                    self.sl(slot_index).block = ctz::find(&mut self.dev, &mut st.cache, head, size, &mut (st.pos - 1))?;
                    st.cache.drop();
                }
                self.alloc_ckpoint();
                let mut noff = 0;
                let previous = self.sl(slot_index).block;
                let nb = self.ctz_extend(&mut st.cache, previous, st.pos, &mut noff)?;
                let s = self.sl(slot_index);
                // Extending past the first block consumes every byte of
                // an inline source. Its offset can now hold a CTZ link.
                if s.pins_inline::<S>() {
                    s.flags &= !F_META_SOURCE;
                    s.head = INLINE;
                }
                s.whead = previous;
                s.write_size_or_dir_pos = st.pos;
                s.block = nb;
                s.flags |= F_ERASED_TAIL | F_WRITING;
                st.off = noff;
            }
            let diff = rest.len().min((S::BLOCK_SIZE - st.off) as usize);
            let now = bd::head(rest, diff);
            loop {
                let block = self.sl(slot_index).block;
                let r = bd::prog(&mut self.dev, &mut st.cache, Some(&mut self.rcache), block, st.off, now);
                match r {
                    Err(Error::Corrupt) => self.file_relocate(st)?,
                    r => break r?,
                }
            }
            st.pos += diff as u32;
            st.off += diff as u32;
            rest = bd::tail(rest, diff);
            self.alloc_ckpoint();
        }
        Ok(())
    }

    /// Write the zero-filled range between the current EOF and a new end.
    fn zero_extend(&mut self, st: &mut St<S>, start: u32, end: u32) -> Result<()> {
        st.pos = start;
        while st.pos < end {
            self.flushed_write(st, bd::head(&ZEROS, (end - st.pos) as usize))?;
        }
        Ok(())
    }

    pub fn file_write(&mut self, st: &mut St<S>, data: &[u8]) -> Result<()> {
        let slot_index = st.slot;
        let flags = *self.fl(slot_index);
        if flags & O_WRONLY == 0 {
            return Err(Error::BadFile);
        }
        self.resume_interrupted()?;
        if flags & F_READING != 0 || st.checkpoint.interrupted() {
            self.file_flush(st)?;
        }
        let size = self.sl(slot_index).size;
        if flags & O_APPEND != 0 && st.pos < size {
            st.pos = size;
        }
        if data.len() > self.file_max.saturating_sub(st.pos) as usize {
            return Err(Error::FileTooBig);
        }
        if *self.fl(slot_index) & F_WRITING == 0 && st.pos > size {
            self.zero_extend(st, size, st.pos)?;
        }
        self.flushed_write(st, data)?;
        *self.fl(slot_index) &= !F_ERRED;
        Ok(())
    }

    pub fn file_size(&mut self, st: &St<S>) -> u32 {
        let s = self.sl(st.slot);
        if s.flags & F_WRITING != 0 { st.pos.max(s.size) } else { s.size }
    }

    pub fn file_seek(&mut self, st: &mut St<S>, to: SeekFrom, barrier: FileBarrier<'s, S, N>) -> Result<u32> {
        let flags = *self.fl(st.slot);
        let npos = match to {
            SeekFrom::Start(o) => o,
            SeekFrom::Current(d) => st.pos.wrapping_add(d as u32),
            SeekFrom::End(d) => self.file_size(st).wrapping_add(d as u32),
        };
        if npos > self.file_max {
            return Err(Error::Invalid);
        }
        if st.pos == npos {
            return Ok(npos);
        }
        if flags & F_READING != 0 {
            // Only positions inside the current physical block can reuse it.
            // Near its beginning, the candidate offset might fall in the CTZ header.
            let off = npos.wrapping_sub(st.pos - st.off);
            if off < S::BLOCK_SIZE {
                let mut mapped = npos;
                ctz::index::<S>(&mut mapped);
                if off == mapped {
                    st.pos = npos;
                    st.off = off;
                    return Ok(npos);
                }
            }
        }
        barrier(self, st, FileAction::Drain)?;
        st.pos = npos;
        Ok(npos)
    }

    pub fn file_truncate(&mut self, st: &mut St<S>, size: u32) -> Result<()> {
        let slot_index = st.slot;
        if *self.fl(slot_index) & O_WRONLY == 0 {
            return Err(Error::BadFile);
        }
        if size > 0x7fff_ffff {
            return Err(Error::Invalid);
        }
        if size > self.file_max {
            return Err(Error::FileTooBig);
        }
        self.resume_interrupted()?;
        let pos = st.pos;
        let oldsize = self.file_size(st);
        if size < oldsize {
            let inline = size <= S::INLINE_MAX.min(self.attr_max.into());
            if st.is_inline() && !inline {
                // A volume written with a larger inline limit can contain
                // an inline file whose retained prefix needs a data block.
                self.file_outline(st, size)?;
                self.sl(slot_index).size = size;
                st.pos = size;
            } else {
                let mut head = INLINE;
                if size != 0 && !st.is_inline() {
                    self.file_flush(st)?;
                    let s = self.sl(slot_index);
                    let (old_head, old_len) = (s.head, s.size);
                    // An inline prefix is contained in the first CTZ block.
                    let mut offset = size - 1;
                    let block = ctz::find(&mut self.dev, &mut self.rcache, old_head, old_len, &mut offset)?;
                    if inline {
                        // A failed prefix read can also repurpose the cache.
                        *self.fl(slot_index) &= !F_ERASED_TAIL;
                        st.cache.drop();
                        self.read(size, block, 0, bd::head_mut(st.cache.buf.as_mut(), size as usize))?;
                    } else {
                        head = block;
                    }
                }
                let s = self.sl(slot_index);
                st.checkpoint = FileCheckpoint::IDLE;
                s.head = head;
                s.size = size;
                if inline { st.use_inline_buffer(); }
                // Flushing a dirty suffix may have allocated a new tail.
                // Its erased frontier belongs to the old length.
                s.flags = (s.flags & !(F_READING | F_WRITING | F_META_SOURCE | F_ERASED_TAIL)) | F_DIRTY;
                return Ok(());
            }
        } else if size > oldsize {
            // Keep an ongoing append in its current block; flushing it here
            // would force a needless copy of the partial block.
            if st.pos != oldsize || st.checkpoint.interrupted() || *self.fl(slot_index) & F_READING != 0 {
                self.file_flush(st)?;
            }
            self.zero_extend(st, oldsize, size)?;
            *self.fl(slot_index) &= !F_ERRED;
        }
        if st.pos != pos {
            self.file_flush(st)?;
            st.pos = pos;
        }
        Ok(())
    }
}
