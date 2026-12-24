//! Filesystem state shared by all modules, plus the block allocator.

use crate::bd::{self, Cache};
use crate::blocks::{BlockTarget, BlockView};
use crate::dir::{MDir, ReadDir, Survivors};
use crate::tag::{GState, NULL, Tag, pair_same};
use crate::{Buffer, Error, Result, Storage};

pub(crate) const FILE: u16 = 1 << 14;
pub(crate) const DIRECTORY: u16 = 1 << 15;
const DIR_COUNT: u16 = 0x7ff;
const DIR_SPLIT: u16 = 1 << 11;
// Both scans inspect every slot. Directory counts and split state must leave
// the pinned-source and pending-binding bits clear.
const _: () = assert!((DIRECTORY | DIR_COUNT | DIR_SPLIT)
    & (crate::file::F_META_SOURCE | crate::file::F_PENDING_PARENT) == 0);
const BITMAP: u8 = 1;
const INTERRUPTED: u8 = 2;
const PARTIAL_MOUNT: u8 = 16;

/// A pathname lookup has read a complete parent. Only a successful device
/// barrier also certifies that the metadata is durable.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ParentState {
    Observed = 4,
    Durable = 8,
}
const PARENT_BITS: u8 = ParentState::Observed as u8 | ParentState::Durable as u8;

/// An open handle tracked so metadata updates can fix it up.
///
/// A slot without a file or directory flag is available. A closed CTZ
/// writer can leave its head, length and erased frontier in an available
/// slot until the block or slot is reused. For CTZ reads and writes, `block`
/// holds the cursor's physical block. While writing, allocator scans visit it
/// and the chain described by `whead` and `write_size_or_dir_pos`. Private
/// inline edits live in the handle's buffer. While an inline snapshot
/// extends past the handle cache, `head` pins its original block and `whead`
/// holds the payload offset until the writer has crossed that block. Directories use that
/// last word for their iteration position and `[head, size]` for the head pair.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Slot {
    pub flags: u16,
    pub id: u16,
    // Keep the file extent immediately after the flags.
    pub head: u32,
    pub size: u32,
    pub pair: [u32; 2],
    pub block: u32,
    pub whead: u32,
    pub write_size_or_dir_pos: u32,
}

impl Slot {
    #[inline(always)]
    pub fn is_file(&self) -> bool { self.flags & FILE != 0 }

    #[inline(always)]
    pub fn is_dir(&self) -> bool { self.flags & DIRECTORY != 0 }

    #[inline(always)]
    pub fn available(&self) -> bool { self.flags & (FILE | DIRECTORY) == 0 }

    #[inline(always)]
    pub fn release(&mut self) { self.flags = 0; }

    pub fn pending_parent(&self) -> bool {
        self.flags & crate::file::F_PENDING_PARENT != 0
    }

    pub fn pins_inline<S: Storage>(&self) -> bool {
        Self::may_pin_inline::<S>() && self.flags & crate::file::F_META_SOURCE != 0
    }

    /// Inline data occupies one tag payload inside one metadata block.
    /// A cache covering either limit holds every readable inline file.
    pub const fn may_pin_inline<S: Storage>() -> bool {
        S::Cache::SIZE < 0x3fe && (S::Cache::SIZE as u32) < S::BLOCK_SIZE
    }

    /// A log end that fits in 22 bits can share a word with its old entry ID.
    const PACKED_END_MAX: u32 = u32::MAX >> 10;

    /// Retain both possible bindings until the parent commit is known.
    pub fn stage_parent<S: Storage>(&mut self, block: u32, end: u32, after: u16, removed: bool) {
        if S::BLOCK_SIZE <= Self::PACKED_END_MAX {
            self.pair = [block, (end << 10) | u32::from(self.id)];
            self.id = if removed { u16::MAX } else { after };
        } else {
            // The full-width end occupies a word. A namespace edit has at
            // most three splices, so the ID displacement fits in five bits.
            let shift = after.wrapping_sub(self.id) & 0x1f;
            self.pair = [block, end];
            self.id |= (shift << 11) | (u16::from(removed) << 10);
        }
        self.flags |= crate::file::F_PENDING_PARENT;
    }

    pub fn file_entry<S: Storage>(&self, block: u32, end: u32) -> Option<u16> {
        let [old_block, witness] = self.pair;
        if S::BLOCK_SIZE <= Self::PACKED_END_MAX {
            if block == old_block && end == witness >> 10 {
                return Some(witness as u16 & 0x3ff);
            }
            return (self.id != u16::MAX).then_some(self.id);
        }
        let original = self.id & 0x3ff;
        if pair_same(self.pair, [block, end]) { return Some(original); }
        if self.id & 0x400 != 0 { return None; }
        let shift = (self.id as i16) >> 11;
        Some(original.wrapping_add_signed(shift))
    }

