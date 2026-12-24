//! Cached block device access. Free functions over explicit caches so that a
//! file's cache (owned by the `File` handle) and the filesystem's caches can be
//! combined without aliasing.
//!
//! All slicing goes through the panic-free helpers below: out-of-range views
//! become empty slices, so no panic paths (or their location tables) are
//! linked in.

use crate::tag::crc32;
use crate::{Buffer, Error, Result, Storage};

/// Ordering represented by the sign of a word, which passes in registers
/// inside a fallible return on 32-bit targets.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(crate) struct Cmp(i32);

impl Cmp {
    pub const LESS: Self = Self(-1);
    pub const EQUAL: Self = Self(0);

    pub const fn diff(a: usize, b: usize) -> Self { Self(a as i32 - b as i32) }

    pub fn is_eq(self) -> bool { self.0 == 0 }

    pub fn is_gt(self) -> bool { self.0 > 0 }

    #[cfg(feature = "migrate")]
    pub fn ordering(self) -> core::cmp::Ordering { self.0.cmp(&0) }
}

#[repr(C)]
pub(crate) struct CachePosition {
    pub block: u32,
    pub off: u32,
    pub size: u32,
}

#[repr(C)]
pub(crate) struct Cache<B> {
    position: CachePosition,
    pub buf: B,
}

/// Compile-time guard for `Cache::init_at`: every field named, so a new one breaks the build until it is initialised.
#[allow(dead_code)]
fn cache_init_at_names_every_field<B>(c: Cache<B>) {
    let Cache { position: _, buf: _ } = c;
}

// Cache bytes and their position remain separately borrowable.
impl<B> core::ops::Deref for Cache<B> {
    type Target = CachePosition;
    #[inline(always)]
    fn deref(&self) -> &Self::Target { &self.position }
}

impl<B> core::ops::DerefMut for Cache<B> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.position }
}

pub(crate) struct ProgramView<'a> {
    position: &'a mut CachePosition,
    buf: &'a mut [u8],
}

impl<B: Buffer> Cache<B> {
    pub fn new() -> Self {
        Self { position: CachePosition { block: 0, off: 0, size: 0 }, buf: B::filled(0) }
    }

    /// `new`, written at `p` (the slot API builds a volume in a static without a by-value copy of it).
    ///
    /// # Safety
    /// `p` is valid for writes of `Self` and aligned.
    #[allow(unsafe_code)]
    pub unsafe fn init_at(p: *mut Self) {
        use core::ptr::addr_of_mut;
        // SAFETY: the caller's contract; each field is written once.
        unsafe {
            addr_of_mut!((*p).position).write(CachePosition { block: 0, off: 0, size: 0 });
            addr_of_mut!((*p).buf).write(B::filled(0));
        }
    }

    pub(crate) fn program_view(&mut self) -> ProgramView<'_> {
        ProgramView { position: &mut self.position, buf: self.buf.as_mut() }
    }

    /// Only the first `size` bytes belong to this window.
    #[inline]
    pub fn drop(&mut self) {
        self.position.size = 0;
    }
}

/// Metadata updates can stream through a small program window even when the
/// device uses a much larger read and file cache.
pub(crate) type MetadataBuffer = [u8; 64];

pub(crate) const fn use_small_program_window<S: Storage>() -> bool {
    let size = MetadataBuffer::SIZE;
    // Keep device-provided backing storage with a distinct layout or
    // an owned resource that needs its destructor.
    S::Cache::SIZE > 2 * size
        && core::mem::size_of::<S::Cache>() == S::Cache::SIZE
        && core::mem::align_of::<S::Cache>() == core::mem::align_of::<MetadataBuffer>()
        && !core::mem::needs_drop::<S::Cache>()
        && (size as u32).is_multiple_of(S::PROG_SIZE)
        && S::BLOCK_SIZE.is_multiple_of(size as u32)
}

/// Either an owned cache or its borrowed view. Sharing the view lets file
/// data and metadata with different buffer sizes use the same writer.
pub(crate) trait ProgramWindow {
    fn capacity(&self) -> u32;
    fn parts(&mut self) -> (&mut CachePosition, &mut [u8]);
    fn discard(&mut self);
}

impl<B: Buffer> ProgramWindow for Cache<B> {
    #[inline(always)]
    fn capacity(&self) -> u32 { B::SIZE as u32 }
    #[inline(always)]
    fn parts(&mut self) -> (&mut CachePosition, &mut [u8]) {
        (&mut self.position, self.buf.as_mut())
    }
    #[inline(always)]
    fn discard(&mut self) { self.drop(); }
}

