//! Metadata pairs: fetch, lookup, traversal and the commit/compact/split/
//! relocate pipeline.

use core::num::NonZeroU32;

use crate::Attribute;
use crate::bd::{self, Cache, Cmp, align_up};
use crate::fs::Fs;
use crate::tag::*;
use crate::{Buffer, Error, Result, Storage};

/// The committed cursor needed to read the metadata log backwards.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct ReadDir {
    pub pair: [u32; 2],
    pub off: u32,
    pub etag: Tag,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct MDir {
    pub cursor: ReadDir,
    pub rev: u32,
    pub count: u16,
    pub erased: bool,
    pub split: bool,
    pub tail: [u32; 2],
}

impl core::ops::Deref for MDir {
    type Target = ReadDir;
    fn deref(&self) -> &Self::Target { &self.cursor }
}

impl core::ops::DerefMut for MDir {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.cursor }
}

impl MDir {
    pub const NULL: MDir = MDir {
        cursor: ReadDir { pair: [0; 2], off: 0, etag: Tag::ZERO }, rev: 0,
        count: 0, erased: false, split: false, tail: [0; 2],
    };

    /// Blocks zero and one anchor the metadata thread and cannot be replaced.
    fn anchored(&self) -> bool {
        self.pair[0] <= 1 || self.pair[1] <= 1
    }

    /// Starting point for walking the metadata thread from the superblock.
    pub const fn thread_start() -> MDir {
        let mut d = MDir::NULL;
        d.tail = [0, 1];
        d
    }
}

/// Verified source cursors kept for the duration of a metadata relink.
pub(crate) struct Survivors<'a> {
    current: &'a ReadDir,
    initial: &'a ReadDir,
}

impl Survivors<'_> {
    fn confirms(&self, actual: &ReadDir) -> bool {
        let same = |source: &ReadDir| source.off == actual.off && source.etag == actual.etag && pair_same(source.pair, actual.pair);
        same(self.current) || same(self.initial)
    }
}

const fn edit_kind(tag: Tag) -> u32 {
    let kind = tag.raw() & Tag::new(0x7ff, 0, 0).raw();
    // ARMv6-M can compare the type in its original bit position.
    if cfg!(armv6m) { kind } else { kind >> 20 }
}

/// Storage kind named by a directory entry, passed in registers alongside
/// `Error` while its two payload words fill an output slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum StructureKind {
    Directory = 0,
    Inline = 1,
    Ctz = 2,
    Unknown = 3,
}

/// Binary outcome passed in two registers alongside `Error`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum Bit {
    No = 0,
    Yes = 1,
}

impl Bit {
    #[inline(always)]
    pub const fn is(self) -> bool {
        matches!(self, Bit::Yes)
    }
}

/// Result of writing changes to a metadata pair.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum Outcome {
    Done = 0,
    Relocated = 1,
    Dropped = 2,
}

/// Scope affected by a metadata commit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum Reach {
    Local = 0,
    Thread = 1,
    Orphans = 2,
}

/// Pending attributes come last in a commit. Store the step function with the
/// list so data-only applications can discard the attribute replay code.
#[repr(C)]
pub(crate) struct AttributeBatch<'a> {
    // Put the input slice first so replay can load its two words together.
    items: &'a [Attribute<'a>],
    skipped: [u8; 32],
    step: for<'b> fn(&'b AttributeBatch<'b>, &mut usize) -> Option<&'b Attribute<'b>>,
}

impl<'a> AttributeBatch<'a> {
    pub fn new(items: &'a [Attribute<'a>]) -> Self {
        Self { items, skipped: [0; 32], step: Self::next }
    }

    #[cfg(not(target_os = "none"))]
    fn next_distinct<'b>(batch: &'b AttributeBatch<'b>, index: &mut usize) -> Option<&'b Attribute<'b>> {
        while let Some(item) = batch.items.get(*index) {
            *index += 1;
            if batch.skipped[usize::from(item.ty / 8)] & (1 << (item.ty % 8)) == 0 {
                return Some(item);
            }
        }
        None
    }

    fn next<'b>(batch: &'b AttributeBatch<'b>, index: &mut usize) -> Option<&'b Attribute<'b>> {
        while let Some(item) = batch.items.get(*index) {
            *index += 1;
            let tail = batch.items.get(*index..)?;
            let selected = batch.skipped[usize::from(item.ty / 8)] & (1 << (item.ty % 8)) == 0;
            if selected && !tail.iter().any(|later| later.ty == item.ty) {
                return Some(item);
            }
        }
        None
    }
}

enum AttributeScan<'a, 'buf> {
    Compare(&'a mut AttributeBatch<'buf>),
    #[cfg(not(target_os = "none"))]
    Read(&'a mut [Attribute<'buf>]),
}

/// Where the payload of an attribute in a commit or replay comes from.
#[derive(Clone, Copy)]
pub(crate) enum Src<'a> {
    Empty,
    Mem(&'a [u8]),
    Pair([u32; 2]),
    Disk(u32, u32),
    Attrs(&'a AttributeBatch<'a>),
}

#[derive(Clone, Copy)]
pub(crate) struct Attr<'a> {
    pub tag: Tag,
    pub src: Src<'a>,
}

impl<'a> Attr<'a> {
    #[inline(always)]
    pub const fn new(tag: Tag, src: Src<'a>) -> Self {
        Attr { tag, src }
    }
    #[inline(always)]
    pub const fn mem(tag: Tag, b: &'a [u8]) -> Self {
        Self::new(tag, Src::Mem(b))
    }
    #[inline(always)]
    pub const fn tag(tag: Tag) -> Self {
        Self::new(tag, Src::Empty)
    }
    /// `tag` if `cond`, else a no-op.
    #[inline(always)]
    pub const fn when(cond: bool, tag: Tag, src: Src<'a>) -> Self {
        Self::new(if cond { tag } else { Tag::NOOP }, src)
    }
    #[inline(always)]
    pub const fn batch(id: u32, batch: &'a AttributeBatch<'a>) -> Self {
        Self::new(Tag::new(USERATTR, id, 0), Src::Attrs(batch))
    }
}

/// Where a metadata pair contributes its on-disk global state.
pub(crate) enum StateTarget<'a> {
    DroppedPair,
    Accumulate(&'a mut GState),
}

/// A predecessor owns the tail link. A parent owns a directory entry
/// whose tag is needed to update that link after relocation.
pub(crate) enum Reference {
    Predecessor,
    Parent,
}

/// Record to match while scanning a metadata pair.
#[derive(Clone, Copy)]
pub(crate) enum Matcher<'a> {
    None,
    Superblock,
    // Borrow the caller's slice descriptor so both search keys carry one pointer.
    Name(&'a &'a [u8]),
    Pair(&'a [u32; 2]),
}

pub(crate) struct Commit<B> {
    cache: Cache<B>,
    block: u32,
    off: u32,
    ptag: Tag,
    crc: u32,
    begin: u32,
}

impl<B: crate::Buffer> Commit<B> {
    fn new(block: u32, off: u32, ptag: Tag) -> Self {
        Commit { cache: Cache::new(), block, off, ptag, crc: u32::MAX, begin: off }
    }

    /// Start a new log after an append, a split, or a rejected destination.
    fn reset_for_compaction(&mut self) {
        self.cache.drop();
        self.block = NULL;
        self.off = 0;
        self.begin = 0;
        self.ptag = Tag::ALL_ONES;
        self.crc = u32::MAX;
    }

    // Preserve the error and record its origin. A failed source read leaves
    // the destination address intact, so the caller can propagate the error.
    fn reject_destination(&mut self, error: Error) -> Error {
        self.block = NULL;
        error
    }

    fn program<S: Storage>(&mut self, dev: &mut bd::Media<'_, S>, data: &[u8]) -> Result<()> {
        bd::prog(dev, &mut self.cache, None, self.block, self.off, data).map_err(|e| self.reject_destination(e))
    }

    fn write<S: Storage>(&mut self, dev: &mut bd::Media<'_, S>, data: &[u8]) -> Result<()> {
        self.program(dev, data)?;
        self.off += data.len() as u32;
        self.crc = crc32(self.crc, data);
        Ok(())
    }
}

/// The range of records to replay after the four-byte revision.
#[derive(Clone, Copy)]
pub(crate) struct Log {
    pub block: u32,
    pub end: u32,
}

impl MDir {
    /// The final verified checksum and its padding contain no entry records.
    /// An allocated pair with no commit yet has only its revision.
    #[inline]
    pub fn log(&self) -> Log {
        Log { block: self.pair[0], end: self.off.saturating_sub(self.etag.disk_size()) }
    }
}

/// Position in a traversal over a log followed by pending attributes.
#[derive(Clone, Copy)]
struct Cursor<'a> {
    log: Log,
    /// Next element when the first pending change is a file's attribute list.
    user_index: usize,
    off: u32,
    ptag: Tag,
    attrs: &'a [Attr<'a>],
}

/// A complete lookahead bounds future ID shifts, including pending changes.
/// Only committed records are eligible for the ordered-suffix shortcut.
struct ReplayBounds {
    ordered_from: u32,
    remaining_shift: u32,
}

impl ReplayBounds {
    const UNKNOWN: Self = Self { ordered_from: u32::MAX, remaining_shift: u32::MAX };

    /// Expand the requested interval at both ends by the maximum remaining
    /// shift. A tag's ID is ten bits, so an expanded interval may wrap at zero.
    fn may_reach(&self, entry: u32, first: u32, count: u32) -> bool {
        let shift = self.remaining_shift;
        shift >= 512 || ((entry + shift).wrapping_sub(first) & 0x3ff) < count + 2 * shift
    }
}

const SPLIT_ENTRY_LIMIT: u16 = 0xff;

/// A reverse lookup compares type and optional entry ID. Its low byte holds
/// the wildcard bits of the type, in place of the unused payload length.
/// The high bit marks directory-wide keys, whose IDs are unaffected by splices.
#[derive(Clone, Copy)]
pub(crate) struct RecordKey(u32);

impl RecordKey {
    const GLOBAL: u32 = 1 << 31;
    const CHUNK: u32 = 0xff;

    pub const TAIL: Self = Self(Self::GLOBAL | Tag::new(TAIL, 0, Self::CHUNK).raw());
    const MOVE_STATE: Self = Self(Self::GLOBAL | Tag::new(MOVESTATE, 0, 0).raw());

    pub const fn exact(tag: Tag) -> Self { Self(tag.raw() & Tag::TYPE_ID_MASK) }

    #[inline(always)]
    pub const fn attribute(entry: u32, ty: u8) -> Self {
        debug_assert!(entry <= 0x3ff);
        Self(Tag::new(USERATTR | ty as u32, entry, 0).raw())
    }

    pub const fn name(id: u32) -> Self { Self(Tag::new(NAME, id, 0x7f).raw()) }

    const fn structure(id: u32) -> Self { Self(Tag::new(STRUCT, id, Self::CHUNK).raw()) }

    fn indexed(self) -> bool { self.0 & Self::GLOBAL == 0 }

    fn mask(self) -> u32 {
        // Extend the global flag across the word to select all ID bits.
        let wildcard_id = ((self.0 as i32 >> 31) as u32) & Tag::ID_MASK;
        let wildcard_type = (self.0 & Self::CHUNK) << 20;
        Tag::TYPE_ID_MASK ^ wildcard_id ^ wildcard_type
    }
}

/// A live record's payload follows its tag and the block revision.
struct Record {
    tag: Tag,
    offset: NonZeroU32,
}

enum ReplayTarget<'a, B> {
    Measure,
    Append(&'a mut Commit<B>),
    Compact(&'a mut Commit<B>),
}

/// What a compaction writes: entries `begin..end` of `source` (renumbered
/// from 0) with `attrs` applied.
#[derive(Clone, Copy)]
struct Range<'a> {
    attrs: &'a [Attr<'a>],
    source: Log,
    begin: u16,
    end: u16,
}

impl<'a> Range<'a> {
    /// Traversal yielding the live tags of this range.
    fn cursor(&self) -> Cursor<'a> {
        Cursor {
            log: self.source,
            user_index: 0,
            off: 4,
            ptag: Tag::ALL_ONES,
            attrs: self.attrs,
        }
    }
}

/// Map `Corrupt` to `Ok(None)` (retry elsewhere) and propagate other errors.
macro_rules! soft {
    ($e:expr, $($bad:path)|+) => {
        match $e {
            Ok(v) => Some(v),
            Err($($bad)|+) => None,
            Err(e) => return Err(e),
        }
    };
}

impl<'s, S: Storage, const N: usize> Fs<'s, S, N> {
    pub const META_MAX: u32 = S::METADATA_MAX;

    // ---- fetch -------------------------------------------------------------

    /// Read a revision or checksum. XOR-encoded tags use the opposite byte order.
    #[inline(never)]
    fn read_le32(&mut self, hint: u32, block: u32, off: u32) -> Result<u32> {
        if !Self::WRITABLE {
            return bd::read_word(&mut self.dev, &mut self.rcache, hint, block, off);
        }
        let mut word = [0; 4];
        self.read(hint, block, off, &mut word)?;
        Ok(u32::from_le_bytes(word))
    }

    fn do_match(&mut self, m: Matcher<'_>, tag: Tag, block: u32, off: u32) -> Result<Cmp> {
        let name = match m {
            Matcher::None => return Ok(Cmp::LESS),
            Matcher::Superblock => b"littlefs",
            Matcher::Name(name) => *name,
            Matcher::Pair(pair) => {
                let mut b = [0; 8];
                self.read(S::BLOCK_SIZE, block, off, &mut b)?;
                return Ok(if pair_eq(&pair_from(&b), pair) { Cmp::EQUAL } else { Cmp::LESS });
            }
        };
        let tsize = tag.size() as usize;
        let n = name.len().min(tsize);
        let res = bd::cmp(
            &mut self.dev,
            &mut self.rcache,
            n as u32,
            block,
            off,
            bd::head(name, n),
        )?;
        if !res.is_eq() {
            return Ok(res);
        }
        Ok(Cmp::diff(name.len().min(0x400), tsize))
    }