    /// Install a verified metadata cursor and the next entry in that pair.
    /// The pair's entry count fits in eleven bits.
    #[inline(never)]
    pub fn set_dir_cursor(&mut self, m: &MDir, id: u16) {
        self.pair = m.pair;
        self.block = m.off;
        self.whead = m.etag.raw();
        self.flags = DIRECTORY | m.count | if m.split { DIR_SPLIT } else { 0 };
        self.id = id;
    }

    pub fn dir_count(&self) -> u16 { self.flags & DIR_COUNT }
    pub fn dir_split(&self) -> bool { self.flags & DIR_SPLIT != 0 }

    pub fn dir_log(&self) -> ReadDir {
        ReadDir { pair: self.pair, off: self.block, etag: Tag(self.whead) }
    }

    /// All-zero so slot arrays initialise with a plain memset.
    pub const FREE: Slot =
        Slot { pair: [0; 2], id: 0, flags: 0, head: 0, size: 0, block: 0, whead: 0, write_size_or_dir_pos: 0 };
}

/// Physical start and remaining length of the usable scan prefix. In bitmap
/// mode, `next` is the bit offset and can also hold 24 leading bitmap bits
/// on narrow caches. Otherwise `next` holds a rotating occupancy word. The
/// checkpoint bounds the search to one device revolution.
#[repr(C)]
pub(crate) struct Lookahead {
    // An empty window can hold the mount's unwrapped CRC seed.
    pub start: u32,
    pub size: u32,
    pub next: u32,
    pub ckpoint: u32,
}

/// Field order is fixed so the hot scalars sit at small offsets, which Thumb
/// can encode in 16-bit loads/stores; the large buffers come last.
#[repr(C)]
pub(crate) struct Fs<'s, S: Storage, const N: usize> {
    pub dev: bd::Media<'s, S>,
    pub root: [u32; 2],
    pub file_max: u32,
    pub name_max: crate::NameLength,
    flags: u8,
    pub attr_max: u16,
    pub gstate: GState,
    pub gdisk: GState,
    pub gdelta: GState,
    pub la: Lookahead,
    /// LOCAL, `count.rs`.
    pub counting: crate::count::Counting,
    /// LOCAL: raised before any directory changes and by every remount, wrapping (`api::DirPlace`).
    pub changes: u32,
    pub slots: [Slot; N],
    pub rcache: Cache<S::Cache>,
}

/// Compile-time guard for `Fs::init_owned_at`: it names every field of `Fs` (no `..`), so adding a field breaks the build
/// here until the in-place initialiser writes it too (a field left unwritten would be read uninitialised).
#[allow(dead_code)]
fn init_owned_at_names_every_field<S: Storage, const N: usize>(f: Fs<'_, S, N>) {
    let Fs { dev: _, root: _, file_max: _, name_max: _, flags: _, attr_max: _, gstate: _, gdisk: _, gdelta: _, la: _, counting: _, changes: _, slots: _, rcache: _ } = f;
}

/// Volume state discovered before any handles open or writes begin.
pub(crate) struct MountedLayout {
    block_count: u32,
    root: [u32; 2],
    file_max: u32,
    name_max: crate::NameLength,
    flags: u8,
    attr_max: u16,
    state: GState,
    seed: u32,
}

/// Slot allocation and bitmap geometry already guarantee an in-range index.
/// Express the bound without division on devices with an irregular capacity.
#[inline(always)]
pub(crate) fn bounded_index(index: usize, capacity: usize) -> usize {
    let last = capacity.saturating_sub(1);
    if capacity.is_power_of_two() { index & last } else { index.min(last) }
}

/// Mark physical blocks in a bounded, wrapping allocation window.
pub(crate) fn marker<B: Buffer>(bits: &mut B, start: u32, len: u32, count: u32) -> impl FnMut(u32) -> Result<()> + '_ {
    move |block| {
        if block >= count { return Err(Error::Corrupt); }
        let off = if block >= start { block - start } else { count - (start - block) };
        if off < len { bits.as_mut()[bounded_index((off / 8) as usize, B::SIZE)] |= 1 << (off % 8); }
        Ok(())
    }
}

/// Remainder for allocator rotation and metadata wear intervals. ARMv6-M
/// has no integer divide instruction.
pub(crate) fn modulo(mut n: u32, d: u32) -> u32 {
    if !cfg!(any(armv6m, test)) { return n.checked_rem(d).unwrap_or(0); }
    if d == 0 { return 0; }
    if d.is_power_of_two() { return n & (d - 1); }
    let mut step = d;
    while step <= n / 2 { step <<= 1; }
    // Subtraction at the final multiple, d itself, leaves a remainder below d.
    while n >= d {
        if n >= step { n -= step; }
        step >>= 1;
    }
    n
}