impl ProgramWindow for ProgramView<'_> {
    #[inline(always)]
    fn capacity(&self) -> u32 { self.buf.len() as u32 }
    #[inline(always)]
    fn parts(&mut self) -> (&mut CachePosition, &mut [u8]) {
        (self.position, self.buf)
    }
    #[inline(always)]
    fn discard(&mut self) { self.position.size = 0; }
}

// ---- panic-free slicing -------------------------------------------------------

/// `b[i..]`, or empty.
#[inline]
pub(crate) fn tail(b: &[u8], i: usize) -> &[u8] {
    b.get(i.min(b.len())..).unwrap_or_default()
}
/// `b[i..]`, or empty.
#[inline]
pub(crate) fn tail_mut(b: &mut [u8], i: usize) -> &mut [u8] {
    let at = i.min(b.len());
    b.get_mut(at..).unwrap_or_default()
}
/// `b[..n]`, clamped to the length.
#[inline(always)]
pub(crate) fn head(b: &[u8], n: usize) -> &[u8] {
    b.get(..n.min(b.len())).unwrap_or(&[])
}
/// `b[..n]`, clamped to the length.
#[inline(always)]
pub(crate) fn head_mut(b: &mut [u8], n: usize) -> &mut [u8] {
    let n = n.min(b.len());
    match b.get_mut(..n) {
        Some(s) => s,
        None => &mut [],
    }
}
/// Copy the common prefix and return its length. Share this bounded copy
/// between cache fills, programs and inline files on small targets.
#[cfg_attr(target_os = "none", inline(never))]
#[cfg_attr(not(target_os = "none"), inline)]
pub(crate) fn copy(dst: &mut [u8], src: &[u8]) -> usize {
    let n = dst.len().min(src.len());
    for (to, from) in dst.iter_mut().zip(src) {
        *to = *from;
    }
    n
}

#[inline(always)]
const fn use_grouped_remainder(unit: u32) -> bool {
    cfg!(any(armv6m, test)) && unit != 0 && !unit.is_power_of_two()
}

/// Remove whole groups using a power-of-two ceiling at least as large as the
/// divisor. Return the quotient so far and a remainder below the ceiling.
#[inline(always)]
pub(crate) const fn divide_in_groups(mut value: u32, divisor: u32, ceiling: u32) -> (u32, u32) {
    let mut quotient = 0;
    while value >= ceiling {
        let groups = value / ceiling;
        value = value % ceiling + (ceiling - divisor) * groups;
        quotient += groups;
    }
    (quotient, value)
}

/// Align irregular units with shifts on ARMv6-M. The final remainder needs
/// at most one subtraction.
#[inline(always)]
const fn alignment_remainder(value: u32, unit: u32) -> u32 {
    if !use_grouped_remainder(unit) { return value % unit; }
    let Some(ceiling) = unit.checked_next_power_of_two() else {
        return if value >= unit { value - unit } else { value };
    };
    let (_, remainder) = divide_in_groups(value, unit, ceiling);
    if remainder >= unit { remainder - unit } else { remainder }
}

#[inline(always)]
pub(crate) const fn is_aligned(value: u32, unit: u32) -> bool {
    if use_grouped_remainder(unit) {
        alignment_remainder(value, unit) == 0
    } else {
        value.is_multiple_of(unit)
    }
}

#[inline(always)]
pub(crate) const fn align_down(v: u32, a: u32) -> u32 {
    v - alignment_remainder(v, a)
}

#[inline(always)]
pub(crate) const fn align_up(v: u32, a: u32) -> u32 {
    if use_grouped_remainder(a) {
        let rem = alignment_remainder(v, a);
        if rem == 0 { v } else { v + (a - rem) }
    } else {
        v.div_ceil(a) * a
    }
}

/// If `c` caches `off` of `block`, the cached bytes from there on.
// Share the bounds and slicing code on Thumb-1 and wider embedded caches.
// Narrow Thumb-2 caches probe the window often enough to inline the check.
#[inline(always)]
pub(crate) fn hit<B: Buffer>(c: &Cache<B>, block: u32, off: u32) -> Option<&[u8]> {
    if cfg!(target_os = "none") && (cfg!(armv6m) || B::SIZE > 32) {
        find_window(c, block, off)
    } else {
        cache_window(c, block, off)
    }
}

#[inline(never)]
fn find_window<B: Buffer>(c: &Cache<B>, block: u32, off: u32) -> Option<&[u8]> {
    cache_window(c, block, off)
}