    /// Walk the log of `dir.pair[0]`, committing `dir`'s fields and
    /// `besttag` at every valid CRC. Stops at the first invalid tag.
    #[inline(never)]
    fn scan_log(
        &mut self,
        dir: &mut MDir,
        m: Matcher<'_>,
        besttag: &mut Tag,
    ) -> Result<()> {
        let mut next = 4;
        let mut fcrc = [0; 2];
        dir.erased = false;
        let mut ptag = Tag::ALL_ONES;
        let mut tempcount = 0u32;
        let mut temptail = [NULL; 2];
        let mut tempsplit = false;
        let mut tempbest = *besttag;
        let mut crc = crc32(u32::MAX, &dir.rev.to_le_bytes());
        let block = dir.pair[0];
        let (mask, target) = match m {
            Matcher::None => (0, 1),
            Matcher::Name(_) => (Tag::new(0x780, 0, 0).raw(), Tag::new(NAME, 0, 0).raw()),
            Matcher::Pair(_) => (Tag::new(0x7ff, 0, 0x3ff).raw(), Tag::new(DIRSTRUCT, 0, 8).raw()),
            Matcher::Superblock => (Tag::TYPE_ID_MASK, Tag::new(SUPERBLOCK, 0, 0).raw()),
        };
        loop {
            let off = next;
            if off > S::BLOCK_SIZE - 4 { return Ok(()); }
            // A verified commit advances dir.off to the next tag, which
            // often ends the log. Comparing offsets is smaller on ARMv6-M.
            let after_crc = if cfg!(armv6m) { off == dir.off } else { ptag.type2() == CCRC };
            let hint = if after_crc { 4 } else { S::BLOCK_SIZE };
            let word = self.read_le32(hint, block, off)?;
            let tag = Tag::decode(word, ptag);
            if !tag.is_valid() {
                let within_budget = Self::META_MAX == S::BLOCK_SIZE || dir.off < Self::META_MAX;
                if Self::WRITABLE && after_crc && within_budget && bd::is_aligned(dir.off, S::PROG_SIZE) {
                    // Media written with a smaller program unit may protect
                    // only a prefix of the unit we would program next.
                    if S::DISK_VERSION == crate::DiskVersion::V2_0 {
                        dir.erased = true;
                    } else if fcrc[0] >= S::PROG_SIZE {
                        let actual = self.crc(fcrc[0], block, dir.off, fcrc[0], u32::MAX)?;
                        dir.erased = actual == fcrc[1];
                    }
                }
                return Ok(());
            }
            crc = crc32(crc, &word.to_le_bytes());
            // A forward checksum belongs only to the commit that contains it.
            if after_crc { fcrc[0] = 0; }
            let bytes = tag.disk_size();
            if bytes > S::BLOCK_SIZE - off {
                return Ok(());
            }
            let payload = off + 4;
            next = off + bytes;
            ptag = tag;

            // The valid bit has already been checked. Decode the type once
            // and reuse its family and subtype for replay and CRC validation.
            let kind = tag.type3();
            let family = kind >> 8;
            const CRC_FAMILY: u32 = CCRC >> 8;
            const TAIL_FAMILY: u32 = TAIL >> 8;
            if family == CRC_FAMILY && kind & 0x080 == 0 {
                if bytes < 8 || crc != self.read_le32(S::BLOCK_SIZE, block, payload)? {
                    return Ok(());
                }
                ptag = Tag(ptag.raw() ^ ((kind & 1) << 31));
                // Only mount searches for the superblock. Accumulate its
                // allocation seed in the not-yet-active window cursor.
                if Self::WRITABLE && matches!(m, Matcher::Superblock) {
                    self.la.start = crc32(self.la.start, &crc.to_le_bytes());
                }
                if tempcount > 0x400 { return Err(Error::Corrupt); }
                *besttag = tempbest;
                dir.off = next;
                dir.etag = ptag;
                dir.count = tempcount as u16;
                dir.tail = temptail;
                dir.split = tempsplit;
                crc = u32::MAX;
                continue;
            }

            if family == TAIL_FAMILY || kind == FCRC {
                // Both records carry two little-endian words. Feed the same
                // bytes to the CRC and decoder, including on four-byte caches.
                if bytes != 12 { return Ok(()); }
                let mut t = [0; 8];
                self.read(S::BLOCK_SIZE, block, payload, &mut t)?;
                crc = crc32(crc, &t);
                if family == TAIL_FAMILY {
                    tempsplit = kind & 1 != 0;
                    temptail = pair_from(&t);
                } else {
                    fcrc = pair_from(&t);
                }
            } else {
                crc = self.crc(S::BLOCK_SIZE, block, payload, bytes - 4, crc)?;
            }

            if family == NAME >> 8 {
                tempcount = tempcount.max(tag.id() + 1);
            } else if family == SPLICE >> 8 {
                tempcount = tempcount.wrapping_add_signed(tag.splice());
                if tag.raw() == (Tag::new(DELETE, 0, 0).raw() | (Tag::ID_MASK & tempbest.raw())) {
                    tempbest = tempbest.with_invalid_set();
                } else if tempbest != Tag::ALL_ONES && (tag.raw() & Tag::ID_MASK) <= (tempbest.raw() & Tag::ID_MASK) {
                    tempbest = tempbest.with_id_delta(tag.splice());
                }
            }

            if tag.raw() & mask == target {
                let res = self.do_match(m, tag, block, payload)?;
                if res.is_eq() {
                    tempbest = tag;
                } else if (tag.raw() ^ tempbest.raw()) & Tag::TYPE_ID_MASK == 0 {
                    tempbest = Tag::ALL_ONES;
                } else if res.is_gt() && (tag.raw() & Tag::ID_MASK) <= (tempbest.raw() & Tag::ID_MASK) {
                    tempbest = tag.with_invalid_set();
                }
            }
        }
    }

    /// Follow `dir.tail` to its newest valid commit. On a miss the candidate
    /// retains the id of the first greater name or 0x3ff at the end of the log.
    /// Mutations bind to physical entry ids. If a read hides a later splice,
    /// that id can belong to a different file in the next successful scan.
    #[inline(always)]
    pub fn lookup_pair(&mut self, dir: &mut MDir, m: Matcher<'_>, updating: bool) -> Result<Tag> {
        self.lookup_pair_with(dir, m, updating, None)
    }

    #[inline(never)]
    fn lookup_pair_with(&mut self, dir: &mut MDir, m: Matcher<'_>, updating: bool, survivors: Option<&Survivors<'_>>) -> Result<Tag> {
        let pair = dir.tail;
        let bc = self.dev.block_count;
        if pair[0] == pair[1] || bd::outside_volume(pair[0].max(pair[1]), bc) {
            return Err(Error::Corrupt);
        }
        let mut retry = updating;
        loop {
            // A failed revision read supplies no seed for the commit CRC.
            // Keep the other physical address in the pair for future compaction.
            dir.pair = pair;
            let first = soft!(self.read_le32(4, pair[0], 0), Error::Corrupt);
            let second = soft!(self.read_le32(4, pair[1], 0), Error::Corrupt);
            let (mut preferred, mut standby) = match second {
                Some(b) if first.is_none_or(|a| b.wrapping_sub(a) as i32 > 0) => {
                    dir.pair = [pair[1], pair[0]];
                    (Some(b), first)
                }
                _ => (first, second),
            };
            let mut complete_reads = standby.is_some();
            dir.off = 0;
            while let Some(rev) = preferred {
                // A candidate becomes visible only with its own verified commit.
                let mut besttag = Tag::ALL_ONES;
                dir.rev = rev;
                // Read-only recovery can use the last commit verified before a bad read.
                let complete_member = match self.scan_log(dir, m, &mut besttag) {
                    Ok(()) => true,
                    Err(Error::Corrupt) if updating => break,
                    Err(Error::Corrupt) => false,
                    Err(error) => return Err(error),
                };
                complete_reads &= complete_member;

                // A relink can still reach a rejected standby. Its active log
                // must match the verified source from before the compaction.
                if !complete_reads && updating
                    && !survivors.is_some_and(|sources| sources.confirms(&dir.cursor))
                {
                    break;
                }
                if dir.off == 0 {
                    preferred = standby.take();
                    dir.pair = [dir.pair[1], dir.pair[0]];
                    continue;
                }
                if matches!(m, Matcher::Superblock) {
                    // A readable prefix can hide a pending namespace edit.
                    if !complete_reads { self.mark_partial_mount(); }
                } else {
                    // A move hides its source. Later ids stay physical, as in locate and iteration.
                    if self.gdisk.has_move_here(dir.pair) && self.gdisk.tag.id() == besttag.id() {
                        besttag = besttag.with_invalid_set();
                    }
                    // Reuse only a fully read preferred member with a verified append frontier.
                    if dir.erased && standby.is_some() && complete_reads && matches!(m, Matcher::Name(_)) {
                        self.remember_lookup(dir);
                    }
                }
                return Ok(besttag);
            }
            if !retry { return Err(Error::Corrupt); }
            retry = false;
        }
    }

    /// Start a cursor at an explicitly addressed pair.
    pub fn fetch(&mut self, dir: &mut MDir, pair: [u32; 2]) -> Result<()> {
        self.fetch_view(dir, pair, false)
    }

    /// Save the last complete cursor only after a successful physical scan.
    /// A read error after an early commit can hide a later valid update.
    #[cfg(feature = "migrate")]
    pub fn superblock_member(&mut self, block: u32, found: &mut MDir) -> Result<Bit> {
        let mut member = MDir::NULL;
        member.pair = [block, block ^ 1];
        member.rev = self.read_le32(4, block, 0)?;
        let mut best = Tag::ALL_ONES;
        self.scan_log(&mut member, Matcher::None, &mut best)?;
        if member.off == 0 { return Ok(Bit::No); }
        *found = member;
        Ok(Bit::Yes)
    }

    /// Rebuild an anchored standby without changing the active superblock.
    /// Preserve the record history (including splices and global state) in
    /// one commit. The first destination checksum covers all copied records.
    #[cfg(feature = "migrate")]
    pub fn restore_member(&mut self, active: &MDir) -> Result<()> {
        let [source, spare] = active.pair;
        let mut dest = self.snapshot_begin(spare, active.rev.wrapping_sub(1))?;
        let mut source_crc = crc32(u32::MAX, &active.rev.to_le_bytes());
        let mut previous = Tag::ALL_ONES;
        let mut off = 4;
        let mut scratch = [0; 16];
        while off < active.off {
            let remaining = active.off - off;
            if remaining < 4 { return Err(Error::Corrupt); }
            let word = self.read_le32(remaining, source, off)?;
            let tag = Tag::decode(word, previous);
            let span = tag.disk_size();
            if !tag.is_valid() || span > remaining { return Err(Error::Corrupt); }
            source_crc = crc32(source_crc, &word.to_le_bytes());
            let end = off + span;
            off += 4;
            previous = tag;
            if tag.type2() == CCRC {
                if span < 8 || self.read_le32(4, source, off)? != source_crc {
                    return Err(Error::Corrupt);
                }
                source_crc = u32::MAX;
                previous = Tag(previous.raw() ^ ((tag.chunk() & 1) << 31));
                off = end;
                continue;
            }
            let copy = tag.type3() != FCRC;
            if copy {
                dest.write(&mut self.dev, &tag.encode(dest.ptag))?;
                dest.ptag = tag;
            }
            while off < end {
                let bytes = bd::head_mut(&mut scratch, (end - off) as usize);
                self.read(end - off, source, off, bytes)?;
                source_crc = crc32(source_crc, bytes);
                if copy { dest.write(&mut self.dev, bytes)?; }
                off += bytes.len() as u32;
            }
        }
        if previous != active.etag || previous.type2() != CCRC { return Err(Error::Corrupt); }
        // The validated source may predate a smaller metadata_max setting.
        // Its payload fits the physical block after discarding the old CRCs.
        self.commit_crc_to(&mut dest, S::BLOCK_SIZE).map(|_| ())
    }

    pub fn fetch_view(&mut self, dir: &mut MDir, pair: [u32; 2], updating: bool) -> Result<()> {
        dir.tail = pair;
        self.fetch_tail(dir, updating)
    }

    /// Advance an existing directory cursor through its current tail link.
    pub fn fetch_tail(&mut self, dir: &mut MDir, updating: bool) -> Result<()> {
        self.fetch_tail_with(dir, updating, None)
    }

    pub fn fetch_tail_with(&mut self, dir: &mut MDir, updating: bool, survivors: Option<&Survivors<'_>>) -> Result<()> {
        self.lookup_pair_with(dir, Matcher::None, updating, survivors).map(|_| ())
    }

    // ---- lookup ------------------------------------------------------------

    pub(crate) fn previous_tag(&mut self, block: u32, off: u32, tag: Tag) -> Result<Tag> {
        let encoded = self.read_le32(bd::reverse_word_hint::<S>(), block, off)?;
        Ok(Tag::decode(encoded, tag).with_valid_cleared())
    }

    /// Shorten the log used to enumerate structures in descending entry order.
    /// Only a structure or splice at or below `entry` can affect a remaining
    /// lookup. Leave that record for `locate` to interpret with its splice rules.
    pub fn trim_structure_log(&mut self, log: &mut ReadDir, entry: u32) -> Result<()> {
        while log.etag.id() > entry || !matches!(log.etag.type1(), STRUCT | SPLICE) {
            let bytes = log.etag.disk_size();
            if log.off < 4 + bytes { break; }
            log.off -= bytes;
            log.etag = self.previous_tag(log.pair[0], log.off, log.etag)?;
        }
        Ok(())
    }