#[cfg(test)]
#[test]
fn pending_file_keeps_both_entry_ids_and_the_exact_log_position() {
    use crate::ram::RamStorage;

    fn check<const B: u32>() {
        type Flash<'a, const B: u32> = RamStorage<'a, B, 1, 1, 1, 8>;
        for end in [16, B - 1, B] {
            for before in 0u16..0x3ff {
                for shift in -3..=3 {
                    let Some(after) = before.checked_add_signed(shift) else { continue };
                    for removed in [false, true] {
                        let mut slot = Slot { id: before, flags: FILE, ..Slot::FREE };
                        slot.stage_parent::<Flash<B>>(17, end, after, removed);
                        let binding = |block, off| slot.file_entry::<Flash<B>>(block, off);
                        assert_eq!(binding(17, end), Some(before));
                        let changed = (!removed).then_some(after);
                        assert_eq!(binding(17, end - 1), changed);
                        assert_eq!(binding(18, end), changed);
                        if end > Slot::PACKED_END_MAX {
                            assert_eq!(binding(17, end & Slot::PACKED_END_MAX), changed);
                        }
                    }
                }
            }
        }
    }

    check::<512>();
    check::<{ Slot::PACKED_END_MAX }>();
    check::<{ Slot::PACKED_END_MAX + 1 }>();
    check::<{ u32::MAX }>();
}

#[cfg(test)]
#[test]
fn thumb_remainder_matches_native_for_device_and_wear_intervals() {
    for d in [0u32, 1, 2, 3, 127, 128, 501, (1 << 31) - 1, 1 << 31, u32::MAX] {
        for n in [0, 1, d.saturating_sub(1), d, d.saturating_add(1), u32::MAX] {
            assert_eq!(modulo(n, d), n.checked_rem(d).unwrap_or(0));
        }
    }
}

#[cfg(test)]
#[test]
fn caching_a_parent_preserves_pending_allocations_across_wraparound() {
    use crate::ram::RamStorage;

    // A 7-byte read unit leaves 63 bytes in the suffix, including a final
    // partial word. The only live blocks on this volume are the anchor pair.
    let mut image = [0xff; 420 * 72];
    let mut flash = RamStorage::<420, 7, 7, 70, 64>::new(&mut image);
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.format().unwrap();
    fs.mount().unwrap();
    let mut root = MDir::NULL;
    fs.fetch(&mut root, fs.root).unwrap();
    for index in [27, 481, 494] {
        fs.la = Lookahead { start: 70, next: index, size: 10, ckpoint: 10 };
        fs.flags = (fs.flags & !PARENT_BITS) | BITMAP;
        let bits = bd::tail_mut(fs.rcache.buf.as_mut(), 7);
        bits.fill(0);
        for used in [index + 2, index + 3] {
            bits[(used / 8) as usize] |= 1 << (used % 8);
        }
        fs.remember_lookup(&root);
        assert_ne!(fs.flags & BITMAP, 0);
        let mut cached = MDir::NULL;
        assert!(fs.cached_parent(root.pair, &mut cached).is_none());
        fs.cache_parent(&root, ParentState::Durable);
        assert_eq!(fs.la.ckpoint, 10);
        let reads = fs.dev.inner.stats.reads;
        for expected in [70, 71, 2, 3, 4, 5, 6, 7] {
            assert_eq!(fs.alloc(), Ok(expected), "window bit {index}");
        }
        assert_eq!(fs.alloc(), Err(Error::NoSpace));
        assert_eq!(fs.dev.inner.stats.reads, reads, "discarded live bitmap bits at {index}");
    }
}

#[cfg(test)]
#[test]
fn fragmented_allocations_keep_the_first_hole_in_one_scan() {
    use crate::{Filesystem, ram::RamStorage};
    use std::vec;

    fn exercise<const UNIT: u32, const CACHE: usize>() {
        const COUNT: u32 = 192;
        let mut image = vec![0xff; 128 * COUNT as usize];
        let mut ram = RamStorage::<128, UNIT, UNIT, CACHE, 32>::new(&mut image);
        Filesystem::<_, 1>::format(&mut ram).unwrap();
        let mounted = Filesystem::<_, 1>::mount(&mut ram).unwrap();
        mounted.write_file("a", &vec![0x52; 11200]).unwrap();
        mounted.write_file("gap", &[0xe7; 80]).unwrap();
        mounted.write_file("z", &[0x34; 830]).unwrap();
        mounted.remove("gap").unwrap();
        let mut fs = Fs::<_, 1>::new(mounted.unmount());
        fs.mount().unwrap();

        let mut live = [false; COUNT as usize];
        fs.traverse_blocks(&mut |b| { live[b as usize] = true; Ok(()) }, true).unwrap();
        let gap = (0..COUNT).find(|&b| {
            !live[b as usize] && live[((b + 1) % COUNT) as usize] &&
                (1..=72).all(|n| live[((b + COUNT - n) % COUNT) as usize])
        }).expect("isolated free block after a long occupied extent");
        let start = (gap + COUNT - 71) % COUNT;
        fs.la.start = start;
        fs.alloc_drop();
        fs.alloc_scan().unwrap();
        let reads = fs.dev.inner.stats.reads;
        assert_eq!(fs.alloc(), Ok(gap));
        assert_eq!(fs.dev.inner.stats.reads, reads, "first allocation needed another volume walk");
        for offset in 72..COUNT {
            let block = (start + offset) % COUNT;
            if !live[block as usize] {
                assert_eq!(fs.alloc(), Ok(block));
            }
        }
        assert_eq!(fs.alloc(), Err(Error::NoSpace));
    }
    exercise::<8, 8>();  // One rotating word
    exercise::<8, 16>(); // Eight retained bytes
    exercise::<1, 2>();  // One retained byte
    exercise::<8, 64>(); // Full bitmap in the cache suffix
}