#[inline(always)]
fn cache_window<B: Buffer>(c: &Cache<B>, block: u32, off: u32) -> Option<&[u8]> {
    let index = off.wrapping_sub(c.off);
    if block == c.block && index < c.size {
        c.buf.as_ref().get(index as usize..c.size as usize)
    } else {
        None
    }
}

/// Distance from `off` to the start of `c`'s window if that lies ahead.
#[inline(always)]
fn ahead<B: Buffer>(c: &Cache<B>, block: u32, off: u32, diff: u32) -> u32 {
    if c.size != 0 && block == c.block && off < c.off { diff.min(c.off - off) } else { diff }
}

/// Bound cache fills to an aligned prefix. The mount uses the suffix for
/// fragmented allocation windows or one committed parent.
pub(crate) const fn read_capacity<S: Storage>() -> u32 {
    let cache = S::Cache::SIZE as u32;
    let wanted = if S::Lookahead::SIZE < 32 { 32 } else { S::Lookahead::SIZE as u32 };
    let front = align_down(cache.saturating_sub(wanted), S::READ_SIZE);
    if front < S::READ_SIZE { S::READ_SIZE } else { front }
}

/// Replace the window. A failed read can already have overwritten part of it.
// Inline the refill on ARMv6-M to reduce peak stack usage during mount.
#[cfg_attr(all(target_os = "none", not(armv6m)), inline(never))]
#[cfg_attr(any(not(target_os = "none"), armv6m), inline(always))]
fn refill<S: Storage>(dev: &mut S, cache: &mut Cache<S::Cache>, block: u32, start: u32, len: u32) -> Result<()> {
    cache.block = block;
    cache.off = start;
    cache.size = len;
    let result = dev.read(block, start, head_mut(cache.buf.as_mut(), len as usize));
    if result.is_err() {
        cache.drop();
    }
    result
}

/// A zero hint lets a backward metadata walk fill earlier read units.
/// Freestanding builds and smaller blocks use a four-byte forward hint.
pub(crate) const fn reverse_word_hint<S: Storage>() -> u32 {
    if cfg!(not(target_os = "none")) && S::BLOCK_SIZE >= 4096 && S::READ_SIZE >= 4
        && read_capacity::<S>() > S::READ_SIZE {
        0
    } else {
        4
    }
}

/// Read the aligned units that intersect a checked, nonempty request, up to
/// the metadata cache's capacity.
#[cfg(any(target_os = "none", test))]
#[inline(always)]
fn required_read_len<S: Storage>(prefix: u32, required: u32) -> u32 {
    let capacity = read_capacity::<S>();
    let unit = S::READ_SIZE;
    if capacity - unit <= unit {
        if capacity == unit || required > unit - prefix { capacity } else { unit }
    } else {
        align_up((prefix + required).min(capacity), unit)
    }
}

/// Embedded refills only read units that intersect the requested bytes.
/// Hosted refills can use the caller's read-ahead hint.
#[inline(always)]
fn refill_request(required: u32, hint: u32) -> u32 {
    if cfg!(target_os = "none") { required } else { hint }
}

fn load<S: Storage>(dev: &mut S, rc: &mut Cache<S::Cache>, request: u32, block: u32, off: u32) -> Result<()> {
    let start = align_down(off, S::READ_SIZE);
    let prefix = off - start;

    #[cfg(target_os = "none")]
    let len = required_read_len::<S>(prefix, request);

    #[cfg(not(target_os = "none"))]
    let len = {
        let hint = request;
        // Preserve the usual stitching when the word spans two read units.
        if reverse_word_hint::<S>() == 0 && hint == 0 && prefix <= S::READ_SIZE - 4 {
            let end = start + S::READ_SIZE;
            let len = end.min(read_capacity::<S>());
            return refill(dev, rc, block, end - len, len);
        }
        let available = read_capacity::<S>().min(S::BLOCK_SIZE - start);
        if hint <= S::READ_SIZE - prefix {
            S::READ_SIZE
        } else if read_capacity::<S>() / S::READ_SIZE <= 2 || hint >= available {
            // Once the first read unit is too short, a two-unit cache is full.
            available
        } else {
            align_up(prefix.saturating_add(hint).min(available), S::READ_SIZE)
        }
    };
    refill(dev, rc, block, start, len)
}

#[inline]
fn check<S: Storage>(bc: u32, block: u32, off: u32, len: usize) -> Result<()> {
    check_span::<S>(bc, block, off, u32::try_from(len).map_err(|_| Error::Corrupt)?).map(|_| ())
}