    /// Find the newest live record. Only stepping to a predecessor reads
    /// another encoded word.
    fn locate(&mut self, dir: &ReadDir, key: RecordKey) -> Result<Record> {
        let gmask = key.mask();
        let mut off = dir.off;
        let mut ntag = dir.etag;
        let mut want = key.0;
        // A pending move hides its source entry, as in `lookup_pair`.
        if self.gdisk.has_move_here(dir.pair) && key.indexed() && self.gdisk.tag.id() == Tag(want).id() {
            return Err(Error::NoEntry);
        }
        loop {
            let bytes = ntag.disk_size();
            if off < 4 + bytes { break; }
            off -= bytes;
            let tag = ntag;
            if key.indexed() && tag.type1() == SPLICE && (tag.raw() & Tag::ID_MASK) <= (want & Tag::ID_MASK) {
                if tag.raw() == (Tag::new(CREATE, 0, 0).raw() | (want & Tag::ID_MASK)) {
                    return Err(Error::NoEntry);
                }
                want = Tag(want).with_id_delta(-tag.splice()).raw();
            }
            if (tag.raw() ^ want) & gmask == 0 {
                if tag.is_delete() {
                    return Err(Error::NoEntry);
                }
                let offset = NonZeroU32::new(off + 4).ok_or(Error::Corrupt)?;
                return Ok(Record { tag, offset });
            }
            ntag = self.previous_tag(dir.pair[0], off, tag)?;
        }
        Err(Error::NoEntry)
    }

    /// Read a record and return its stored tag. Pad unused output with zeros.
    /// Callers that need the current entry ID already have it in the lookup key.
    pub fn get(&mut self, dir: &ReadDir, key: RecordKey, buf: &mut [u8]) -> Result<Tag> {
        let record = self.locate(dir, key)?;
        self.read_payload(dir.pair[0], record.offset.get(), record.tag, buf)?;
        Ok(record.tag)
    }

    #[inline(always)]
    fn read_payload(&mut self, block: u32, off: u32, tag: Tag, buf: &mut [u8]) -> Result<()> {
        let n = (tag.size() as usize).min(buf.len());
        let (data, pad) = buf.split_at_mut_checked(n).unwrap_or((&mut [], &mut []));
        self.read(n as u32, block, off, data)?;
        pad.fill(0);
        Ok(())
    }

    /// Take over the gstate of `dir` (about to be dropped) into `gdelta`.
    #[inline(always)]
    pub fn steal_gstate(&mut self, dir: &MDir) -> Result<()> {
        self.combine_state(dir, StateTarget::DroppedPair)
    }