#[cfg(test)]
#[test]
fn narrow_cache_keeps_a_fragmented_window_across_the_packed_bitmap_boundary() {
    use crate::ram::RamStorage;

    const COUNT: u32 = 160;
    let mut image = [0xff; 128 * COUNT as usize];
    let mut flash = RamStorage::<128, 16, 16, 32, 32>::new(&mut image);
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.format().unwrap();
    fs.mount().unwrap();

    // The occupied anchor pair straddles the cursor word and cache suffix.
    let start = COUNT - 23;
    fs.la.start = start;
    fs.alloc_drop();
    fs.alloc_scan().unwrap();
    let reads = fs.dev.inner.stats.reads;
    for offset in 0..(24 + 16 * 8) {
        let block = (start + offset) % COUNT;
        if block >= 2 {
            assert_eq!(fs.alloc(), Ok(block));
        }
    }
    assert_eq!(fs.dev.inner.stats.reads, reads);
    for block in (start + 24 + 16 * 8) % COUNT..start {
        assert_eq!(fs.alloc(), Ok(block));
    }
    assert_eq!(fs.alloc(), Err(Error::NoSpace));
}

#[cfg(test)]
#[test]
fn full_bitmap_keeps_both_free_runs_across_wraparound() {
    use crate::ram::RamStorage;

    let mut image = [0xff; 96 * 128];
    let mut flash = RamStorage::<128, 8, 8, 64, 16>::new(&mut image);
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.format().unwrap();
    fs.mount().unwrap();

    // Blocks zero and one separate two free runs longer than a scalar word.
    fs.la.start = 48;
    fs.alloc_drop();
    fs.alloc_scan().unwrap();
    let reads = fs.dev.inner.stats.reads;
    for expected in (48..96).chain(2..48) {
        assert_eq!(fs.alloc(), Ok(expected));
    }
    assert_eq!(fs.alloc(), Err(Error::NoSpace));
    assert_eq!(fs.dev.inner.stats.reads, reads);
}

#[cfg(test)]
#[test]
fn failed_cache_bitmap_walk_discards_the_partial_window() {
    use crate::ram::RamStorage;

    let mut image = [0xff; 16 * 128];
    let mut flash = RamStorage::<128, 8, 8, 64, 16>::new(&mut image);
    let mut fs = Fs::<_, 1>::new(&mut flash);
    fs.format().unwrap();
    fs.mount().unwrap();
    let mut parent = MDir::NULL;
    fs.fetch(&mut parent, fs.root).unwrap();
    fs.cache_parent(&parent, ParentState::Durable);

    // The first anchor member is marked before the second member fails.
    fs.dev.block_count = 1;
    fs.la.start = 0;
    assert_eq!(fs.alloc_scan(), Err(Error::Corrupt));
    assert_eq!(fs.flags & (PARENT_BITS | BITMAP), 0);
    assert_eq!((fs.la.size, fs.la.next), (0, 0));

    fs.dev.block_count = 16;
    fs.alloc_ckpoint();
    assert_eq!(fs.alloc(), Ok(2));
}

/// Advance at most one turn from a valid position, even near u32::MAX.
#[inline]
fn advance(start: u32, steps: u32, count: u32) -> u32 {
    let remaining = count - start;
    if steps >= remaining { steps - remaining } else { start + steps }
}

impl<'s, S: Storage, const N: usize> Fs<'s, S, N> {
    /// Immutable mounts own their cursors in the handles and never prepare writes.
    pub const WRITABLE: bool = N != 0;