/// Return the checked end of a range in one physical block.
fn check_span<S: Storage>(bc: u32, block: u32, off: u32, len: u32) -> Result<u32> {
    let end = off.checked_add(len).ok_or(Error::Corrupt)?;
    if end > S::BLOCK_SIZE || outside_volume(block, bc) {
        return Err(Error::Corrupt);
    }
    Ok(end)
}

/// A zero block count defers the bound until the superblock is read.
#[inline(always)]
pub(crate) const fn outside_volume(block: u32, count: u32) -> bool {
    block > count.wrapping_sub(1)
}

/// Read through optional program cache and the read cache.
pub(crate) fn read<S: Storage>(
    dev: &mut Media<'_, S>,
    pc: Option<&Cache<S::Cache>>,
    rc: &mut Cache<S::Cache>,
    hint: u32,
    block: u32,
    mut off: u32,
    out: &mut [u8],
) -> Result<()> {
    check::<S>(dev.block_count, block, off, out.len())?;
    let mut dst = out;
    while !dst.is_empty() {
        let size = dst.len() as u32;
        let limit = pc.map_or(size, |cache| ahead(cache, block, off, size));
        let next = head_mut(dst, limit as usize);
        let cached = pc.and_then(|cache| hit(cache, block, off)).or_else(|| hit(rc, block, off));
        let n = if let Some(bytes) = cached {
            copy(next, bytes)
        } else if (cfg!(target_os = "none") || size >= hint)
            && is_aligned(off, S::READ_SIZE) && limit >= S::READ_SIZE
        {
            // An embedded read can put complete units straight in the destination.
            let aligned = align_down(limit, S::READ_SIZE) as usize;
            dev.reads = dev.reads.wrapping_add(1);
            dev.inner.read(block, off, head_mut(next, aligned))?;
            aligned
        } else {
            dev.reads = dev.reads.wrapping_add(1);
            load(&mut *dev.inner, rc, refill_request(limit, hint), block, off)?;
            continue;
        };
        dst = tail_mut(dst, n);
        off += n as u32;
    }
    Ok(())
}

/// Copy from this block into a nonempty buffer and return the byte count.
/// The caller publishes the cursor once every transfer in the block succeeds.
#[cfg_attr(target_os = "none", inline)]
#[cfg_attr(not(target_os = "none"), inline(always))]
pub(crate) fn read_file_block<S: Storage>(
    dev: &mut Media<'_, S>, cache: &mut Cache<S::Cache>, block: u32, mut off: u32, mut dst: &mut [u8],
) -> Result<usize> {
    let total = dst.len();
    // Hosted small reads often fit entirely in the current window.
    #[cfg(not(target_os = "none"))]
    if let Some(bytes) = hit(cache, block, off).and_then(|window| window.get(..total)) {
        dst.copy_from_slice(bytes);
        return Ok(total);
    }
    loop {
        let n = read_file_chunk(dev, cache, block, off, dst)?;
        off += n as u32;
        dst = tail_mut(dst, n);
        if dst.is_empty() || off == S::BLOCK_SIZE { return Ok(total - dst.len()); }
    }
}

/// Read the next contiguous part of a payload using the full cache window.
/// Aligned transfers of at least one cache go straight to the caller.
#[cfg_attr(not(target_os = "none"), inline(always))]
fn read_file_chunk<S: Storage>(
    dev: &mut Media<'_, S>, cache: &mut Cache<S::Cache>, block: u32, off: u32, dst: &mut [u8],
) -> Result<usize> {
    let bytes = match hit(cache, block, off) {
        Some(bytes) => bytes,
        None => {
            if off >= S::BLOCK_SIZE || outside_volume(block, dev.block_count) {
                return Err(Error::Corrupt);
            }
            let len = dst.len().min((S::BLOCK_SIZE - off) as usize);
            if len >= S::Cache::SIZE && is_aligned(off, S::READ_SIZE) {
                let n = align_down(len as u32, S::READ_SIZE) as usize;
                dev.inner.read(block, off, head_mut(dst, n))?;
                return Ok(n);
            }
            let start = align_down(off, S::READ_SIZE);
            let len = (S::Cache::SIZE as u32).min(S::BLOCK_SIZE - start);
            refill(&mut *dev.inner, cache, block, start, len)?;
            cache.buf.as_ref().get((off - start) as usize..len as usize).unwrap_or_default()
        }
    };
    Ok(copy(dst, bytes))
}