    #[inline(never)]
    pub fn combine_state(&mut self, dir: &MDir, target: StateTarget<'_>) -> Result<()> {
        let mut b = [0; 12];
        match self.get(dir, RecordKey::MOVE_STATE, &mut b) {
            Ok(_) => {
                let accumulator = match target {
                    StateTarget::DroppedPair => &mut self.gdelta,
                    StateTarget::Accumulate(delta) => delta,
                };
                accumulator.xor(&GState::from_le(&b));
            }
            Err(Error::NoEntry) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    pub fn entry_structure(&mut self, dir: &ReadDir, id: u32, words: &mut [u32; 2]) -> Result<StructureKind> {
        let Record { tag, offset } = self.locate(dir, RecordKey::structure(id))?;
        let offset = offset.get();
        // The lookup mask already establishes the structure class.
        let kind = tag.chunk();
        if kind == INLINESTRUCT - STRUCT {
            words[0] = offset;
            words[1] = tag.size();
            return Ok(StructureKind::Inline);
        }
        if kind > CTZSTRUCT - STRUCT {
            return Ok(StructureKind::Unknown);
        }
        if tag.size() != 8 {
            return Err(Error::Corrupt);
        }
        let mut bytes = [0; 8];
        self.read(8, dir.pair[0], offset, &mut bytes)?;
        *words = pair_from(&bytes);
        Ok(if kind == DIRSTRUCT - STRUCT { StructureKind::Directory } else { StructureKind::Ctz })
    }

    fn attribute_matches(&mut self, dir: &ReadDir, entry: u32, item: &Attribute<'_>) -> Result<Bit> {
        let key = RecordKey::attribute(entry, item.ty);
        match self.locate(dir, key) {
            Ok(record) if record.tag.size() as usize == item.buf.len() => {
                bd::cmp(&mut self.dev, &mut self.rcache,
                    item.buf.len() as u32, dir.pair[0], record.offset.get(), item.buf)
                    .map(|value| if value.is_eq() { Bit::Yes } else { Bit::No })
            }
            Ok(_) | Err(Error::NoEntry) => Ok(Bit::No),
            Err(error) => Err(error),
        }
    }

    /// Select the changed keys before committing. Replaying this selection
    /// during a split or relocation never consults the old directory again.
    pub fn select_attributes(
        &mut self, dir: &ReadDir, entry: u32, batch: &mut AttributeBatch<'_>,
    ) -> Result<Bit> {
        if Self::CAN_HOLD_FULL_RUN {
            return self.scan_attributes(dir, entry, AttributeScan::Compare(batch));
        }
        let mut index = 0;
        let mut changed = false;
        while let Some(item) = AttributeBatch::next(batch, &mut index) {
            let key = item.ty;
            if self.attribute_matches(dir, entry, item)?.is() {
                batch.skipped[usize::from(key / 8)] |= 1 << (key % 8);
            } else {
                changed = true;
            }
        }
        Ok(if changed { Bit::Yes } else { Bit::No })
    }

    #[cfg(not(target_os = "none"))]
    pub fn read_attribute_batch(
        &mut self, dir: &ReadDir, entry: u16, attrs: &mut [Attribute<'_>],
    ) -> Result<()> {
        self.scan_attributes(dir, u32::from(entry), AttributeScan::Read(attrs)).map(|_| ())
    }

    /// Visit the latest record for each requested key in one backward pass.
    fn scan_attributes(
        &mut self, dir: &ReadDir, entry: u32, mut target: AttributeScan<'_, '_>,
    ) -> Result<Bit> {
        let items = match &target {
            AttributeScan::Compare(batch) => batch.items,
            #[cfg(not(target_os = "none"))]
            AttributeScan::Read(items) => items,
        };
        if items.is_empty() { return Ok(Bit::No); }
        if self.gdisk.has_move_here(dir.pair) && self.gdisk.tag.id() == entry {
            return Ok(Bit::Yes);
        }
        // A consecutive run maps each key directly to a descriptor, even
        // through the wrap at 255. Keep the linear lookup on bare metal.
        #[cfg(not(target_os = "none"))]
        let first_key = if (16..=256).contains(&items.len()) {
            items.first().map(|item| item.ty).filter(|&first| {
                items.iter().enumerate().all(|(i, item)| item.ty == first.wrapping_add(i as u8))
            })
        } else { None };
        let mut pending = [0; 32];
        // The low half counts unresolved keys. The high bit records a change.
        const CHANGED: u32 = 1 << 31;
        let mut progress = 0u32;
        for item in items {
            let key = item.ty;
            let byte = &mut pending[usize::from(key / 8)];
            let bit = 1 << (key % 8);
            progress += u32::from(*byte & bit == 0);
            *byte |= bit;
        }
        // The bitmap already establishes uniqueness for any input order.
        #[cfg(not(target_os = "none"))]
        if items.len() >= 16 && progress as usize == items.len() {
            if let AttributeScan::Compare(batch) = &mut target {
                batch.step = AttributeBatch::next_distinct;
            }
        }
        let block = dir.pair[0];
        let mut want = Tag::new(USERATTR, entry, 0);
        let mut off = dir.off;
        let mut tag = dir.etag;
        loop {
            let bytes = tag.disk_size();
            if off < 4 + bytes { return Ok(Bit::Yes); }
            off -= bytes;
            if tag.type1() == SPLICE && (tag.raw() & Tag::ID_MASK) <= (want.raw() & Tag::ID_MASK) {
                if tag.raw() == (Tag::new(CREATE, 0, 0).raw() | (want.raw() & Tag::ID_MASK)) { return Ok(Bit::Yes); }
                want = want.with_id_delta(-tag.splice());
            }
            // The zero-length query lets one subtraction compare the ID and
            // extract the relative type even if a splice shifted the query.
            let difference = Tag(tag.raw().wrapping_sub(want.raw()));
            if difference.raw() & Tag::new(0x700, 0x3ff, 0).raw() == 0 {
                let key = difference.chunk() as u8;
                let index = usize::from(key / 8);
                let bit = 1 << (key % 8);
                if pending[index] & bit != 0 {
                    // A deletion also resolves the key and hides older values.
                    pending[index] &= !bit;
                    progress -= 1;
                    match &mut target {
                        AttributeScan::Compare(batch) => {
                            #[cfg(not(target_os = "none"))]
                            let item = if let Some(first) = first_key {
                                batch.items.get(usize::from(key.wrapping_sub(first)))
                            } else {
                                batch.items.iter().rfind(|item| item.ty == key)
                            }.ok_or(Error::Corrupt)?;
                            #[cfg(target_os = "none")]
                            let item = batch.items.iter().rfind(|item| item.ty == key).ok_or(Error::Corrupt)?;
                            let len = tag.size();
                            if !tag.is_delete() && item.buf.len() == len as usize &&
                                bd::cmp(&mut self.dev, &mut self.rcache, len, block, off + 4, item.buf)?.is_eq() {
                                batch.skipped[index] |= bit;
                            } else {
                                progress |= CHANGED;
                            }
                        }
                        #[cfg(not(target_os = "none"))]
                        AttributeScan::Read(items) => {
                            if !tag.is_delete() {
                                if let Some(first) = first_key {
                                    let item = items.get_mut(usize::from(key.wrapping_sub(first))).ok_or(Error::Corrupt)?;
                                    self.read_payload(block, off + 4, tag, item.buf)?;
                                } else {
                                    for item in items.iter_mut().filter(|item| item.ty == key) {
                                        self.read_payload(block, off + 4, tag, item.buf)?;
                                    }
                                }
                            }
                        }
                    }
                    if progress as u16 == 0 {
                        return Ok(if progress != 0 { Bit::Yes } else { Bit::No });
                    }
                }
            }
            tag = self.previous_tag(block, off, tag)?;
        }
    }

    // ---- traversal ---------------------------------------------------------

    #[inline(never)]
    /// Read one record, expanding caller-owned file attributes into ordinary
    /// user tags so filtering and writing see the same sequence.
    fn next<'a>(&mut self, c: &mut Cursor<'a>, src: Option<&mut Src<'a>>) -> Result<()> {
        let off = c.off;
        let (tag, source) = if off < c.log.end {
            // Read ahead through adjacent tag headers up to the end of the committed log.
            let hint = c.log.end - off;
            let tag = Tag::decode(self.read_le32(hint, c.log.block, off)?, c.ptag).with_invalid_set();
            c.off = off.saturating_add(tag.disk_size());
            (tag, Src::Disk(c.log.block, off + 4))
        } else {
            let Some((a, rest)) = c.attrs.split_first() else {
                c.ptag = Tag::ZERO;
                return Ok(());
            };
            match a.src {
                Src::Attrs(list) => {
                    let Some(item) = (list.step)(list, &mut c.user_index) else {
                        c.ptag = Tag::ZERO;
                        return Ok(());
                    };
                    (Tag(a.tag.raw() | Tag::new(u32::from(item.ty), 0, item.buf.len() as u32).raw()), Src::Mem(item.buf))
                }
                other => {
                    c.attrs = rest;
                    (a.tag, other)
                }
            }
        };
        if let Some(out) = src { *out = source; }
        c.ptag = tag;
        Ok(())
    }

    // A complete run of 255 empty files needs at least a one-byte name, a
    // name tag and a structure tag per file, plus the revision and checksum.
    // On smaller geometries keep the bounded linear filter alone.
    pub(crate) const CAN_HOLD_FULL_RUN: bool =
        cfg!(not(target_os = "none")) && Self::META_MAX >= 4 + SPLIT_ENTRY_LIMIT as u32 * (4 + 1 + 4) + 8;

    /// Scan the rest of a traversal for tags that supersede `ftag`; returns
    /// `ftag` with its id adjusted for later creates/deletes, or `Tag::ZERO` (noop).
    #[inline(never)]
    fn filter_rest(&mut self, from: &Cursor<'_>, mut ftag: Tag, bounds: &mut ReplayBounds) -> Result<Tag> {
        // Batch entries are unique and final. A no-op has no entry id to
        // renumber, including when replaying a reserved type from disk.
        if from.user_index != 0 || ftag.type3() == NOOP { return Ok(ftag); }
        let mut rest = *from;
        let infer_bounds = Self::CAN_HOLD_FULL_RUN && bounds.ordered_from == u32::MAX;
        let mut suffix = rest.off;
        let mut remaining_shift = 0u32;
        let mut previous = 0;
        loop {
            let off = rest.off;
            // An attribute batch ends the replay. Check its keys directly
            // once the candidate's entry ID has absorbed the earlier splices.
            if Self::CAN_HOLD_FULL_RUN && off >= rest.log.end {
                if let Some(Attr { tag: base, src: Src::Attrs(batch) }) = rest.attrs.first() {
                    if (ftag.raw() ^ base.raw()) & Tag::new(0x700, 0x3ff, 0).raw() == 0 {
                        let key = ftag.chunk() as u8;
                        let selected = batch.skipped[usize::from(key / 8)] & (1 << (key % 8)) == 0;
                        if selected && batch.items.iter().any(|item| item.ty == key) {
                            return Ok(Tag::ZERO);
                        }
                    }
                    break;
                }
            }
            self.next(&mut rest, None)?;
            let tag = rest.ptag;
            if tag == Tag::ZERO {
                if !Self::CAN_HOLD_FULL_RUN { return Ok(ftag); }
                break;
            }
            if infer_bounds && tag.type1() == SPLICE {
                remaining_shift = remaining_shift.saturating_add(tag.splice().unsigned_abs());
            }
            let entry = tag.id();
            if Self::CAN_HOLD_FULL_RUN && off < rest.log.end {
                if tag.type1() >= CCRC { continue; }
                if off >= bounds.ordered_from && entry > ftag.id() {
                    rest.off = rest.log.end;
                    continue;
                }
                if entry < previous { suffix = off; }
                previous = entry;
            }
            let selected = ftag.id();
            // Only a splice at or before the candidate, or a later value for
            // the same entry, can change what is replayed.
            if entry > selected { continue; }
            if tag.type1() == SPLICE {
                let diff = tag.splice();
                if entry == selected && diff == -1 { return Ok(Tag::ZERO); }
                ftag = ftag.with_id_delta(diff);
            } else if entry == selected && !matches!(tag.type3(), NOOP | FROM_MOVE) {
                let difference = Tag(tag.raw() ^ ftag.raw()).type3();
                if difference == 0 || (difference < 0x100 && tag.type3() & 0x100 == 0) { return Ok(Tag::ZERO); }
            }
        }
        if infer_bounds {
            bounds.ordered_from = suffix;
            bounds.remaining_shift = remaining_shift;
        }
        Ok(ftag)
    }

    /// Replay pending changes, optionally filtering to the live entries of a range.
    /// Without a destination commit, stop as soon as the range exceeds the
    /// compacted data budget. Device errors propagate in each mode.
    fn traverse<B: Buffer>(&mut self, r: &Range<'_>, mut target: ReplayTarget<'_, B>) -> Result<Bit> {
        let filter = !matches!(target, ReplayTarget::Append(_));
        let mut room = Self::META_MAX.saturating_sub(40).min(align_up(Self::META_MAX / 2, S::PROG_SIZE));
        let mut cur = r.cursor();
        // A move tag holds both the source entry and its destination in the output.
        let mut move_tag = Tag::ZERO;
        let mut bounds = ReplayBounds::UNKNOWN;
        let mut remaining_attrs = None;
        loop {
            let mut src = Src::Empty;
            self.next(&mut cur, Some(&mut src))?;
            let mut tag = cur.ptag;
            if tag == Tag::ZERO {
                let Some(tail) = remaining_attrs.take() else { return Ok(Bit::Yes); };
                cur.attrs = tail;
                move_tag = Tag::ZERO;
                bounds = ReplayBounds::UNKNOWN;
                continue;
            }
            if filter || move_tag != Tag::ZERO {
                if tag.raw() & Tag::new(0x400, 0, 0).raw() != 0 {
                    if Self::CAN_HOLD_FULL_RUN && tag.type1() == SPLICE && bounds.remaining_shift != u32::MAX {
                        bounds.remaining_shift -= tag.splice().unsigned_abs();
                    }
                    continue;
                }
                if tag.is_delete() || (move_tag != Tag::ZERO && tag.raw() & Tag::new(STRUCT, 0, 0).raw() == 0) { continue; }
                if Self::CAN_HOLD_FULL_RUN {
                    let (first, count) = if move_tag != Tag::ZERO {
                        (move_tag.size(), 1)
                    } else {
                        (u32::from(r.begin), u32::from(r.end - r.begin))
                    };
                    if !bounds.may_reach(tag.id(), first, count) { continue; }
                }
                tag = self.filter_rest(&cur, tag, &mut bounds)?;
                let entry = tag.id();
                if move_tag != Tag::ZERO {
                    if entry != move_tag.size() { continue; }
                    tag = Tag((tag.raw() & !Tag::ID_MASK) | (move_tag.raw() & Tag::ID_MASK));
                } else {
                    if !(r.begin..r.end).contains(&(entry as u16)) { continue; }
                    tag = Tag(tag.raw().wrapping_sub(Tag::new(0, u32::from(r.begin), 0).raw()));
                }
            }
            if tag.type3() == NOOP { continue; }
            match (tag.type3(), src) {
                (FROM_MOVE, Src::Pair([block, end])) => {
                    bounds = ReplayBounds::UNKNOWN;
                    move_tag = tag;
                    // A move is a pending attribute, after the parent log.
                    // Only its remaining attributes need to resume afterwards.
                    remaining_attrs = Some(cur.attrs);
                    cur = Cursor {
                        log: Log { block, end },
                        user_index: 0,
                        off: 4,
                        ptag: Tag::ALL_ONES,
                        attrs: &[],
                    };
                }
                (FROM_MOVE | FROM_USERATTRS, _) => {}
                (_, src) => match &mut target {
                    ReplayTarget::Append(c) | ReplayTarget::Compact(c) => self.write_record(c, tag, src, Self::META_MAX)?,
                    ReplayTarget::Measure => {
                        let Some(left) = room.checked_sub(tag.disk_size()) else { return Ok(Bit::No); };
                        room = left;
                    }
                },
            }
        }
    }

    // ---- commit primitives ---------------------------------------------------

    #[cfg(feature = "migrate")]
    pub(crate) fn snapshot_begin(&mut self, block: u32, revision: u32) -> Result<Commit<S::Cache>> {
        self.rcache.drop();
        self.dev.erase(block)?;
        let mut c = Commit::new(block, 0, Tag::ALL_ONES);
        c.write(&mut self.dev, &revision.to_le_bytes())?;
        Ok(c)
    }

    pub(crate) fn commit_attr<B: Buffer>(&mut self, c: &mut Commit<B>, tag: Tag, src: Src<'_>) -> Result<()> {
        self.write_record(c, tag, src, Self::META_MAX)
    }

    fn write_record<B: Buffer>(&mut self, c: &mut Commit<B>, tag: Tag, src: Src<'_>, limit: u32) -> Result<()> {
        let ds = tag.disk_size();
        if c.off.checked_add(ds).is_none_or(|end| end > limit.saturating_sub(8)) {
            return Err(c.reject_destination(Error::NoSpace));
        }
        let tag = tag.with_valid_cleared();
        c.write(&mut self.dev, &tag.encode(c.ptag))?;
        c.ptag = tag;
        let n = ds - 4;
        let encoded;
        let payload = match src {
            Src::Pair(pair) => {
                debug_assert_eq!(n, 8);
                encoded = le_pair(pair);
                &encoded[..]
            }
            Src::Mem(bytes) => {
                debug_assert_eq!(bytes.len(), n as usize);
                bytes
            }
            Src::Disk(block, off) => return self.copy_record_payload(c, block, off, n),
            Src::Empty | Src::Attrs(_) => return Ok(()),
        };
        c.write(&mut self.dev, payload)
    }

    // Reserve the replay buffer only when reading a payload from disk.
    #[inline(never)]
    fn copy_record_payload<B: Buffer>(&mut self, c: &mut Commit<B>, block: u32, mut off: u32, n: u32) -> Result<()> {
        let mut buf = [0; 12];
        let mut remaining = n;
        while remaining != 0 {
            let bytes = bd::head_mut(&mut buf, remaining as usize);
            self.read(remaining, block, off, bytes)?;
            c.write(&mut self.dev, bytes)?;
            off += bytes.len() as u32;
            remaining -= bytes.len() as u32;
        }
        Ok(())
    }

    // A forward CRC and a commit CRC take five words. A 10-bit tag size
    // reserves 0x3ff for a deletion, leaving 0x3fe bytes for its payload.
    const FOOTER: u32 = 20;
    const MAX_SPAN: u32 = 4 + 0x3fe;
    const CAN_PAD: bool = S::PROG_SIZE > Self::MAX_SPAN - (Self::FOOTER - 1);

    /// Each intermediate checksum skips a gap. Leave room for the complete
    /// final footer, even if that shortens the preceding gap.
    fn padding_ends(mut off: u32, end: u32) -> impl Iterator<Item = u32> {
        core::iter::from_fn(move || {
            if !Self::CAN_PAD || end - off <= Self::MAX_SPAN { return None; }
            off = (off + Self::MAX_SPAN).min(end - Self::FOOTER);
            Some(off)
        })
    }

    /// Seal one part of a commit. The tag covers the gap up to `end`, but
    /// its CRC covers only the programmed bytes through the tag itself.
    /// Retain the checksum for read-back verification after the device sync.
    fn seal<B: Buffer>(&mut self, c: &mut Commit<B>, end: u32, perturb: u32) -> Result<()> {
        let tag = Tag::new(CCRC + perturb, 0x3ff, end - (c.off + 4));
        let encoded = tag.encode(c.ptag);
        let sum = crc32(c.crc, &encoded);
        let words = [encoded, sum.to_le_bytes()];
        c.program(&mut self.dev, words.as_flattened())?;
        c.off = end;
        c.ptag = Tag(tag.raw() ^ (perturb << 31));
        c.crc = sum;
        Ok(())
    }

    /// Read the perturbation bit even at the metadata limit, where the next
    /// physical unit may contain stale data. Only a v2.1 log with room for
    /// another commit needs a forward checksum. Large units stream the
    /// suffix through the shared cache to bound stack usage.
    fn forward_footer<B: Buffer>(&mut self, c: &mut Commit<B>, end: u32, first: &mut u8, limit: u32) -> Result<Bit> {
        let mut prefix = [0; 16];
        let appendable = Self::META_MAX == S::BLOCK_SIZE || end < limit;
        let forward_crc = appendable && S::DISK_VERSION == crate::DiskVersion::V2_1;
        let len = if forward_crc { S::PROG_SIZE.min(16) } else { 1 };
        if soft!(self.read(len, c.block, end, bd::head_mut(&mut prefix, len as usize)), Error::Corrupt).is_none() {
            return Ok(Bit::No);
        }
        *first = prefix[0];
        if forward_crc {
            let mut crc = crc32(u32::MAX, bd::head(&prefix, len as usize));
            let rest = S::PROG_SIZE - len;
            if rest != 0 {
                let Some(sum) = soft!(self.crc(rest, c.block, end + len, rest, crc), Error::Corrupt) else {
                    return Ok(Bit::No);
                };
                crc = sum;
            }
            self.write_record(c, Tag::new(FCRC, 0x3ff, 8), Src::Pair([S::PROG_SIZE, crc]), limit)?;
        }
        Ok(if appendable { Bit::Yes } else { Bit::No })
    }

    pub(crate) fn commit_crc<B: Buffer>(&mut self, c: &mut Commit<B>) -> Result<Bit> {
        self.commit_crc_to(c, Self::META_MAX)
    }

    fn commit_crc_to<B: Buffer>(&mut self, c: &mut Commit<B>, limit: u32) -> Result<Bit> {
        // The caller supplies a program-aligned metadata or physical limit.
        let footer_room = Self::FOOTER.min(limit);
        let end = align_up(c.off.min(limit - footer_room) + footer_room, S::PROG_SIZE);
        if end < 8 || c.off > end - 8 { return Err(Error::NoSpace); }
        let (footer, previous_tag, data_crc) = (c.off, c.ptag, c.crc);
        for next in Self::padding_ends(footer, end) {
            self.seal(c, next, 0)?;
            c.crc = u32::MAX;
            if next.saturating_sub(c.cache.off) >= B::SIZE as u32 {
                bd::sync(&mut self.dev, &mut c.cache, &mut self.rcache)?;
            }
        }
        let mut first = 0xff;
        let appendable = if end <= S::BLOCK_SIZE - S::PROG_SIZE {
            self.forward_footer(c, end, &mut first, limit)?
        } else { Bit::No };
        let checksum_at = c.off + 4;
        self.seal(c, end, u32::from(!first >> 7))?;
        bd::sync(&mut self.dev, &mut c.cache, &mut self.rcache)?;
        let mut begin = c.begin;
        if Self::CAN_PAD && end - footer > Self::MAX_SPAN {
            // The first checksum protects the data. Later padding records must
            // also be intact for the next append to be reachable after mount.
            let mut actual = self.crc(footer - begin, c.block, begin, footer - begin, u32::MAX)?;
            if actual != data_crc { return Err(Error::Corrupt); }
            begin = footer;
            let mut previous = previous_tag;
            for next in Self::padding_ends(footer, end) {
                let tag = Tag::new(CCRC, 0x3ff, next - begin - 4);
                let encoded = tag.encode(previous);
                let expected = [encoded, crc32(actual, &encoded).to_le_bytes()];
                if !bd::cmp(&mut self.dev, &mut self.rcache, 8, c.block, begin, expected.as_flattened())?.is_eq() {
                    return Err(Error::Corrupt);
                }
                previous = tag;
                begin = next;
                actual = u32::MAX;
            }
        }
        let crc = self.crc(checksum_at - begin + 4, c.block, begin, checksum_at - begin, u32::MAX)?;
        // Check the read-back payload and its stored little-endian CRC.
        // Matching the stored word is equivalent to checking a zero residue.
        if crc != c.crc || self.read_le32(4, c.block, checksum_at)? != crc {
            return Err(Error::Corrupt);
        }
        Ok(appendable)
    }

    // ---- pair management -------------------------------------------------------

    const WEAR_PERIOD: u32 = S::BLOCK_CYCLES.saturating_add(1) | 1;
    fn needs_relocation(dir: &MDir) -> bool {
        S::BLOCK_CYCLES > 0 && crate::fs::modulo(dir.rev.wrapping_add(1), Self::WEAR_PERIOD) == 0
    }

    /// Seed a fresh pair so its first commit wins the wrapping revision
    /// comparison against any old metadata still present in the other block.
    fn initial_revision(previous: u32) -> u32 {
        if S::BLOCK_CYCLES == 0 { return previous; }
        let period = Self::WEAR_PERIOD;
        let mut aligned = if period > i32::MAX as u32 {
            // Only one positive multiple fits before the revision wraps.
            if previous != 0 && previous <= period { period } else { 0 }
        } else {
            // On rollover, zero is also a valid start within this period.
            let ceiling = previous.wrapping_add(period - 1);
            ceiling - crate::fs::modulo(ceiling, period)
        };
        // Zero also starts a wear period. Avoid scheduling the first write
        // for relocation when its revision would wrap from MAX to zero.
        if u32::MAX.is_multiple_of(period) && aligned == u32::MAX { aligned = 0; }
        if period > i32::MAX as u32 && aligned.wrapping_sub(previous) >= i32::MAX as u32 {
            return previous;
        }
        aligned
    }

    pub fn dir_alloc(&mut self, d: &mut MDir) -> Result<()> {
        *d = MDir::NULL;
        let active = self.alloc()?;
        let previous = loop {
            let standby = self.alloc().inspect_err(|_| {
                if self.la.ckpoint == 0 {
                    // Neither member was published. Compaction may still need
                    // this single spare to preserve a file after abandoning a split.
                    self.la.start = active;
                    self.la.ckpoint = 1;
                    self.search.gave_back(active); // LOCAL
                }
            })?;
            // This member will join the thread without a write. Check its
            // revision now, while we can still choose another free block.
            let previous = match self.read_le32(4, standby, 0) {
                Ok(rev) => rev,
                Err(Error::Corrupt) if standby > 1 => continue,
                // Formatting must retain the fixed anchor addresses.
                Err(Error::Corrupt) => 0,
                Err(e) => return Err(e),
            };
            d.pair[0] = standby;
            break previous;
        };
        d.pair[1] = active;
        d.rev = Self::initial_revision(previous);
        d.off = 4;
        d.etag = Tag::ALL_ONES;
        d.tail = [NULL; 2];
        Ok(())
    }

    pub fn dir_drop(&mut self, dir: &mut MDir, tail: &MDir) -> Result<()> {
        self.steal_gstate(tail)?;
        self.commit(dir, &[Attr::new(Tag::new(TAIL + tail.split as u32, 0x3ff, 8), Src::Pair(tail.tail))])?;
        self.counting.follow(tail.pair, tail.tail);
        Ok(())
    }

    /// Write the first commit of an unlinked child. Its final pair can be
    /// published directly even when a bad destination block was replaced.
    pub fn create_child_pair(&mut self, tail: [u32; 2], pair: &mut [u32; 2]) -> Result<()> {
        let mut child = MDir::NULL;
        self.dir_alloc(&mut child)?;
        child.tail = tail;
        if bd::use_small_program_window::<S>() {
            self.seal_child::<bd::MetadataBuffer>(&mut child)?;
        } else {
            self.seal_child::<S::Cache>(&mut child)?;
        }
        *pair = child.pair;
        Ok(())
    }

    fn seal_child<B: Buffer>(&mut self, child: &mut MDir) -> Result<()> {
        let empty = Range { attrs: &[], source: Log { block: 0, end: 0 }, begin: 0, end: 0 };
        let mut commit = Commit::<B>::new(NULL, 0, Tag::ALL_ONES);
        self.compact(child, &empty, false, &mut commit)
    }

    /// Move range `r` into a new pair linked after `dir`.
    fn split<B: Buffer>(&mut self, dir: &mut MDir, r: &Range<'_>, commit: &mut Commit<B>) -> Result<()> {
        let mut tail = MDir::NULL;
        self.dir_alloc(&mut tail)?;
        tail.split = dir.split;
        tail.tail = dir.tail;
        self.compact(&mut tail, r, false, commit)?;
        dir.tail = tail.pair;
        dir.split = true;
        if pair_eq(&dir.pair, &self.root) && r.begin == 0 {
            self.root = tail.pair;
        }
        Ok(())
    }

    /// Seal a successful body. Only failures of the output warrant another
    /// destination. Finishing after replay releases its cursor stack first.
    #[inline(never)]
    fn complete_attempt<B: Buffer>(
        &mut self, dir: &mut MDir, c: &mut Commit<B>, relocated: bool, body: Result<()>,
    ) -> Result<Bit> {
        match body.and_then(|()| self.finish_log(dir, c, relocated)) {
            Ok(()) => Ok(Bit::Yes),
            Err(Error::Corrupt) if c.block == NULL => Ok(Bit::No),
            Err(Error::NoSpace) if c.begin != 0 && c.block == NULL => Ok(Bit::No),
            Err(error) => Err(error),
        }
    }

    fn compact_once<B: Buffer>(&mut self, dir: &mut MDir, r: &Range<'_>, relocated: bool, c: &mut Commit<B>) -> Result<Bit> {
        c.reset_for_compaction();
        self.preserve_inline_block(dir.pair[1], &mut c.cache)?;
        let body = self.compact_body(dir, r, c);
        self.complete_attempt(dir, c, relocated, body)
    }

    fn compact<B: Buffer>(&mut self, dir: &mut MDir, r: &Range<'_>, move_for_wear: bool, c: &mut Commit<B>) -> Result<()> {
        let source = dir.cursor;
        let proof = Survivors { current: &source, initial: &source };
        let mut survivor = None;
        let destination = dir.pair[1];
        dir.rev = dir.rev.wrapping_add(1);
        if move_for_wear {
            match self.alloc() {
                Ok(block) => dir.pair[1] = block,
                // With no spare block the original pair can still be compacted.
                Err(Error::NoSpace) => {}
                Err(e) => return Err(e),
            }
        }
        loop {
            if self.compact_once(dir, r, dir.pair[1] != destination, c)?.is() { break; }
            if dir.anchored() { return Err(Error::NoSpace); }
            // A failed destination can still be linked while we allocate its replacement.
            if dir.pair[1] == destination && source.off > 4 { survivor = Some(&proof); }
            dir.pair[1] = self.alloc_with_survivor(survivor)?;
        }
        dir.pair = [dir.pair[1], dir.pair[0]];
        dir.count = r.end - r.begin;
        Ok(())
    }

    fn splitting_compact<B: Buffer>(
        &mut self,
        dir: &mut MDir,
        mut r: Range<'_>,
        c: &mut Commit<B>,
    ) -> Result<Outcome> {
        let begin = r.begin;
        loop {
            // halve the tail range until it fits half a block
            r.begin = begin;
            while r.end - r.begin > 1 {
                if r.end - r.begin < SPLIT_ENTRY_LIMIT && self.traverse::<B>(&r, ReplayTarget::Measure)?.is() { break; }
                r.begin += (r.end - r.begin) / 2;
            }
            if r.begin == begin {
                break;
            }
            match self.split(dir, &r, c) {
                Ok(()) => r.end = r.begin,
                Err(Error::NoSpace) => break,
                Err(e) => return Err(e),
            }
        }
        r.begin = begin;
        let due = Self::needs_relocation(dir);
        let anchored = dir.anchored();
        if due && anchored {
            let size = self.fs_size()?;
            if self.dev.block_count.saturating_sub(size) > self.dev.block_count / 8 {
                match self.split(dir, &r, c) {
                    Ok(()) => r.end = 1,
                    Err(Error::NoSpace) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let destination = dir.pair[1];
        self.compact(dir, &r, due && !anchored, c)?;
        Ok(if dir.pair[0] == destination { Outcome::Done } else { Outcome::Relocated })
    }

    /// Install the destination after its erase succeeds. Replay can then
    /// distinguish an unreadable source from a rejected erase or program.
    fn compact_body<B: Buffer>(&mut self, dir: &MDir, r: &Range<'_>, c: &mut Commit<B>) -> Result<()> {
        self.dev.erase(dir.pair[1])?;
        c.block = dir.pair[1];
        c.write(&mut self.dev, &dir.rev.to_le_bytes())?;
        self.traverse(r, ReplayTarget::Compact(c))?;
        if !pair_null(dir.tail) {
            self.commit_attr(c, Tag::new(TAIL + dir.split as u32, 0x3ff, 8), Src::Pair(dir.tail))?;
        }
        Ok(())
    }

    /// Publish the verified log cursor and its contribution to global state.
    fn accept_commit<B: Buffer>(&mut self, dir: &mut MDir, c: &Commit<B>, relocated: bool) {
        dir.off = c.off;
        dir.etag = c.ptag;
        self.gdelta = GState::ZERO;
        if !relocated {
            self.gdisk = self.gstate;
        }
    }

    /// Changes to this pair's contribution, without the in-memory orphan count.
    pub(crate) fn pending_delta(&self, relocated: bool) -> GState {
        let mut delta = self.gdelta;
        if !relocated {
            delta.xor(&self.gdisk);
            delta.xor(&self.gstate);
        }
        delta.tag = Tag(delta.tag.raw() & !Tag::new(0, 0, 0x3ff).raw());
        delta
    }

    /// Merge the old global state before sealing and publishing the new log.
    fn finish_log<B: Buffer>(&mut self, dir: &mut MDir, c: &mut Commit<B>, relocated: bool) -> Result<()> {
        let append = c.begin != 0;
        let mut delta = self.pending_delta(relocated);
        // An append replaces the old contribution even when it cancels to zero.
        // Compaction copies only a nonzero contribution into the new log.
        if !append || !delta.is_zero() {
            // A fresh pair starts after the revision word with no old log.
            if dir.off > 4 {
                self.combine_state(dir, StateTarget::Accumulate(&mut delta))?;
            }
            if append || !delta.is_zero() {
                let data = delta.to_le();
                self.commit_attr(c, Tag::new(MOVESTATE, 0x3ff, 12), Src::Mem(&data))?;
            }
        }
        dir.erased = self.commit_crc(c).map_err(|e| c.reject_destination(e))?.is();
        self.accept_commit(dir, c, relocated);
        Ok(())
    }

    /// Append `attrs` as a new commit; `Bit::No` if it must compact instead.
    fn append<B: Buffer>(&mut self, dir: &mut MDir, attrs: &[Attr<'_>], c: &mut Commit<B>) -> Result<Bit> {
        let r = Range { attrs, source: Log { block: dir.pair[0], end: 0 }, begin: 0, end: 0 };
        let body = self.traverse(&r, ReplayTarget::Append(c)).map(|_| ());
        self.complete_attempt(dir, c, false, body)
    }

    /// Commit `attrs` to `dir` (compacting, splitting or relocating it as
    /// needed) and fix up the handles on its old pair.
    fn relocating_commit(
        &mut self,
        dir: &mut MDir,
        attrs: &[Attr<'_>],
        pdir: Option<&mut MDir>,
    ) -> Result<Outcome> {
        let pair = dir.pair;
        let end = dir.off;
        let result = self.write_changes(dir, attrs, pdir);
        self.fix_handles(pair, end, dir, attrs, result)
    }

    /// Apply the pending edits and report whether a deletion left the pair empty.
    fn apply_metadata_edits(dir: &mut MDir, attrs: &[Attr<'_>]) -> bool {
        const SPLICE_KIND: u32 = Tag::new(SPLICE, 0, 0).raw();
        const TAIL_KIND: u32 = Tag::new(TAIL, 0, 0).raw();
        // A negative splice sets the sign bit for the remainder of the batch.
        let mut splice_sign = 0;
        let mut count = dir.count;
        for a in attrs {
            match a.tag.raw() & Tag::new(0x700, 0, 0).raw() {
                SPLICE_KIND => {
                    let delta = a.tag.splice();
                    count = count.wrapping_add(delta as u16);
                    splice_sign |= delta;
                }
                TAIL_KIND => {
                    if let Src::Pair(pair) = a.src { dir.tail = pair; }
                    dir.split = a.tag.raw() & Tag::new(1, 0, 0).raw() != 0;
                }
                _ => {}
            }
        }
        dir.count = count;
        splice_sign < 0 && count == 0
    }

    fn write_changes(&mut self, dir: &mut MDir, attrs: &[Attr<'_>], pdir: Option<&mut MDir>) -> Result<Outcome> {
        // An unsuccessful append can still have programmed an erase unit.
        // A cached descriptor must not authorize another append at that offset.
        self.forget_parent();
        // Every commit to a pair of the thread comes through here, a repair, a split and a relocation too. First, because a
        // failure below may have changed the pair or the pending move all the same.
        self.changed();
        let empty_after_delete = Self::apply_metadata_edits(dir, attrs);
        if let (true, Some(pdir)) = (empty_after_delete, pdir) {
            if self.find_reference(&dir.pair, pdir, Reference::Predecessor)?.is_some() && pdir.split {
                return Ok(Outcome::Dropped);
            }
        }
        let outcome = if bd::use_small_program_window::<S>() {
            self.write_log::<bd::MetadataBuffer>(dir, attrs)?
        } else {
            self.write_log::<S::Cache>(dir, attrs)?
        };
        self.cache_parent(dir, crate::fs::ParentState::Durable);
        Ok(outcome)
    }

    /// Reuse the same program window for append, split and replacement logs.
    fn write_log<B: Buffer>(&mut self, dir: &mut MDir, attrs: &[Attr<'_>]) -> Result<Outcome> {
        let mut commit = Commit::<B>::new(dir.pair[0], dir.off, dir.etag);
        if dir.erased && dir.count < SPLIT_ENTRY_LIMIT && self.append(dir, attrs, &mut commit)?.is() {
            Ok(Outcome::Done)
        } else {
            let r = Range { attrs, source: dir.log(), begin: 0, end: dir.count };
            self.splitting_compact(dir, r, &mut commit)
        }
    }

    // ---- open handle bookkeeping -------------------------------------------------

    /// Bring every tracked handle on `oldpair` up to date with `dir`.
    fn fix_handles(
        &mut self, oldpair: [u32; 2], end: u32, dir: &MDir, attrs: &[Attr<'_>], mut result: Result<Outcome>,
    ) -> Result<Outcome> {
        const ADD: u32 = edit_kind(Tag::new(CREATE, 0, 0));
        const REMOVE: u32 = edit_kind(Tag::new(DELETE, 0, 0));
        const INLINE_VALUE: u32 = edit_kind(Tag::new(INLINESTRUCT, 0, 0));
        const BLOCK_VALUE: u32 = edit_kind(Tag::new(CTZSTRUCT, 0, 0));
        let defer = !matches!(result, Ok(Outcome::Done));
        for i in 0..N {
            let s = self.sl(i);
            if s.available() || s.pending_parent() || !pair_eq(&s.pair, &oldpair) {
                continue;
            }
            let mut id0 = s.id;
            let is_dir = s.is_dir();
            let mut removed = false;
            let initial_id = id0;
            for a in attrs {
                let aid = a.tag.id() as u16;
                let ty = edit_kind(a.tag);
                if aid > id0 { continue; }
                if ty == ADD {
                    id0 += 1;
                } else if aid < id0 {
                    id0 -= u16::from(ty == REMOVE);
                } else if !is_dir {
                    removed |= ty == REMOVE;
                    // These adjacent types replace a file's data. An older
                    // snapshot still owns its original CTZ chain.
                    if ty.wrapping_sub(INLINE_VALUE) <= BLOCK_VALUE - INLINE_VALUE {
                        s.flags |= crate::file::F_DUSTY;
                    }
                }
            }
            if !is_dir {
                s.stage_parent::<S>(oldpair[0], end, id0, removed);
                if !defer {
                    if let Err(error) = self.finish_binding(i, dir) { result = Err(error); }
                }
                continue;
            }
            if result.is_err() { continue; }
            let dpos = u32::from(id0).wrapping_sub(u32::from(initial_id));
            let mut m = *dir;
            if let Err(error) = self.follow_split(&mut m, &mut id0) {
                // Finish recording the file bindings even if an iterator's
                // next pair is temporarily unreadable.
                result = Err(error);
                continue;
            }
            let s = self.sl(i);
            s.set_dir_cursor(&m, id0);
            s.write_size_or_dir_pos = s.write_size_or_dir_pos.wrapping_add(dpos);
        }
        result
    }

    /// Resolve logical file ids before another edit can move their entries.
    /// A relocated pair shares the previous active block. Its directory
    /// entry can already point to the replacement while the thread still
    /// points to the old pair.
    pub fn rebind_files(&mut self) -> Result<()> {
        let mut previous = NULL;
        let mut parent = MDir::NULL;
        for i in 0..N {
            let s = self.sl(i);
            if !s.pending_parent() { continue; }
            let block = s.pair[0];
            if previous != block {
                self.binding_parent(block, &mut parent)?;
                previous = block;
            }
            // Peers share the parent lookup but may have witnessed different log ends.
            self.finish_binding(i, &parent)?;
        }
        Ok(())
    }

    fn binding_parent(&mut self, block: u32, dir: &mut MDir) -> Result<()> {
        let key = [block; 2];
        if !self.find_reference(&key, dir, Reference::Predecessor)?.is_some() {
            // Every open file witnessed a verified commit with a nonzero end.
            dir.off = 0;
            return Ok(());
        }
        let mut target = dir.tail;
        if !dir.split && dir.off != 0 { self.parent_pair(&key, &mut target)?; }
        self.fetch_view(dir, target, true)
    }

    /// Keep the old cursor in the slot until any split-tail reads have succeeded.
    #[inline(never)]
    fn finish_binding(&mut self, i: usize, parent: &MDir) -> Result<()> {
        // An append advances the end. Compaction changes the active block.
        let (pair, id) = if let Some(mut id) = self.sl(i).file_entry::<S>(parent.pair[0], parent.off) {
            if parent.off == 0 { return Err(Error::Corrupt); }
            let mut dir = *parent;
            self.follow_split(&mut dir, &mut id)?;
            (dir.pair, id)
        } else {
            ([NULL; 2], 0)
        };
        let s = self.sl(i);
        s.pair = pair;
        s.id = id;
        // A pending slot cannot publish attributes. Retire the old entry's
        // witness together with the pending flag before the slot can publish.
        s.flags &= !(crate::file::F_PENDING_PARENT
            | crate::file::F_ATTRS_CURRENT | crate::file::F_ATTRS_FRESH);
        Ok(())
    }

    /// Translate a logical entry index starting at a verified metadata pair.
    pub fn follow_split(&mut self, m: &mut MDir, id: &mut u16) -> Result<()> {
        while m.split && *id >= m.count {
            if !pair_eq(&m.tail, &self.root) {
                *id -= m.count;
            }
            self.fetch_tail(m, true)?;
        }
        Ok(())
    }

    fn relocate_handles(&mut self, from: [u32; 2], to: [u32; 2]) {
        self.counting.follow(from, to);
        // Opening a free slot overwrites its pair. Only a live directory
        // interprets its head and size words as a second pair.
        for s in self.slots.iter_mut() {
            if !s.pending_parent() && pair_eq(&from, &s.pair) {
                s.pair = to;
            }
            if s.is_dir() && pair_eq(&from, &[s.head, s.size]) {
                [s.head, s.size] = to;
            }
        }
    }

    // ---- full commit with relocation / orphan handling ---------------------------

    /// Redirect a metadata reference, clearing a pending move in the same
    /// commit when the directory being rewritten contains its source.
    fn redirect(&mut self, dir: &mut MDir, tag: Tag, pair: [u32; 2], deletion: Tag) -> Result<Outcome> {
        let attrs = [Attr::tag(deletion), Attr::new(tag, Src::Pair(pair))];
        self.relocating_commit(dir, &attrs, None)
    }

    /// Commit and report whether relocation affected the metadata thread.
    pub fn orphaning_commit(&mut self, dir: &mut MDir, attrs: &[Attr<'_>]) -> Result<Reach> {
        self.update_namespace(dir, attrs).inspect_err(|_| self.mark_interrupted())
    }

    fn update_namespace(&mut self, dir: &mut MDir, attrs: &[Attr<'_>]) -> Result<Reach> {
        self.rebind_files()?;
        // `dir` is always the caller's own copy (handles are fixed up through
        // their slots), so unlike C it can be committed in place
        let mut source = dir.cursor;
        let mut pdir = MDir::NULL;
        match self.relocating_commit(dir, attrs, Some(&mut pdir))? {
            Outcome::Done => Ok(Reach::Local),
            Outcome::Relocated => self.follow_relocation(&source, dir.pair[0], &mut pdir),
            Outcome::Dropped => {
                self.steal_gstate(dir)?;
                source = pdir.cursor;
                let tag = Tag::new(TAIL + dir.split as u32, 0x3ff, 8);
                let redirected = self.redirect(&mut pdir, tag, dir.tail, Tag::NO_MOVE_DELETE)?;
                self.counting.follow(dir.pair, dir.tail);
                match redirected {
                    Outcome::Relocated => self.follow_relocation(&source, pdir.pair[0], &mut pdir),
                    _ => Ok(Reach::Thread),
                }
            }
        }
    }

    #[inline(never)]
    fn follow_relocation(&mut self, origin: &ReadDir, mut replacement: u32, pdir: &mut MDir) -> Result<Reach> {
        let mut reach = Reach::Thread;
        let mut source = *origin;
        'relink: loop {
            let lpair = &source.pair;
            let npair = [replacement, lpair[0]];
            if pair_eq(lpair, &self.root) {
                self.root = npair;
            }
            self.relocate_handles(*lpair, npair);

            // A parent can relocate before the original thread link changes.
            // Keep both verified cursors while redirecting the references.
            let mut updated_parent = false;
            let history = Survivors { current: &source, initial: origin };
            for query in [Reference::Parent, Reference::Predecessor] {
                let parent = matches!(query, Reference::Parent);
                let Some(tag) = self.find_reference_from(lpair, pdir, query, Some(&history))? else {
                    continue;
                };
                if parent {
                    self.prep_orphans(1);
                    updated_parent = true;
                } else if self.gstate.has_orphans() {
                    self.prep_orphans(-(updated_parent as i32));
                }
                let deletion = self.take_move_deletion(pdir.pair);
                let mut tag = tag.get();
                if parent && (deletion.raw() & Tag::ID_MASK) < (tag.raw() & Tag::ID_MASK) {
                    tag = Tag(tag.raw().wrapping_sub(Tag::new(0, 1, 0).raw()));
                }
                let previous = pdir.cursor;
                if self.redirect(pdir, tag, npair, deletion)? == Outcome::Relocated {
                    source = previous;
                    replacement = pdir.pair[0];
                    if parent { reach = Reach::Orphans; }
                    continue 'relink;
                }
            }
            return Ok(reach);
        }
    }

    /// Clear a pending move in `pair` and construct its deletion record.
    pub fn take_move_deletion(&mut self, pair: [u32; 2]) -> Tag {
        if self.gstate.has_move_here(pair) {
            let entry = self.gstate.tag.raw() & Tag::ID_MASK;
            self.gstate.clear_move();
            if entry != Tag::ID_MASK { return Tag(Tag::new(DELETE, 0, 0).raw() | entry); }
        }
        Tag::NO_MOVE_DELETE
    }

    /// Commit `attrs` to `dir` and clean up any orphans that leaves.
    pub fn commit(&mut self, dir: &mut MDir, attrs: &[Attr<'_>]) -> Result<()> {
        self.commit_reach(dir, attrs).map(|_| ())
    }

    pub fn commit_reach(&mut self, dir: &mut MDir, attrs: &[Attr<'_>]) -> Result<Reach> {
        let reach = self.orphaning_commit(dir, attrs)?;
        if reach == Reach::Orphans {
            self.deorphan(false).inspect_err(|_| self.mark_interrupted())?;
        }
        Ok(reach)
    }

    // ---- thread walks --------------------------------------------------------

    /// Find the predecessor or parent reference to `pair` in the metadata thread.
    /// Leave `dir` at the reference when found. Reaching the end of a valid
    /// thread and failing to read the thread are distinct outcomes.
    pub fn find_reference(&mut self, pair: &[u32; 2], dir: &mut MDir, query: Reference) -> Result<Option<NonZeroTag>> {
        self.find_reference_from(pair, dir, query, None)
    }

    #[inline(never)]
    fn find_reference_from(
        &mut self, pair: &[u32; 2], dir: &mut MDir, query: Reference, sources: Option<&Survivors<'_>>,
    ) -> Result<Option<NonZeroTag>> {
        *dir = MDir::thread_start();
        let mut cycle = Tortoise::new();
        let matcher = match query {
            Reference::Parent => Matcher::Pair(pair),
            Reference::Predecessor => Matcher::None,
        };
        while !pair_null(dir.tail) {
            cycle.step(dir)?;
            if matches!(query, Reference::Predecessor) && pair_eq(&dir.tail, pair) {
                return Ok(NonZeroTag::new(Tag::new(TAIL + dir.split as u32, 0x3ff, 8)));
            }
            // Relocation and orphan repair can rewrite the reference we find.
            let candidate = self.lookup_pair_with(dir, matcher, true, sources)?;
            if candidate.is_valid() {
                return Ok(NonZeroTag::new(candidate));
            }
        }
        Ok(None)
    }

    #[inline(never)]
    pub fn prep_orphans(&mut self, delta: i32) {
        let t = self.gstate.tag.raw().wrapping_add(delta as u32);
        self.gstate.tag = Tag((t & !Tag::new(0x800, 0, 0).raw()) | (((Tag(t).size() != 0) as u32) << 31));
    }

}

/// Brent's cycle detection over the metadata thread.
pub(crate) struct Tortoise {
    pair: [u32; 2],
    next_step: u32,
}

impl Tortoise {
    pub fn new() -> Self {
        Tortoise { pair: [NULL; 2], next_step: 1 }
    }
    pub fn step(&mut self, dir: &MDir) -> Result<()> {
        if pair_sync(dir.tail, self.pair) {
            return Err(Error::Corrupt);
        }
        // Brent checkpoints after 1, 3, 7, ... links. Those counts have only
        // trailing ones; no second counter is needed for the doubling period.
        let step = self.next_step;
        self.next_step = step.wrapping_add(1);
        if step & self.next_step == 0 {
            self.pair = dir.tail;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl<S: Storage, const N: usize> Fs<'_, S, N> {
        fn test_commit(&self, block: u32, off: u32, ptag: Tag) -> Commit<S::Cache> {
            Commit::new(block, off, ptag)
        }
    }


    /// Construct consecutive commits, including encodings the writer never emits.
    struct LogImage {
        bytes: [u8; 1024],
        off: usize,
        begin: usize,
        previous: Tag,
    }

    impl LogImage {
        fn new() -> Self {
            let mut image = Self { bytes: [0xff; 1024], off: 4, begin: 0, previous: Tag::ALL_ONES };
            image.bytes[..4].copy_from_slice(&1u32.to_le_bytes());
            image
        }

        fn tag(&mut self, tag: Tag) {
            self.bytes[self.off..self.off + 4].copy_from_slice(&tag.encode(self.previous));
            self.off += 4;
            self.previous = tag;
        }

        fn forward_crc(&mut self, len: usize) {
            self.tag(Tag::new(FCRC, 0x3ff, 8));
            self.bytes[self.off..self.off + 8]
                .copy_from_slice(&le_pair([len as u32, crc32(u32::MAX, &[0xff; 32][..len])]));
            self.off += 8;
        }

        fn finish(&mut self, payload: usize) {
            self.tag(Tag::new(CCRC, 0x3ff, payload as u32));
            let crc = crc32(u32::MAX, &self.bytes[self.begin..self.off]);
            self.bytes[self.off..self.off + 4].copy_from_slice(&crc.to_le_bytes());
            self.off += payload;
            self.begin = self.off;
        }

        fn commit(&mut self) {
            self.finish((self.off + 8).next_multiple_of(16) - self.off - 4);
        }

        fn fetch(&mut self) -> MDir {
            let mut dev = crate::ram::RamStorage::<512, 16, 16, 64>::from_image(&mut self.bytes);
            let mut dir = MDir::NULL;
            Fs::<_, 1>::new(&mut dev).fetch(&mut dir, [0, 1]).unwrap();
            dir
        }
    }

    #[test]
    fn an_inline_record_above_the_writer_limit_survives_recycling() {
        use crate::{Filesystem, OpenFlags, SeekFrom, ram::RamStorage};

        let mut bytes = [0xff; 512 * 16];
        let mut storage = RamStorage::<512, 16, 16, 64>::from_image(&mut bytes);
        let contents: [u8; 93] = core::array::from_fn(|i| (i * 37 + 11) as u8);
        {
            let mut fs = Fs::<_, 4>::new(&mut storage);
            fs.format().unwrap();
            fs.mount().unwrap();
            let mut parent = MDir::thread_start();
            fs.fetch_tail(&mut parent, false).unwrap();
            let entry = u32::from(parent.count);
            // C with configuration assertions disabled can write this record.
            fs.commit(&mut parent, &[
                Attr::tag(Tag::new(CREATE, entry, 0)),
                Attr::mem(Tag::new(REG, entry, 4), b"file"),
                Attr::mem(Tag::new(INLINESTRUCT, entry, contents.len() as u32), &contents),
            ]).unwrap();
        }

        let fs = Filesystem::<_>::mount(&mut storage).unwrap();
        let mut file = fs.open("file", OpenFlags::READ).unwrap();
        for n in 0..40u8 { fs.set_attribute("/", 7, &[n; 24]).unwrap(); }
        file.seek(SeekFrom::Start(64)).unwrap();
        let mut suffix = [0; 29];
        file.read_exact(&mut suffix).unwrap();
        assert_eq!(suffix, contents[64..]);
    }

    #[test]
    fn redirect_uses_only_a_real_move_source_as_a_deletion() {
        let mut image = [0xff; 1024];
        let mut dev = crate::ram::RamStorage::<512>::from_image(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut dev);
        let no_deletion = Tag::NO_MOVE_DELETE;

        fs.gstate.set_move(3, [0, 1]);
        assert_eq!(fs.take_move_deletion([2, 3]), no_deletion);
        assert_eq!(fs.take_move_deletion([2, 1]), Tag::new(DELETE, 3, 0));
        assert!(!fs.gstate.has_move());

        fs.gstate.set_move(0x3ff, [0, 1]);
        assert_eq!(fs.take_move_deletion([0, 1]), no_deletion);
        assert!(!fs.gstate.has_move());
    }

    #[test]
    fn reverse_lookup_follows_splices_and_returns_stored_tags() {
        let mut log = LogImage::new();
        for (kind, entry, data) in [
            (REG, 0, &b"x"[..]),
            (INLINESTRUCT, 0, &b"abc"[..]),
            (USERATTR + 255, 0, &b"z"[..]),
            (MOVESTATE, 0, &[0; 12][..]),
            (TAIL + 1, 0x3ff, &[0xff; 8][..]),
        ] {
            log.tag(Tag::new(kind, entry, data.len() as u32));
            log.bytes[log.off..log.off + data.len()].copy_from_slice(data);
            log.off += data.len();
        }
        log.tag(Tag::new(CREATE, 0, 0));
        log.commit();
        let dir = log.fetch();
        let mut dev = crate::ram::RamStorage::<512>::from_image(&mut log.bytes);
        let mut fs = Fs::<_, 1>::new(&mut dev);
        let attr = RecordKey::exact(Tag::new(USERATTR + 255, 1, 23));
        for (key, expected, data) in [
            (RecordKey::name(1), Tag::new(REG, 0, 1), *b"x\0\0"),
            (RecordKey::structure(1), Tag::new(INLINESTRUCT, 0, 3), *b"abc"),
            (attr, Tag::new(USERATTR + 255, 0, 1), *b"z\0\0"),
        ] {
            let mut out = [0xff; 3];
            assert_eq!(fs.get(&dir, key, &mut out), Ok(expected));
            assert_eq!(out, data);
        }
        assert_eq!(fs.get(&dir, RecordKey::name(0), &mut []), Err(Error::NoEntry));
        fs.gdisk = GState { pair: dir.pair, tag: Tag::new(DELETE, 1, 0) };
        assert_eq!(fs.get(&dir, attr, &mut []), Err(Error::NoEntry));
        fs.gdisk.tag = Tag::new(DELETE, 0, 0);
        assert_eq!(fs.get(&dir, RecordKey::MOVE_STATE, &mut []), Ok(Tag::new(MOVESTATE, 0, 12)));
        assert_eq!(fs.get(&dir, RecordKey::TAIL, &mut []), Ok(Tag::new(TAIL + 1, 0x3ff, 8)));
    }

    // Pack 511 files and the superblock into a single metadata pair. On volumes
    // with data blocks, keep exactly one block free after the root and CTZ files.
    fn dense_root(flash: &mut crate::ram::RamStorage<'_, 8192>) {
        let data_files = flash.block_count().saturating_sub(3);
        for id in 1..=data_files {
            flash.prog(id + 1, 0, &[id as u8; 16]).unwrap();
        }
        let mut raw = Fs::<_, 1>::new(flash);
        let sb = raw.superblock();
        let mut c = raw.test_commit(0, 0, Tag::ALL_ONES);
        c.write(&mut raw.dev, &1u32.to_le_bytes()).unwrap();
        raw.commit_attr(&mut c, Tag::new(SUPERBLOCK, 0, 8), Src::Mem(b"littlefs")).unwrap();
        raw.commit_attr(&mut c, Tag::new(INLINESTRUCT, 0, 24), Src::Mem(sb.as_flattened())).unwrap();
        for id in 1..512 {
            let name = std::format!("f{id:03}");
            raw.commit_attr(&mut c, Tag::new(REG, id, 4), Src::Mem(name.as_bytes())).unwrap();
            if id <= data_files {
                raw.commit_attr(&mut c, Tag::new(CTZSTRUCT, id, 8), Src::Pair([id + 1, 16])).unwrap();
            } else if id == 211 {
                raw.commit_attr(&mut c, Tag::new(INLINESTRUCT, id, 97), Src::Mem(&[0xa7; 97])).unwrap();
            } else {
                raw.commit_attr(&mut c, Tag::new(INLINESTRUCT, id, 0), Src::Empty).unwrap();
            }
        }
        raw.commit_crc(&mut c).unwrap();
    }

    #[test]
    fn dense_directory_cursor_survives_reuse_of_its_original_block() {
        use crate::{Filesystem, ram::RamStorage};

        let mut image = [0xff; 8192 * 2];
        let mut flash = RamStorage::<8192>::from_image(&mut image);
        dense_root(&mut flash);
        let fs = Filesystem::<_, 1>::mount(&mut flash).unwrap();
        let mut dir = fs.read_dir("/").unwrap();
        for (value, name) in [(1, "."), (2, ".."), (3, "f001")] {
            fs.set_attribute("f237", 3, &[value]).unwrap();
            assert_eq!(dir.read().unwrap().unwrap().name(), Some(name));
        }
        dir.rewind().unwrap();
        for name in [".", ".."] {
            assert_eq!(dir.read().unwrap().unwrap().name(), Some(name));
        }
        for id in 1..512 {
            let name = std::format!("f{id:03}");
            assert_eq!(dir.read().unwrap().unwrap().name(), Some(name.as_str()));
        }
        assert!(dir.read().unwrap().is_none());
        drop(dir);
        let fs = Filesystem::<_, 1>::mount(fs.unmount()).unwrap();
        let mut value = [0];
        assert_eq!(fs.attribute("f237", 3, &mut value), Ok(1));
        assert_eq!(value, [3]);
    }

    #[test]
    fn a_split_that_cannot_allocate_a_pair_leaves_the_spare_for_an_open_file() {
        use crate::{Filesystem, OpenFlags, ram::RamStorage};

        for blocks in [3, 8] {
            let mut image = std::vec![0xff; 8192 * blocks];
            let mut flash = RamStorage::<8192>::from_image(&mut image);
            dense_root(&mut flash);
            let fs = Filesystem::<_, 1>::mount(&mut flash).unwrap();
            let mut reader = fs.open("f211", OpenFlags::READ).unwrap();
            fs.remove("f211").unwrap();
            // This compaction reuses the reader's original block. Splitting
            // needs a fresh pair, but copying the inline snapshot needs only one.
            fs.set_attribute("f237", 3, b"new").unwrap();
            let mut old = [0; 97];
            reader.read_exact(&mut old).unwrap();
            assert_eq!(old, [0xa7; 97]);
            reader.close().unwrap();
            let fs = Filesystem::<_, 1>::mount(fs.unmount()).unwrap();
            assert_eq!(fs.exists("f211"), Ok(false));
            let mut value = [0; 3];
            assert_eq!(fs.attribute("f237", 3, &mut value), Ok(3));
            assert_eq!(&value, b"new");
            assert_eq!(fs.used_blocks(), Ok(blocks as u32 - 1));
        }
    }

    #[test]
    fn first_pair_commit_is_newer_than_the_recycled_revision() {
        fn check<const C: u32>() {
            type Flash<'a, const C: u32> = crate::ram::RamStorage<'a, 512, 16, 16, 64, 16, C>;
            let period = Fs::<Flash<C>, 1>::WEAR_PERIOD;
            for previous in [0, 1, 2, i32::MAX as u32, 1 << 31, period - 1, period,
                u32::MAX - (period - 1), u32::MAX - 1, u32::MAX] {
                let seed = Fs::<Flash<C>, 1>::initial_revision(previous);
                let next = seed.wrapping_add(1);
                assert!(next.wrapping_sub(previous) as i32 > 0, "cycles={C} previous={previous}");
                if C != 0 {
                    assert_ne!(next % period, 0, "cycles={C} previous={previous}");
                }
            }
        }
        check::<0>();
        check::<1>();
        check::<500>();
        check::<{ i32::MAX as u32 }>();
        check::<{ 1 << 31 }>();
        check::<{ u32::MAX }>();
    }

    #[test]
    fn append_requires_the_latest_commit_to_cover_the_current_program_unit() {
        for (coverage, dirty, expected) in [
            (None, false, false), (Some(0), false, false), (Some(8), true, false),
            (Some(16), false, true), (Some(16), true, false), (Some(32), false, true),
        ] {
            let mut log = LogImage::new();
            log.forward_crc(16);
            log.commit();
            log.tag(Tag::new(USERATTR, 0, 0));
            if let Some(len) = coverage { log.forward_crc(len); }
            log.commit();
            if dirty { log.bytes[log.off + 12] = 0; }
            let dir = log.fetch();
            assert_eq!(dir.off, log.off as u32);
            assert_eq!(dir.erased, expected, "coverage={coverage:?} dirty={dirty}");
        }
    }

    #[test]
    fn a_forward_checksum_covers_only_a_fully_read_program_unit() {
        use crate::ram::RamStorage;

        struct Flash<'a> {
            ram: RamStorage<'a, 512, 4, 64, 64>,
            unreadable: Option<u32>,
        }
        impl Storage for Flash<'_> {
            const BLOCK_SIZE: u32 = 512;
            const READ_SIZE: u32 = 4;
            const PROG_SIZE: u32 = 64;
            type Cache = [u8; 64];
            type Lookahead = [u8; 8];
            fn block_count(&self) -> u32 { self.ram.block_count() }
            fn read(&mut self, block: u32, off: u32, data: &mut [u8]) -> Result<()> {
                if self.unreadable.is_some_and(|bad| (off..off + data.len() as u32).contains(&bad)) {
                    return Err(Error::Corrupt);
                }
                self.ram.read(block, off, data)
            }
            fn erase(&mut self, block: u32) -> Result<()> { self.ram.erase(block) }
            fn prog(&mut self, block: u32, off: u32, data: &[u8]) -> Result<()> {
                self.ram.prog(block, off, data)
            }
        }
        for unreadable in [Some(64), Some(124), None] {
            let mut image = [0; 1024];
            let mut flash = Flash { ram: RamStorage::new(&mut image), unreadable };
            let mut fs = Fs::<_, 1>::new(&mut flash);
            let mut dir = MDir::NULL;
            dir.pair = [0, 1];
            // Start with the opposite cached state to check publication as well as replay.
            dir.erased = unreadable.is_some();
            let mut commit = fs.test_commit(0, 0, Tag::ALL_ONES);
            commit.write(&mut fs.dev, &1u32.to_le_bytes()).unwrap();
            fs.commit_attr(&mut commit, Tag::new(REG, 0, 1), Src::Mem(b"x")).unwrap();
            fs.finish_log(&mut dir, &mut commit, false).unwrap();
            fs.dev.inner.unreadable = None;
            let mut reopened = MDir::NULL;
            fs.fetch(&mut reopened, [0, 1]).unwrap();
            assert_eq!(reopened.off, 64);
            let tag = fs.locate(&reopened, RecordKey::exact(Tag::new(FCRC, 0x3ff, 0))).map(|record| record.tag);
            assert_eq!(tag, if unreadable.is_none() { Ok(Tag::new(FCRC, 0x3ff, 8)) } else { Err(Error::NoEntry) });
            assert_eq!(dir.erased, unreadable.is_none());
            assert_eq!(reopened.erased, dir.erased);
        }
    }

    #[test]
    fn forward_replay_stops_at_the_last_verified_checksum_header() {
        for padding in [4, 16, 93] {
            let mut image = LogImage::new();
            image.tag(Tag::new(USERATTR, 0, 0));
            image.finish(12);
            image.tag(Tag::new(USERATTR + 1, 0, 0));
            let footer = image.off as u32;
            image.finish(padding);
            let dir = image.fetch();
            assert_eq!(dir.log().end, footer);
            assert_eq!(dir.off, footer + 4 + padding as u32);

            let mut flash = crate::ram::RamStorage::<512>::from_image(&mut image.bytes);
            let mut fs = Fs::<_, 1>::new(&mut flash);
            let range = Range { source: dir.log(), attrs: &[], begin: 0, end: 1 };
            let mut output = fs.test_commit(1, 0, Tag::ALL_ONES);
            assert_eq!(fs.traverse(&range, ReplayTarget::Compact(&mut output)), Ok(Bit::Yes));
            assert_eq!(output.off, 8);
        }
        let mut fresh = MDir::NULL;
        fresh.off = 4;
        fresh.etag = Tag::ALL_ONES;
        assert!(fresh.log().end <= 4);
    }

    #[test]
    fn compaction_omits_the_final_attribute_deletion() {
        let mut image = [0xff; 1024];
        let mut flash = crate::ram::RamStorage::<512>::new(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut flash);
        let attrs = [Attr::mem(Tag::new(USERATTR, 0, 3), b"old"), Attr::tag(Tag::new(USERATTR, 0, 0x3ff))];
        let range = Range { source: Log { block: 0, end: 0 }, attrs: &attrs, begin: 0, end: 1 };
        for (compact, expected) in [(false, 11), (true, 0)] {
            let mut output = fs.test_commit(1, 0, Tag::ALL_ONES);
            let target = if compact { ReplayTarget::Compact(&mut output) } else { ReplayTarget::Append(&mut output) };
            assert_eq!(fs.traverse(&range, target), Ok(Bit::Yes));
            assert_eq!(output.off, expected);
        }
    }

    #[test]
    fn ordered_replay_respects_splices_pending_replacements_and_move_sources() {
        let tag = |key, entry| Tag::new(USERATTR + key, entry, 0);
        let mut parent = LogImage::new();
        for entry in 0..5 { parent.tag(Tag::new(CREATE, entry, 0)); }
        for (key, entry) in [(0, 0), (1, 1), (2, 2), (4, 4)] {
            parent.tag(tag(key, entry));
        }
        parent.commit();
        parent.tag(Tag::new(DELETE, 1, 0));
        parent.tag(tag(5, 2));
        parent.commit();

        let mut source = LogImage::new();
        source.forward_crc(16);
        source.finish(60);
        source.tag(tag(9, 2)); // The first scan discovers the later splice.
        source.tag(tag(8, 0)); // This entry becomes 1 after the create.
        source.tag(Tag::new(CREATE, 0, 0));
        source.tag(tag(6, 1));
        source.tag(tag(7, 4));
        source.tag(Tag::new(USERATTR + 6, 1, 1));
        source.bytes[source.off] = b'z';
        source.off += 1;
        source.commit();

        const BLOCK: usize = 4096;
        let mut image = [0xff; 3 * BLOCK];
        let parent_log = parent.fetch().log();
        let move_log = Log { block: 1, ..source.fetch().log() };
        image[..parent.off].copy_from_slice(&parent.bytes[..parent.off]);
        image[BLOCK..BLOCK + source.off].copy_from_slice(&source.bytes[..source.off]);
        let mut flash = crate::ram::RamStorage::<4096>::from_image(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut flash);
        let changes = [
            Attr::tag(Tag::new(CREATE, 1, 0)),
            Attr::new(Tag::new(FROM_MOVE, 3, 1), Src::Pair([move_log.block, move_log.end])),
            Attr::mem(Tag::new(USERATTR + 5, 3, 1), b"p"),
        ];
        let range = Range { source: parent_log, attrs: &changes, begin: 0, end: 5 };
        let mut output = fs.test_commit(2, 4, Tag::ALL_ONES);
        assert_eq!(fs.traverse(&range, ReplayTarget::Compact(&mut output)), Ok(Bit::Yes));
        bd::sync(&mut fs.dev, &mut output.cache, &mut fs.rcache).unwrap();

        let mut expected = LogImage::new();
        for (key, entry) in [(0, 0), (2, 2), (4, 4)] { expected.tag(tag(key, entry)); }
        expected.tag(tag(8, 3));
        for (key, value) in [(6, b'z'), (5, b'p')] {
            expected.tag(Tag::new(USERATTR + key, 3, 1));
            expected.bytes[expected.off] = value;
            expected.off += 1;
        }
        assert_eq!(output.off as usize, expected.off);
        assert_eq!(&image[2 * BLOCK + 4..2 * BLOCK + expected.off], &expected.bytes[4..expected.off]);
    }

    #[test]
    fn a_checkpoint_cannot_wrap_its_entry_count_to_zero() {
        const BLOCK: usize = 512 * 1024;
        let mut image = std::vec![0xff; BLOCK];
        // The first create is chained to the revision. Repeating that tag
        // encodes as zero. All 65,536 creates belong to the same checksum.
        let footer = 4 + 65536 * 4;
        let create = Tag::new(CREATE, 0, 0);
        image[..footer].fill(0);
        image[4..8].copy_from_slice(&create.encode(Tag::ALL_ONES));
        image[footer..footer + 4].copy_from_slice(&Tag::new(CCRC, 0x3ff, 4).encode(create));
        let crc = crc32(u32::MAX, &image[..footer + 4]);
        image[footer + 4..footer + 8].copy_from_slice(&crc.to_le_bytes());
        let mut flash = crate::ram::RamStorage::<{ BLOCK as u32 }>::from_image(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut flash);
        let mut dir = MDir::NULL;
        let mut best = Tag::ALL_ONES;
        assert_eq!(fs.scan_log(&mut dir, Matcher::None, &mut best), Err(Error::Corrupt));
    }

    #[test]
    fn a_compacted_range_can_gain_entries_through_pending_splices() {
        let mut source = LogImage::new();
        source.tag(Tag::new(USERATTR, 1, 0));
        source.tag(Tag::new(USERATTR + 1, 0, 0));
        source.commit();
        let log = source.fetch().log();
        let mut image = [0xff; 8192];
        image[..source.off].copy_from_slice(&source.bytes[..source.off]);
        let mut flash = crate::ram::RamStorage::<4096>::from_image(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut flash);
        let changes = [Attr::tag(Tag::new(CREATE, 0, 0)); 3];
        let range = Range { source: log, attrs: &changes, begin: 3, end: 4 };
        let mut output = fs.test_commit(1, 4, Tag::ALL_ONES);
        fs.traverse(&range, ReplayTarget::Compact(&mut output)).unwrap();
        assert_eq!(output.off, 8);
        assert_eq!(output.ptag, Tag::new(USERATTR + 1, 0, 0));
    }

    #[test]
    fn split_measurement_stops_only_after_exceeding_the_budget() {
        let mut image = [0xff; 1024];
        let mut flash = crate::ram::RamStorage::<512>::new(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut flash);
        for (len, fits) in [(252, Bit::Yes), (253, Bit::No)] {
            let data = [17; 253];
            let attrs = [
                Attr::mem(Tag::new(INLINESTRUCT, 0, len), &data[..len as usize]),
                Attr::new(Tag::new(FROM_MOVE, 1, 0), Src::Pair([2, 8])),
            ];
            let mut range = Range { source: Log { block: 0, end: 0 }, attrs: &attrs[..1], begin: 0, end: 2 };
            assert_eq!(fs.traverse::<[u8; 64]>(&range, ReplayTarget::Measure), Ok(fits));
            // The unreadable source matters only while the range could still fit.
            range.attrs = &attrs;
            let expected = if fits.is() { Err(Error::Corrupt) } else { Ok(Bit::No) };
            assert_eq!(fs.traverse::<[u8; 64]>(&range, ReplayTarget::Measure), expected);
        }
    }

    #[test]
    fn a_commit_crc_must_contain_its_entire_checksum_word() {
        for payload in 0..4 {
            let mut log = LogImage::new();
            log.forward_crc(16);
            log.commit();
            let last_valid = log.off;
            log.tag(Tag::new(NAME, 0, 0));
            log.finish(payload);
            let dir = log.fetch();
            assert_eq!(dir.off, last_valid as u32);
            assert_eq!(dir.count, 0);
        }
    }

    #[test]
    fn mounting_with_larger_program_units_compacts_before_the_first_update() {
        use crate::{Filesystem, ram::RamStorage};
        type Old<'a> = RamStorage<'a, 512, 8, 8, 64>;
        type New<'a> = RamStorage<'a, 512, 16, 16, 64>;
        let mut image = [0; 512 * 16];
        let mut old = Old::new(&mut image);
        Filesystem::<_, 1>::format(&mut old).unwrap();
        // Finish a real v2.1 commit on a boundary accepted by both devices.
        let mut root = MDir::NULL;
        for len in 1..=16 {
            let fs = Filesystem::<_, 1>::mount(&mut old).unwrap();
            fs.set_attribute("/", 1, &[0xaa; 16][..len]).unwrap();
            Fs::<_, 1>::new(fs.unmount()).fetch(&mut root, [0, 1]).unwrap();
            if root.off.is_multiple_of(16) { break; }
        }
        assert!(root.erased && root.off.is_multiple_of(16) && root.off + 16 < 512);
        let block = root.pair[0] as usize * 512;
        image[block + root.off as usize + 12] = 0; // outside the old eight-byte FCRC
        let before: [u8; 512] = image[block..block + 512].try_into().unwrap();
        let mut new = New::from_image(&mut image);
        let fs = Filesystem::<_, 1>::mount(&mut new).unwrap();
        fs.set_attribute("/", 2, b"updated").unwrap();
        let fs = Filesystem::<_, 1>::mount(fs.unmount()).unwrap();
        let mut attr = [0; 7];
        assert_eq!(fs.attribute("/", 2, &mut attr).unwrap(), 7);
        assert_eq!(&attr, b"updated");
        fs.unmount();
        assert_eq!(image[block..block + 512], before);
    }

    #[test]
    fn metadata_pair_requires_two_distinct_blocks() {
        let mut flash_bytes = [0xff; 2 * 512];
        let mut dev = crate::ram::RamStorage::<512>::from_image(&mut flash_bytes);
        let mut fs = Fs::<_, 1>::new(&mut dev);
        let mut dir = MDir::NULL;
        for block_count in [0, 2] {
            fs.dev.block_count = block_count;
            for block in [0, 1] {
                assert_eq!(fs.fetch(&mut dir, [block; 2]), Err(Error::Corrupt));
            }
        }
        assert_eq!(dev.stats.reads, 0);
    }

    #[test]
    fn pending_peers_follow_splits_from_their_own_witnessed_log_end() {
        use crate::{Filesystem, fs::FILE, ram::RamStorage};

        let mut image = [0; 512 * 64];
        let mut flash = RamStorage::<512>::new(&mut image);
        Filesystem::<_, 4>::format(&mut flash).unwrap();
        let mounted = Filesystem::<_, 4>::mount(&mut flash).unwrap();
        mounted.create_dir("d").unwrap();
        for i in 0..32 {
            mounted.write_file(std::format!("d/f{i:02}").as_str(), &[i; 16]).unwrap();
        }
        let mut fs = Fs::<_, 4>::new(mounted.unmount());
        fs.mount().unwrap();
        let mut head = MDir::NULL;
        fs.find(&mut head, &mut &b"d/f00"[..]).unwrap();
        assert!(head.split && head.count >= 2);
        let mut tail = MDir::NULL;
        fs.fetch(&mut tail, head.tail).unwrap();
        assert!(!pair_eq(&tail.pair, &fs.root) && tail.count > 0);

        // The first peer crosses into the tail. The others still start at the head.
        // An unchanged log end keeps the old id even for a staged deletion.
        for (slot, (id, next, removed, end)) in fs.slots.iter_mut().zip([
            (head.count - 1, head.count, false, head.off - 1),
            (0, 1, false, head.off),
            (1, 1, true, head.off - 1),
            (1, 1, true, head.off),
        ]) {
            slot.flags = FILE;
            slot.id = id;
            slot.stage_parent::<RamStorage<512>>(head.pair[0], end, next, removed);
        }
        fs.rebind_files().unwrap();
        for (slot, expected) in fs.slots.iter().zip([(tail.pair, 0), (head.pair, 0), ([NULL; 2], 0), (head.pair, 1)]) {
            assert!(!slot.pending_parent());
            assert_eq!((slot.pair, slot.id), expected);
        }
    }

    #[test]
    fn reference_search_distinguishes_a_missing_link_from_an_unreadable_thread() {
        use crate::ram::RamStorage;

        let mut image = [0; 512 * 8];
        let mut flash = RamStorage::<512>::new(&mut image);
        let mut fs = Fs::<_, 1>::new(&mut flash);
        fs.format().unwrap();
        fs.mount().unwrap();
        fs.mkdir(b"d").unwrap();

        let mut dir = MDir::NULL;
        let entry = fs.find(&mut dir, &mut &b"d"[..]).unwrap();
        let mut child = [0; 2];
        fs.directory_pair(&dir, entry, &mut child).unwrap();
        let parent = fs.find_reference(&child, &mut dir, Reference::Parent).unwrap();
        assert_eq!(parent, NonZeroTag::new(Tag::new(DIRSTRUCT, entry.id(), 8)));
        let predecessor = fs.find_reference(&child, &mut dir, Reference::Predecessor).unwrap();
        assert_eq!(predecessor, NonZeroTag::new(Tag::new(SOFTTAIL, 0x3ff, 8)));
        assert!(pair_sync(dir.tail, child));

        // A malformed structure at the reserved ID still refers to its
        // stored pair. Only the pathname's name tag can designate the root.
        let mut spare = (2..8).filter(|block| !child.contains(block));
        let stored = [spare.next().unwrap(), spare.next().unwrap()];
        fs.commit(&mut dir, &[Attr::new(Tag::new(DIRSTRUCT, 0x3ff, 8), Src::Pair(stored))]).unwrap();
        let mut resolved = [0; 2];
        assert_eq!(fs.parent_pair(&stored, &mut resolved), Ok(Bit::Yes));
        assert_eq!(resolved, stored);

        let missing = [20, 21];
        assert_eq!(fs.find_reference(&missing, &mut dir, Reference::Parent), Ok(None));
        assert_eq!(fs.find_reference(&missing, &mut dir, Reference::Predecessor), Ok(None));
        fs.dev.block_count = 1;
        assert_eq!(fs.find_reference(&missing, &mut dir, Reference::Parent), Err(Error::Corrupt));
        assert_eq!(fs.find_reference(&missing, &mut dir, Reference::Predecessor), Err(Error::Corrupt));
    }

    #[test]
    fn metadata_thread_cycle_detection() {
        fn entry(i: u32) -> MDir {
            MDir { tail: [2 * i, 2 * i + 1], ..MDir::NULL }
        }
        let mut walk = Tortoise::new();
        for i in 0..4096 {
            walk.step(&entry(i)).unwrap();
        }
        for prefix in [0, 1, 5, 32] {
            for period in [1, 2, 3, 15, 16, 17, 33] {
                let mut walk = Tortoise::new();
                for i in 0..prefix + period {
                    walk.step(&entry(i)).unwrap();
                }
                let mut detected = false;
                for i in 0..4 * (prefix + period) {
                    let mut next = entry(prefix + i % period);
                    if i / period % 2 == 0 {
                        next.tail.swap(0, 1);
                    }
                    if walk.step(&next) == Err(Error::Corrupt) {
                        detected = true;
                        break;
                    }
                }
                assert!(detected, "missed cycle with prefix {prefix}, period {period}");
            }
        }
    }
}