    pub const CACHE: u32 = {
        let c = S::Cache::SIZE as u32;
        assert!(S::READ_SIZE > 0 && S::PROG_SIZE > 0 && c > 0, "sizes must be nonzero");
        assert!(c.is_multiple_of(S::READ_SIZE) && c.is_multiple_of(S::PROG_SIZE), "cache must be a multiple of read/prog size");
        assert!(S::BLOCK_SIZE % c == 0, "block size must be a multiple of the cache size");
        assert!(S::BLOCK_SIZE >= 128, "block size must be at least 128");
        assert!(S::Lookahead::SIZE <= (u32::MAX / 8) as usize);
        assert!(S::Lookahead::SIZE > 0, "lookahead must contain at least one byte");
        assert!(S::NAME_MAX <= crate::NAME_MAX as u32 && S::ATTR_MAX <= 1022 && S::FILE_MAX <= 0x7fff_ffff);
        assert!(S::METADATA_MAX <= S::BLOCK_SIZE && S::BLOCK_SIZE % S::METADATA_MAX == 0);
        assert!(S::METADATA_MAX % S::READ_SIZE == 0 && S::METADATA_MAX % S::PROG_SIZE == 0);
        assert!(S::INLINE_MAX <= c && S::INLINE_MAX <= S::ATTR_MAX && S::INLINE_MAX <= S::METADATA_MAX / 8);
        c
    };
    pub const LOOKAHEAD_BITS: u32 = 8 * S::Lookahead::SIZE as u32;

    // A one-byte cursor leaves three bytes for the start of the bitmap.
    // Only scratch scans use this encoding, and the suffix cannot hold a
    // 32-byte parent descriptor at this geometry.
    const CACHE_BITMAP_BITS: u32 = (Self::CACHE - bd::read_capacity::<S>()).saturating_mul(8);
    const PACKED_BITMAP: bool = Self::CACHE_BITMAP_BITS != 0 &&
        Self::CACHE_BITMAP_BITS <= u8::MAX as u32 - 24 && Self::LOOKAHEAD_BITS > Self::CACHE_BITMAP_BITS;

    /// A constant (all-zero) initialiser lets the struct be cleared in place
    /// instead of building the array on the stack and copying it.
    const FREE_SLOTS: [Slot; N] = [Slot::FREE; N];

    #[inline(never)]
    pub fn new(dev: &'s mut S) -> Self {
        let _ = Self::CACHE;
        Fs {
            dev: bd::Media::new(dev),
            rcache: Cache::new(),
            la: Lookahead { start: 0, size: 0, next: 0, ckpoint: 0 },
            counting: crate::count::Counting::NONE,
            changes: 0,
            root: [NULL; 2],
            gstate: GState::ZERO,
            gdisk: GState::ZERO,
            gdelta: GState::ZERO,
            name_max: S::NAME_MAX as crate::NameLength,
            flags: 0,
            file_max: S::FILE_MAX,
            attr_max: S::ATTR_MAX as u16,
            slots: Self::FREE_SLOTS,
        }
    }

    /// A filesystem that owns its storage (the slot API, `volume.rs`).
    #[inline(never)]
    pub fn new_owned(dev: S) -> Self {
        let _ = Self::CACHE;
        Fs {
            dev: bd::Media::owned(dev),
            rcache: Cache::new(),
            la: Lookahead { start: 0, size: 0, next: 0, ckpoint: 0 },
            counting: crate::count::Counting::NONE,
            changes: 0,
            root: [NULL; 2],
            gstate: GState::ZERO,
            gdisk: GState::ZERO,
            gdelta: GState::ZERO,
            name_max: S::NAME_MAX as crate::NameLength,
            flags: 0,
            file_max: S::FILE_MAX,
            attr_max: S::ATTR_MAX as u16,
            slots: Self::FREE_SLOTS,
        }
    }

    /// `new_owned`, written at `p` field by field (no by-value `Fs` on the stack: it holds the 4 KiB cache and the slots).
    ///
    /// # Safety
    /// `p` is valid for writes of `Self` and aligned; nothing refers into it.
    #[allow(unsafe_code)]
    pub unsafe fn init_owned_at(p: *mut Self, dev: S) {
        use core::ptr::addr_of_mut;
        let _ = Self::CACHE;
        // SAFETY: the caller's contract; every field is written exactly once, none is read before.
        unsafe {
            addr_of_mut!((*p).dev).write(bd::Media::owned(dev));
            addr_of_mut!((*p).root).write([NULL; 2]);
            addr_of_mut!((*p).file_max).write(S::FILE_MAX);
            addr_of_mut!((*p).name_max).write(S::NAME_MAX as crate::NameLength);
            addr_of_mut!((*p).flags).write(0);
            addr_of_mut!((*p).attr_max).write(S::ATTR_MAX as u16);
            addr_of_mut!((*p).gstate).write(GState::ZERO);
            addr_of_mut!((*p).gdisk).write(GState::ZERO);
            addr_of_mut!((*p).gdelta).write(GState::ZERO);
            addr_of_mut!((*p).la).write(Lookahead { start: 0, size: 0, next: 0, ckpoint: 0 });
            addr_of_mut!((*p).counting).write(crate::count::Counting::NONE);
            addr_of_mut!((*p).changes).write(0);
            addr_of_mut!((*p).slots).write(Self::FREE_SLOTS);
            Cache::<S::Cache>::init_at(addr_of_mut!((*p).rcache));
        }
    }