/// Collect a metadata word through an immutable mount's shared read window.
/// A tag need not be aligned and can straddle two windows.
pub(crate) fn read_word<S: Storage>(
    dev: &mut Media<'_, S>, cache: &mut Cache<S::Cache>, hint: u32, block: u32, off: u32,
) -> Result<u32> {
    check::<S>(dev.block_count, block, off, 4)?;
    let mut word = [0; 4];
    let mut filled = 0;
    while filled < word.len() {
        let pos = off + filled as u32;
        if let Some(bytes) = hit(cache, block, pos) {
            filled += copy(tail_mut(&mut word, filled), bytes);
        } else {
            load(&mut *dev.inner, cache, refill_request((word.len() - filled) as u32, hint), block, pos)?;
        }
    }
    Ok(u32::from_le_bytes(word))
}

/// What [`scan`] does with each cached chunk.
enum Scan<'a> {
    /// Fold the bytes into a CRC.
    Crc(&'a mut u32),
    /// Compare the bytes with this data (stops at the first difference).
    Cmp(&'a [u8]),
}

/// Scan cached windows in place, folding them into a CRC or comparing them
/// with the supplied bytes. CRC scans return `Cmp::EQUAL`.
fn scan<S: Storage>(
    dev: &mut Media<'_, S>,
    rc: &mut Cache<S::Cache>,
    hint: u32,
    block: u32,
    off: u32,
    len: u32,
    mut op: Scan<'_>,
) -> Result<Cmp> {
    let end = check_span::<S>(dev.block_count, block, off, len)?;
    let mut offset = off;
    // A forward scan can exhaust its hint before it reaches the end.
    let minimum_hint = u32::from(reverse_word_hint::<S>() == 0);
    let mut hint = hint.max(minimum_hint);
    while offset != end {
        let Some(window) = hit(rc, block, offset) else {
            dev.reads = dev.reads.wrapping_add(1);
            load(&mut *dev.inner, rc, refill_request(end - offset, hint), block, offset)?;
            continue;
        };
        let bytes = head(window, usize::try_from(end - offset).unwrap_or(usize::MAX));
        match &mut op {
            Scan::Crc(crc) => **crc = crc32(**crc, bytes),
            Scan::Cmp(data) => {
                // The validated disk span and the comparison slice share an origin.
                let start = (offset - off) as usize;
                let other = data.get(start..start + bytes.len()).ok_or(Error::Corrupt)?;
                // Fold the comparison into the window scan on bare metal and
                // return the byte difference directly.
                #[cfg(target_os = "none")]
                for (&left, &right) in bytes.iter().zip(other) {
                    let difference = i32::from(left) - i32::from(right);
                    if difference != 0 { return Ok(Cmp(difference)); }
                }
                #[cfg(not(target_os = "none"))]
                {
                    let order = bytes.cmp(other);
                    if !order.is_eq() { return Ok(Cmp(order as i32)); }
                }
            }
        }
        offset += bytes.len() as u32;
        hint = hint.saturating_sub(bytes.len() as u32).max(minimum_hint);
    }
    Ok(Cmp::EQUAL)
}

/// Fold a media span into `seed` and return the checksum after a full read.
#[inline(always)]
pub(crate) fn crc<S: Storage>(
    dev: &mut Media<'_, S>,
    rc: &mut Cache<S::Cache>,
    hint: u32,
    block: u32,
    off: u32,
    len: u32,
    mut seed: u32,
) -> Result<u32> {
    scan(dev, rc, hint, block, off, len, Scan::Crc(&mut seed))?;
    Ok(seed)
}

/// Compare disk bytes with `data` (disk <=> data).
#[inline(always)]
pub(crate) fn cmp<S: Storage>(
    dev: &mut Media<'_, S>,
    rc: &mut Cache<S::Cache>,
    hint: u32,
    block: u32,
    off: u32,
    data: &[u8],
) -> Result<Cmp> {
    scan(dev, rc, hint, block, off, data.len() as u32, Scan::Cmp(data))
}

/// Device, mounted block limit and count of explicit program/erase failures.
/// A zero limit allows reading the initial superblock to discover the geometry.
/// Recovery can encounter the same bad block more than once.
#[repr(C)]
pub(crate) struct Media<'s, S> {
    pub inner: Held<'s, S>,
    pub reports: u32,
    /// LOCAL: reads of the storage so far, wrapping: how long a step of the search was.
    pub reads: u32,
    pub block_count: u32,
}

/// The storage either borrowed (the upstream API) or owned (the slot API, `volume.rs`: the volume and its device live
/// in one value, so a backend can hold both without a self-reference). Local change, see PROVENANCE.md.
pub(crate) enum Held<'s, S> {
    Borrowed(&'s mut S),
    Owned(S),
}