    /// Back to the state of a fresh `new_owned` over the same storage, without building a second filesystem value
    /// (the slot API reuses one in place; local change, see PROVENANCE.md). The storage must be attached again first
    /// when its geometry can change: the block count is read anew.
    pub fn reset(&mut self) {
        self.dev.reports = 0;
        self.dev.block_count = self.dev.inner.block_count();
        self.rcache.drop();
        self.la = Lookahead { start: 0, size: 0, next: 0, ckpoint: 0 };
        self.counting = crate::count::Counting::NONE;
        self.changed();
        self.root = [NULL; 2];
        self.gstate = GState::ZERO;
        self.gdisk = GState::ZERO;
        self.gdelta = GState::ZERO;
        self.name_max = S::NAME_MAX as crate::NameLength;
        self.flags = 0;
        self.file_max = S::FILE_MAX;
        self.attr_max = S::ATTR_MAX as u16;
        self.slots = Self::FREE_SLOTS;
    }

    /// Scan with a short device borrow and carry forward only validated state.
    #[inline(always)]
    pub fn discover(dev: &mut S) -> Result<MountedLayout> {
        let mut mounted = Fs::<S, N>::new(dev);
        mounted.mount_fresh()?;
        Ok(MountedLayout {
            block_count: mounted.dev.block_count,
            root: mounted.root,
            file_max: mounted.file_max,
            name_max: mounted.name_max,
            flags: mounted.flags,
            attr_max: mounted.attr_max,
            state: mounted.gstate,
            seed: mounted.la.start,
        })
    }

    #[inline(always)]
    pub fn from_layout(dev: &'s mut S, layout: MountedLayout) -> Self {
        let block_count = layout.block_count;
        Self {
            dev: bd::Media { inner: bd::Held::Borrowed(dev), reports: 0, block_count },
            root: layout.root,
            file_max: layout.file_max,
            name_max: layout.name_max,
            flags: layout.flags,
            attr_max: layout.attr_max,
            gstate: layout.state,
            gdisk: layout.state,
            gdelta: GState::ZERO,
            la: Lookahead {
                start: layout.seed,
                size: 0,
                next: 0,
                ckpoint: if Self::WRITABLE { block_count } else { 0 },
            },
            counting: crate::count::Counting::NONE,
            changes: 0,
            slots: Self::FREE_SLOTS,
            rcache: Cache::new(),
        }
    }

    /// Panic-free slot access (`i` is always a valid index in practice).
    #[inline(always)]
    pub fn sl(&mut self, i: usize) -> &mut Slot {
        &mut self.slots[bounded_index(i, N)]
    }

    fn parent_record(&mut self) -> Option<&mut [u8; 32]> {
        self.rcache.buf.as_mut().get_mut(bd::read_capacity::<S>() as usize..)?.first_chunk_mut()
    }

    /// Use only an empty suffix for a lookup. Keep an allocation window or a
    /// previously synced parent available to its owner.
    pub fn remember_lookup(&mut self, dir: &MDir) {
        // An immutable mount uses the entire shared cache for file reads.
        if Self::WRITABLE && self.flags & (BITMAP | PARENT_BITS) == 0 {
            self.cache_parent(dir, ParentState::Observed);
        }
    }

    pub fn cache_parent(&mut self, dir: &MDir, state: ParentState) {
        let prefix = bd::read_capacity::<S>();
        if Self::CACHE - prefix < 32 { return; }
        let suffix = bd::tail_mut(self.rcache.buf.as_mut(), prefix as usize);
        if self.flags & BITMAP != 0 {
            let index = self.la.next;
            let tail = bd::tail(suffix, (index / 8) as usize);
            let shift = index % 8;
            // Unused high bits do not extend the already bounded window.
            let mut bytes = [0; 4];
            bd::copy(&mut bytes, tail);
            self.la.next = u32::from_le_bytes(bytes) >> shift;
            self.la.size = self.la.size.min(32 - shift);
        }
        let Some(bytes) = suffix.first_chunk_mut::<32>() else { return; };
        let flags = u32::from(dir.count) | (u32::from(dir.erased) << 16) | (u32::from(dir.split) << 24);
        let words = [dir.pair[0].to_le_bytes(), dir.pair[1].to_le_bytes(),
            dir.off.to_le_bytes(), dir.etag.raw().to_le_bytes(), dir.rev.to_le_bytes(),
            flags.to_le_bytes(), dir.tail[0].to_le_bytes(), dir.tail[1].to_le_bytes()];
        bytes.copy_from_slice(words.as_flattened());
        self.flags = (self.flags & !(PARENT_BITS | BITMAP)) | state as u8;
    }

    pub fn forget_parent(&mut self) {
        self.flags &= !PARENT_BITS;
    }

    pub fn cached_parent(&mut self, pair: [u32; 2], dir: &mut MDir) -> Option<ParentState> {
        #[inline(always)]
        fn word<const I: usize>(b: &[u8; 32]) -> u32 {
            u32::from_le_bytes([b[I], b[I + 1], b[I + 2], b[I + 3]])
        }
        let state = self.flags & PARENT_BITS;
        if state == 0 { return None; }
        if let Some(b) = self.parent_record() {
            if pair_same([word::<0>(b), word::<4>(b)], pair) {
                let (off, etag) = (word::<8>(b), word::<12>(b));
                *dir = MDir { cursor: ReadDir { pair, off, etag: Tag(etag) }, rev: word::<16>(b),
                    count: u16::from_le_bytes([b[20], b[21]]), erased: b[22] != 0,
                    split: b[23] != 0, tail: [word::<24>(b), word::<28>(b)] };
                return Some(if state == ParentState::Durable as u8 { ParentState::Durable } else { ParentState::Observed });
            }
        }
        None
    }

    // ---- block device shortcuts through the shared caches -----------------

    #[inline]
    pub fn read(&mut self, hint: u32, block: u32, off: u32, out: &mut [u8]) -> Result<()> {
        bd::read(&mut self.dev, None, &mut self.rcache, hint, block, off, out)
    }
    #[inline(always)]
    pub fn crc(&mut self, hint: u32, block: u32, off: u32, len: u32, seed: u32) -> Result<u32> {
        bd::crc(&mut self.dev, &mut self.rcache, hint, block, off, len, seed)
    }
    // ---- allocator ---------------------------------------------------------

    #[inline]
    pub fn alloc_ckpoint(&mut self) {
        self.la.ckpoint = self.dev.block_count;
    }

    pub fn alloc_drop(&mut self) {
        self.la.size = 0;
        self.la.next = 0;
        self.release_bitmap();
        self.alloc_ckpoint();
    }

    fn release_bitmap(&mut self) {
        self.flags &= !BITMAP;
    }

    /// Whoever remembers a place in a directory has to look it up again.
    pub fn changed(&mut self) { self.changes = self.changes.wrapping_add(1); }

    pub fn interrupted(&self) -> bool { self.flags & INTERRUPTED != 0 }
    pub fn mark_interrupted(&mut self) { self.flags |= INTERRUPTED; }
    pub fn mark_partial_mount(&mut self) { self.flags |= PARTIAL_MOUNT | INTERRUPTED; }
    pub fn partial_mount(&self) -> bool { self.flags & PARTIAL_MOUNT != 0 }
    pub fn clear_interrupted(&mut self) { self.flags &= !(INTERRUPTED | PARTIAL_MOUNT); }

    #[inline]
    pub fn normalize_alloc_start(&mut self) {
        self.la.start = modulo(self.la.start, self.dev.block_count);
    }

    pub(crate) fn mark_cache_bitmap(&mut self, block: u32) -> Result<()> {
        let count = self.dev.block_count;
        if block >= count { return Err(Error::Corrupt); }
        let start = self.la.start;
        let offset = if block >= start { block - start } else { count - (start - block) };
        if offset < self.la.size {
            let index = bd::read_capacity::<S>() as usize + (offset / 8) as usize;
            *self.rcache.buf.as_mut().get_mut(index).ok_or(Error::Corrupt)? |= 1 << (offset % 8);
        }
        Ok(())
    }

    pub fn alloc_scan(&mut self) -> Result<()> {
        self.refill_allocation(None)
    }

    fn refill_allocation(&mut self, survivor: Option<&Survivors<'_>>) -> Result<()> {
        self.normalize_alloc_start();
        self.la.next = 0;
        self.la.size = Self::LOOKAHEAD_BITS.min(self.la.ckpoint);

        if const { (Self::CACHE - bd::read_capacity::<S>()) as usize >= S::Lookahead::SIZE } {
            // The metadata walk fills only the read-cache prefix. Use the
            // suffix for the new bitmap and publish it after a complete walk.
            self.flags &= !(PARENT_BITS | BITMAP);
            let suffix = bd::tail_mut(self.rcache.buf.as_mut(), bd::read_capacity::<S>() as usize);
            let Some(bits) = suffix.get_mut(..S::Lookahead::SIZE) else {
                self.alloc_drop();
                return Err(Error::Corrupt);
            };
            bits.fill(0);
            if let Err(error) = self.traverse_cache_bitmap(survivor) {
                self.alloc_drop();
                return Err(error);
            }
            self.flags |= BITMAP;
            if self.consume(0) {
                while self.consume(1) {}
            }
            return Ok(());
        }
        self.scan_scratch_bitmap(survivor)
    }