impl<S> core::ops::Deref for Held<'_, S> {
    type Target = S;
    #[inline(always)]
    fn deref(&self) -> &S {
        match self {
            Held::Borrowed(s) => s,
            Held::Owned(s) => s,
        }
    }
}

impl<S> core::ops::DerefMut for Held<'_, S> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut S {
        match self {
            Held::Borrowed(s) => s,
            Held::Owned(s) => s,
        }
    }
}

impl<'s, S> Held<'s, S> {
    /// The borrowed storage back (upstream `unmount`); an owned one is never in a borrowed-API volume.
    pub fn into_borrowed(self) -> &'s mut S {
        match self {
            Held::Borrowed(s) => s,
            Held::Owned(_) => unreachable!("an owned volume is unmounted through `Volume::unmount`"),
        }
    }
}

impl<'s, S: Storage> Media<'s, S> {
    pub fn new(inner: &'s mut S) -> Self {
        let block_count = inner.block_count();
        Self { inner: Held::Borrowed(inner), reports: 0, reads: 0, block_count }
    }

    pub fn owned(inner: S) -> Self {
        let block_count = inner.block_count();
        Self { inner: Held::Owned(inner), reports: 0, reads: 0, block_count }
    }

    #[inline]
    fn report(&mut self, result: Result<()>) -> Result<()> {
        if result == Err(Error::Corrupt) && self.reports != u32::MAX {
            self.reports += 1;
        }
        result
    }

    #[inline]
    pub fn erase(&mut self, block: u32) -> Result<()> {
        let result = self.inner.erase(block);
        self.report(result)
    }
}

#[inline(always)]
pub(crate) fn flush<S: Storage, B: Buffer>(
    dev: &mut Media<'_, S>,
    pc: &mut Cache<B>,
    verify: Option<&mut Cache<S::Cache>>,
) -> Result<()> {
    if use_small_program_window::<S>() {
        flush_window(dev, &mut pc.program_view(), verify)
    } else {
        flush_window(dev, pc, verify)
    }
}

fn flush_window<S: Storage>(
    dev: &mut Media<'_, S>,
    pc: &mut impl ProgramWindow,
    verify: Option<&mut Cache<S::Cache>>,
) -> Result<()> {
    let (pos, buf) = pc.parts();
    if pos.size != 0 {
        let len = align_up(pos.size, S::PROG_SIZE) as usize;
        let data = buf.get_mut(..len).ok_or(Error::Corrupt)?;
        data.get_mut(pos.size as usize..).ok_or(Error::Corrupt)?.fill(0xff);
        let result = dev.inner.prog(pos.block, pos.off, data);
        dev.report(result)?;
        if let Some(rc) = verify {
            rc.drop();
            if !cmp(dev, rc, data.len() as u32, pos.block, pos.off, data)?.is_eq() {
                return Err(Error::Corrupt);
            }
        }
        pos.size = 0;
    }
    Ok(())
}

#[inline(always)]
pub(crate) fn prog<S: Storage, B: Buffer>(
    dev: &mut Media<'_, S>,
    pc: &mut Cache<B>,
    verify: Option<&mut Cache<S::Cache>>,
    block: u32,
    off: u32,
    data: &[u8],
) -> Result<()> {
    if use_small_program_window::<S>() {
        prog_window(dev, &mut pc.program_view(), verify, block, off, data)
    } else {
        prog_window(dev, pc, verify, block, off, data)
    }
}

pub(crate) fn prog_window<S: Storage>(
    dev: &mut Media<'_, S>,
    pc: &mut impl ProgramWindow,
    mut verify: Option<&mut Cache<S::Cache>>,
    block: u32,
    mut off: u32,
    mut data: &[u8],
) -> Result<()> {
    let cs = pc.capacity();
    while !data.is_empty() {
        let (pos, buf) = pc.parts();
        if pos.size == 0 || block != pos.block || off.wrapping_sub(pos.off) >= cs {
            pos.block = block;
            pos.off = align_down(off, S::PROG_SIZE);
            pos.size = 0;
        }
        let cursor = (off - pos.off) as usize;
        let (before, after) = buf.split_at_mut_checked(cursor).ok_or(Error::Corrupt)?;
        if cursor > pos.size as usize {
            // A padded metadata commit can skip bytes inside the current window.
            tail_mut(before, pos.size as usize).fill(0xff);
        }
        let n = copy(after, data);
        data = tail(data, n);
        off += n as u32;
        pos.size = pos.size.max((cursor + n) as u32);
        // A resumed CTZ append can start between cache boundaries.
        // Drain the last program window before the writer changes blocks.
        if pos.size == cs || off == S::BLOCK_SIZE {
            flush_window(dev, pc, verify.as_deref_mut())?;
        }
    }
    Ok(())
}

pub(crate) fn sync<S: Storage, B: Buffer>(
    dev: &mut Media<'_, S>,
    pc: &mut Cache<B>,
    rc: &mut Cache<S::Cache>,
) -> Result<()> {
    rc.drop();
    flush(dev, pc, None)?;
    dev.inner.sync()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ram::RamStorage;

    #[test]
    fn reused_program_window_pads_only_the_submitted_units() {
        let mut image = [0xff; 256];
        image[..32].fill(0x3c);
        let mut flash = RamStorage::<128>::from_image(&mut image);
        let mut dev = Media::new(&mut flash);
        let mut pc = Cache::<[u8; 64]>::new();
        let mut rc = Cache::new();
        // Reuse a buffer containing unrelated data, including at physical block zero.
        pc.buf.fill(0x11);
        prog(&mut dev, &mut pc, None, 0, 35, &[1, 2, 3]).unwrap();
        prog(&mut dev, &mut pc, None, 0, 43, &[4, 5]).unwrap();
        prog(&mut dev, &mut pc, None, 0, 36, &[6]).unwrap();
        assert_eq!((pc.off, pc.size), (32, 13));
        // Reject the first submission and append into what used to be round-up padding.
        dev.inner.image_mut()[43] = 0;
        assert_eq!(flush(&mut dev, &mut pc, Some(&mut rc)), Err(Error::Corrupt));
        assert_eq!(pc.size, 13);
        dev.inner.image_mut()[43] = 0xff;
        prog(&mut dev, &mut pc, None, 0, 46, &[7]).unwrap();
        flush(&mut dev, &mut pc, Some(&mut rc)).unwrap();
        assert_eq!(&dev.inner.image()[..32], &[0x3c; 32]);
        assert_eq!(&dev.inner.image()[32..48], &[255, 255, 255, 1, 6, 3, 255, 255, 255, 255, 255, 4, 5, 255, 7, 255]);
        assert_eq!(pc.size, 0);
        prog(&mut dev, &mut pc, None, 1, 17, &[8]).unwrap();
        flush(&mut dev, &mut pc, Some(&mut rc)).unwrap();
        let second = &dev.inner.image()[128..];
        assert_eq!(second[17], 8);
        assert!(second.iter().enumerate().all(|(i, &b)| i == 17 || b == 0xff));
    }

    #[test]
    fn block_ranges_and_read_hints_are_bounded_before_alignment() {
        type Flash<'a> = RamStorage<'a, 128>;
        assert_eq!(check::<Flash>(1, 0, 128, 0), Ok(()));
        assert_eq!(check::<Flash>(1, 0, 1, usize::MAX), Err(Error::Corrupt));
        assert_eq!(check::<Flash>(1, 0, u32::MAX, 1), Err(Error::Corrupt));
        assert_eq!(check::<Flash>(0, u32::MAX - 1, 0, 1), Ok(()));
        assert_eq!(check::<Flash>(u32::MAX, u32::MAX - 1, 0, 1), Ok(()));
        assert_eq!(check::<Flash>(u32::MAX, u32::MAX, 0, 1), Err(Error::Corrupt));
        // A non-power-of-two alignment whose largest multiple fits exactly.
        assert_eq!(align_up(u32::MAX, 3), u32::MAX);

        let mut image = [0x37; 128];
        let mut flash = Flash::from_image(&mut image);
        let mut cache = Cache::new();
        let mut out = [0; 1];
        read(&mut Media::new(&mut flash), None, &mut cache, u32::MAX, 0, 127, &mut out).unwrap();
        assert_eq!(out, [0x37]);
        assert_eq!(cache.size, 16);
        assert_eq!(flash.stats.reads, 1);
    }

    #[test]
    fn grouped_alignment_matches_rounding_across_the_word() {
        for unit in [1, 3, 8, 12, 24, 48, 64, 99, 257, 1 << 31, (1 << 31) + 1, u32::MAX] {
            let verify = |value: u32| {
                assert_eq!(align_down(value, unit), value / unit * unit);
                assert_eq!(is_aligned(value, unit), value.is_multiple_of(unit));
                let rounded = u64::from(value).div_ceil(u64::from(unit)) * u64::from(unit);
                if let Ok(expected) = u32::try_from(rounded) {
                    assert_eq!(align_up(value, unit), expected);
                }
            };
            for value in [0, 1, unit - 1, unit, unit.saturating_add(1), u32::MAX - 1, u32::MAX] {
                verify(value);
            }
            let mut value = unit;
            for _ in 0..512 {
                value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                verify(value);
            }
        }
    }

    #[test]
    fn read_windows_cover_the_hint_within_cache_and_block_bounds() {
        fn check<const C: usize, const READ: u32>() {
            type Flash<'a, const C: usize, const READ: u32> = RamStorage<'a, 384, READ, READ, C, 8>;
            let mut image = [0x37; 384];
            let mut flash = Flash::<C, READ>::from_image(&mut image);
            let mut cache = Cache::new();
            for off in 0..384 {
                for hint in [0, 1, 4, 8, 9, 16, 26, 48, 384, u32::MAX] {
                    load(&mut flash, &mut cache, hint, 0, off).unwrap();
                    let start = off / READ * READ;
                    let end = (u64::from(off) + u64::from(hint.max(1))).min(384)
                        .next_multiple_of(u64::from(READ));
                    let size = (end as u32 - start).min(read_capacity::<Flash<C, READ>>());
                    assert_eq!((cache.off, cache.size), (start, size));
                }
            }
        }
        check::<8, 8>();
        check::<48, 8>();
        check::<96, 8>();
        check::<48, 12>();
        check::<48, 24>();
    }

    #[test]
    fn embedded_refills_stay_inside_the_required_read_units() {
        fn check<const C: usize, const READ: u32>() {
            type Flash<'a, const C: usize, const READ: u32> = RamStorage<'a, 384, READ, READ, C, 8>;
            let capacity = read_capacity::<Flash<C, READ>>();
            for off in 0..384 {
                let start = align_down(off, READ);
                for end in off + 1..=384 {
                    let length = required_read_len::<Flash<C, READ>>(off - start, end - off);
                    let available = align_up(end, READ) - start;
                    assert_eq!(length, available.min(capacity));
                    assert!(start + length <= 384);
                }
            }
        }
        check::<8, 8>();
        check::<48, 8>();
        check::<96, 8>();
        check::<48, 12>();
        check::<48, 24>();
    }

    #[test]
    fn reverse_tag_reads_prefetch_earlier_units_and_handle_crossings() {
        type Flash<'a> = RamStorage<'a, 4096, 16, 16, 64>;
        let mut image = [0; 4096];
        for (i, byte) in image.iter_mut().enumerate() { *byte = i as u8; }
        let mut flash = Flash::from_image(&mut image);
        let mut dev = Media::new(&mut flash);
        let mut cache = Cache::new();
        let hint = reverse_word_hint::<Flash>();
        assert_eq!(read_word(&mut dev, &mut cache, hint, 0, 40), Ok(u32::from_le_bytes([40, 41, 42, 43])));
        assert_eq!((cache.off, cache.size), (16, 32));
        assert_eq!(read_word(&mut dev, &mut cache, hint, 0, 28), Ok(u32::from_le_bytes([28, 29, 30, 31])));
        assert_eq!(dev.inner.stats.reads, 1);

        cache.drop();
        assert_eq!(read_word(&mut dev, &mut cache, hint, 0, 31), Ok(u32::from_le_bytes([31, 32, 33, 34])));
        assert_eq!(read_word(&mut dev, &mut cache, hint, 0, 4093), Err(Error::Corrupt));
        assert_eq!(dev.inner.stats.reads, 3);

        cache.drop();
        let sum = crc(&mut dev, &mut cache, 1, 0, 0, 48, u32::MAX).unwrap();
        assert_eq!(sum, crc32(u32::MAX, &dev.inner.image()[..48]));
        assert_eq!((cache.off, cache.size), (32, 16));
    }

    #[test]
    fn narrow_program_overlay_inside_first_read_unit() {
        let mut image = [0x11; 128];
        let mut flash = RamStorage::<128,16,4,32,8>::from_image(&mut image);
        let mut pending = Cache::<[u8;32]>::new();
        pending.block = 0;
        pending.off = 4;
        pending.size = 4;
        pending.buf[..4].fill(0x22);
        let mut bytes = [0;16];
        read(&mut Media::new(&mut flash),Some(&pending),&mut Cache::new(),16,0,0,&mut bytes).unwrap();
        assert_eq!(bytes, [0x11,0x11,0x11,0x11,0x22,0x22,0x22,0x22,0x11,0x11,0x11,0x11,0x11,0x11,0x11,0x11]);
        assert_eq!(flash.stats.reads, 1);
    }
}