    #[inline(never)]
    fn scan_scratch_bitmap(&mut self, survivor: Option<&Survivors<'_>>) -> Result<()> {
        let mut bitmap = S::Lookahead::filled(0);
        let scan = {
            let mut mark = marker(&mut bitmap, self.la.start, self.la.size, self.dev.block_count);
            self.inventory(&mut BlockTarget::Visitor(&mut mark), true, survivor)
        };
        if let Err(e) = scan {
            self.alloc_drop();
            return Err(e);
        }
        let read_capacity = bd::read_capacity::<S>() as usize;
        let suffix = Self::CACHE as usize - read_capacity;
        // Keep a long free run in scalars, leaving the cache suffix available
        // for a parent descriptor. Preserve short interleaved holes exactly.
        let mut first = 0;
        let mut end = 0;
        while end < self.la.size {
            let byte = bitmap.as_ref()[bounded_index((end / 8) as usize, S::Lookahead::SIZE)];
            if byte & (1 << (end % 8)) != 0 {
                if first < end { break; }
                first += 1;
            }
            end += 1;
        }
        if end < self.la.size && end - first < 32 {
            // Retain the part containing the first hole. The scalar
            // encoding repeats whole words; the cache can start at any byte.
            let alignment = if suffix == 0 { 32 } else { 8 };
            let prefix = bd::align_down(first, alignment);
            self.la.start = advance(self.la.start, prefix, self.dev.block_count);
            self.la.ckpoint -= prefix;
            self.la.size -= prefix;
            first -= prefix;
            let bytes = bd::tail(bitmap.as_ref(), (prefix / 8) as usize);
            if suffix == 0 {
                // With a one-read-unit cache there is no suffix. Keep one
                // occupancy word, repeated only over identical scan words.
                let mut words = bytes.chunks_exact(4)
                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                let mask = words.next().unwrap_or_else(|| {
                    // A short window can end before the first complete word.
                    // Zero-fill past its end, where no blocks can be allocated.
                    let mut word = [0; 4];
                    if S::Lookahead::SIZE % 4 != 0 {
                        bd::copy(&mut word, bytes);
                    }
                    u32::from_le_bytes(word)
                });
                let count = 1 + words.take_while(|&w| w == mask).count();
                self.la.size = self.la.size.min(32 * count as u32);
                self.la.next = mask;
            } else {
                let dst = bd::tail_mut(self.rcache.buf.as_mut(), read_capacity);
                let retained = if Self::PACKED_BITMAP {
                    let mut word = [0; 4];
                    let count = bd::copy(&mut word[1..], bytes);
                    self.la.next = u32::from_le_bytes(word);
                    count + bd::copy(dst, bd::tail(bytes, count))
                } else {
                    bd::copy(dst, bytes)
                };
                self.la.size = self.la.size.min(retained as u32 * 8);
                self.flags = (self.flags & !PARENT_BITS) | BITMAP;
            }
        } else {
            self.la.size = end;
            self.release_bitmap();
        }
        self.consume(first);
        Ok(())
    }

    /// Advance the window and report whether its new first block is occupied.
    fn consume(&mut self, n: u32) -> bool {
        self.la.start = advance(self.la.start, n, self.dev.block_count);
        self.la.size -= n;
        self.la.ckpoint -= n;
        let occupied = if Self::CACHE == bd::read_capacity::<S>() || self.flags & BITMAP == 0 {
            self.la.next = self.la.next.rotate_right(n);
            self.la.next & 1 != 0
        } else {
            self.la.next += n;
            let i = if Self::PACKED_BITMAP { u32::from(self.la.next as u8) } else { self.la.next };
            if Self::PACKED_BITMAP && i < 24 {
                self.la.next.wrapping_shr(i + 8) & 1 != 0
            } else {
                let i = if Self::PACKED_BITMAP { i - 24 } else { i };
                let byte = bd::read_capacity::<S>() as usize + (i / 8) as usize;
                self.rcache.buf.as_ref()[bounded_index(byte, S::Cache::SIZE)] & (1 << (i % 8)) != 0
            }
        };
        self.la.size != 0 && occupied
    }

    pub fn alloc(&mut self) -> Result<u32> {
        self.alloc_with_survivor(None)
    }

    pub fn alloc_with_survivor(&mut self, survivor: Option<&Survivors<'_>>) -> Result<u32> {
        while self.la.size == 0 {
            if self.la.ckpoint == 0 { return Err(Error::NoSpace); }
            self.refill_allocation(survivor)?;
        }
        let block = self.la.start;
        for slot in &mut self.slots {
            if slot.flags == crate::file::F_ERASED_TAIL && slot.head == block {
                slot.flags = 0;
            }
        }
        self.counting.taken = self.counting.taken.wrapping_add(1);
        // Put the cursor on the next free block before renewing a checkpoint.
        while self.consume(1) {}
        Ok(block)
    }

}
