//! Metadata tags: `[valid:1][type:11][id:10][size:10]`, stored big-endian and
//! XOR-chained with the previous tag on disk.

use core::num::NonZeroU32;

pub(crate) const NULL: u32 = u32::MAX;
pub(crate) const INLINE: u32 = u32::MAX - 1;

// Tag types (11 bits).
pub(crate) const REG: u32 = 0x001;
pub(crate) const DIR: u32 = 0x002;
pub(crate) const SPLICE: u32 = 0x400;
pub(crate) const NAME: u32 = 0x000;
pub(crate) const STRUCT: u32 = 0x200;
pub(crate) const USERATTR: u32 = 0x300;
pub(crate) const TAIL: u32 = 0x600;
pub(crate) const CREATE: u32 = 0x401;
pub(crate) const DELETE: u32 = 0x4ff;
pub(crate) const SUPERBLOCK: u32 = 0x0ff;
pub(crate) const DIRSTRUCT: u32 = 0x200;
pub(crate) const CTZSTRUCT: u32 = 0x202;
pub(crate) const INLINESTRUCT: u32 = 0x201;
pub(crate) const SOFTTAIL: u32 = 0x600;
pub(crate) const MOVESTATE: u32 = 0x7ff;
pub(crate) const CCRC: u32 = 0x500;
pub(crate) const FCRC: u32 = 0x5ff;
// In-memory only sources.
pub(crate) const NOOP: u32 = 0x000;
pub(crate) const FROM_MOVE: u32 = 0x101;
pub(crate) const FROM_USERATTRS: u32 = 0x102;

/// 32-bit metadata log tag: `[valid:1][type:11][id:10][size:10]`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub(crate) struct Tag(pub u32);

impl Tag {
    pub const ZERO: Self = Self(0);
    pub const ALL_ONES: Self = Self(u32::MAX);
    /// An absent conditional attribute. Its deleted length excludes it from
    /// live ranges and its zero type suppresses it when appending raw changes.
    pub const NOOP: Self = Self::new(NOOP, 0, 0x3ff);
    /// A no-op whose reserved ID sorts after every stored entry.
    pub const NO_MOVE_DELETE: Self = Self::new(NOOP, 0x3ff, 0x3ff);
    /// Root sentinel returned for path lookups that resolve to `/`.
    pub const ROOT_DIR: Self = Self::new(DIR, 0x3ff, 0);

    pub const ID_MASK: u32 = Self::new(0, 0x3ff, 0).0;
    pub const TYPE_ID_MASK: u32 = Self::new(0x7ff, 0x3ff, 0).0;

    /// Build a tag. `id` and `size` may be "negative" (two's complement) which is
    /// how littlefs encodes deltas, so this deliberately wraps.
    #[inline(always)]
    pub const fn new(ty: u32, id: u32, size: u32) -> Self {
        Self((ty << 20) | (id << 10) | size)
    }

    #[inline(always)]
    pub const fn raw(self) -> u32 {
        self.0
    }

    #[inline(always)]
    pub const fn decode(word_le: u32, prev: Self) -> Self {
        Self(word_le.swap_bytes() ^ prev.0)
    }

    #[inline(always)]
    pub const fn encode(self, prev: Self) -> [u8; 4] {
        (self.0 ^ prev.0).to_be_bytes()
    }

    #[inline(always)]
    pub const fn is_valid(self) -> bool {
        self.0 & 0x8000_0000 == 0
    }

    #[inline(always)]
    pub const fn is_delete(self) -> bool {
        self.0 & 0x3ff == 0x3ff
    }

    #[inline(always)]
    pub const fn type1(self) -> u32 {
        (self.0 & 0x7000_0000) >> 20
    }

    #[inline(always)]
    pub const fn type2(self) -> u32 {
        (self.0 & 0x7800_0000) >> 20
    }

    #[inline(always)]
    pub const fn type3(self) -> u32 {
        (self.0 & 0x7ff0_0000) >> 20
    }

    #[inline(always)]
    pub const fn chunk(self) -> u32 {
        (self.0 & 0x0ff0_0000) >> 20
    }

    #[inline(always)]
    pub const fn splice(self) -> i32 {
        self.chunk() as u8 as i8 as i32
    }

    #[inline(always)]
    pub const fn id(self) -> u32 {
        (self.0 & 0x000f_fc00) >> 10
    }

    #[inline(always)]
    pub const fn size(self) -> u32 {
        self.0 & 0x3ff
    }

    #[inline(always)]
    pub const fn with_id_delta(self, d: i32) -> Self {
        Self(self.0.wrapping_add((d as u32).wrapping_shl(10)))
    }

    #[inline(always)]
    pub const fn with_valid_cleared(self) -> Self {
        Self(self.0 & 0x7fff_ffff)
    }

    #[inline(always)]
    pub const fn with_invalid_set(self) -> Self {
        Self(self.0 | 0x8000_0000)
    }

    /// Size on disk including the tag itself; deleted tags carry no payload.
    #[inline(never)]
    pub const fn disk_size(self) -> u32 {
        4 + Self(self.0.wrapping_add(self.is_delete() as u32)).size()
    }
}

/// Nonzero [`Tag`] encoded with a niche so `Result<Option<NonZeroTag>, Error>`
/// returns in two registers on 32-bit targets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(transparent)]
pub(crate) struct NonZeroTag(NonZeroU32);

impl NonZeroTag {
    #[inline(always)]
    pub const fn new(tag: Tag) -> Option<Self> {
        match NonZeroU32::new(tag.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline(always)]
    pub const fn get(self) -> Tag {
        Tag(self.0.get())
    }
}

/// Two pairs refer to the same metadata pair if any block is shared.
#[inline(never)]
pub(crate) fn pair_eq(a: &[u32; 2], b: &[u32; 2]) -> bool {
    a[0] == b[0] || a[1] == b[1] || a[0] == b[1] || a[1] == b[0]
}
#[inline(always)]
pub(crate) const fn pair_same(a: [u32; 2], b: [u32; 2]) -> bool {
    ((a[0] ^ b[0]) | (a[1] ^ b[1])) == 0
}
#[inline]
pub(crate) fn pair_sync(a: [u32; 2], b: [u32; 2]) -> bool {
    pair_same(a, b) || pair_same(a, [b[1], b[0]])
}
#[inline]
pub(crate) fn pair_null(p: [u32; 2]) -> bool {
    if cfg!(armv6m) {
        p[0] == NULL || p[1] == NULL
    } else {
        // `NULL` is the largest block number.
        p[0].max(p[1]) == NULL
    }
}

pub(crate) fn le32(b: &[u8], i: usize) -> u32 {
    match b.get(i..i + 4) {
        Some(&[a, b, c, d]) => u32::from_le_bytes([a, b, c, d]),
        _ => 0,
    }
}

pub(crate) fn le_pair(p: [u32; 2]) -> [u8; 8] {
    let mut b = [0; 8];
    b[..4].copy_from_slice(&p[0].to_le_bytes());
    b[4..].copy_from_slice(&p[1].to_le_bytes());
    b
}

#[inline(always)]
pub(crate) fn pair_from(b: &[u8]) -> [u32; 2] {
    match b.first_chunk::<8>() {
        Some(&[a, b, c, d, e, f, g, h]) => {
            [u32::from_le_bytes([a, b, c, d]), u32::from_le_bytes([e, f, g, h])]
        }
        None => [0; 2],
    }
}

/// Global state: pending move and orphan count, XOR-distributed over pairs.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct GState {
    pub tag: Tag,
    pub pair: [u32; 2],
}

impl GState {
    pub const ZERO: GState = GState { tag: Tag::ZERO, pair: [0, 0] };
    #[inline]
    pub fn xor(&mut self, o: &GState) {
        self.tag = Tag(self.tag.0 ^ o.tag.0);
        self.pair[0] ^= o.pair[0];
        self.pair[1] ^= o.pair[1];
    }
    #[inline]
    pub fn is_zero(&self) -> bool {
        self.tag.0 | self.pair[0] | self.pair[1] == 0
    }
    #[inline]
    pub fn has_orphans(&self) -> bool {
        self.tag.size() != 0
    }
    #[inline]
    pub fn orphans(&self) -> u32 {
        self.tag.size() & 0x1ff
    }
    #[inline]
    pub fn has_move(&self) -> bool {
        self.tag.type1() != 0
    }
    #[inline]
    pub fn needs_superblock(&self) -> bool {
        self.tag.size() >> 9 != 0
    }
    pub fn set_superblock(&mut self, needs: bool) {
        self.tag = Tag((self.tag.0 & !0x200) | (u32::from(needs) << 9));
    }
    /// The move shares its tag with the orphan count and superblock flag.
    const MOVE_FIELDS: u32 = Tag::new(0x7ff, 0x3ff, 0).0;

    pub fn set_move(&mut self, id: u32, pair: [u32; 2]) {
        self.tag = Tag((self.tag.0 & !Self::MOVE_FIELDS) | Tag::new(DELETE, id, 0).0);
        self.pair = pair;
    }

    pub fn clear_move(&mut self) {
        self.tag = Tag(self.tag.0 & !Self::MOVE_FIELDS);
        self.pair = [0; 2];
    }
    #[inline]
    pub fn has_move_here(&self, pair: [u32; 2]) -> bool {
        self.tag.type1() != 0 && pair_eq(&self.pair, &pair)
    }
    pub fn to_le(self) -> [u8; 12] {
        let mut o = [0; 12];
        o[..4].copy_from_slice(&self.tag.0.to_le_bytes());
        o[4..].copy_from_slice(&le_pair(self.pair));
        o
    }
    pub fn from_le(b: &[u8]) -> Self {
        // Only the sync bit, move type and id are stored. The low ten
        // bits are padding on disk and hold local bookkeeping in memory.
        GState { tag: Tag(le32(b, 0) & !0x3ff), pair: [le32(b, 4), le32(b, 8)] }
    }
}

/// CRC-32 with the reflected littlefs polynomial. The four-bit remainder
/// is linear in the low and high pairs of index bits.
#[inline(always)]
const fn nibble_remainder(index: usize) -> u32 {
    const LOW: [u32; 4] = [0, 0x1db71064, 0x3b6e20c8, 0x26d930ac];
    LOW[index & 3] ^ (LOW[(index >> 2) & 3] << 2)
}

#[cfg(any(target_os = "none", test))]
#[inline(always)]
fn fold_byte_nibbles(word: u32) -> u32 {
    const fn remainders() -> [u32; 16] {
        let mut values = [0; 16];
        let mut index = 0;
        while index < values.len() {
            values[index] = nibble_remainder(index);
            index += 1;
        }
        values
    }

    const TABLE: [u32; 16] = remainders();
    let half = (word >> 4) ^ TABLE[(word & 15) as usize];
    (half >> 4) ^ TABLE[(half & 15) as usize]
}

pub(crate) fn crc32(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_os = "none")]
    use fold_byte_nibbles as fold_byte;

    #[cfg(not(target_os = "none"))]
    #[inline(always)]
    fn fold_byte(word: u32) -> u32 {
        const fn table<const N: usize>(shift: u32) -> [u32; N] {
            let mut words = [0; N];
            let mut i = 0;
            while i < N {
                let byte = (i as u32) << shift;
                let half = (byte >> 4) ^ nibble_remainder(byte as usize);
                words[i] = (half >> 4) ^ nibble_remainder(half as usize);
                i += 1;
            }
            words
        }
        // The six upper input bits have remainders 0x076dc419 << 0..5.
        // Both groups of three can therefore index the same eight words.
        const LOW: [u32; 4] = table(0);
        const THREE: [u32; 8] = table(2);
        let x = word as usize;
        (word >> 8) ^ LOW[x & 3] ^ THREE[(x >> 2) & 7] ^ (THREE[(x >> 5) & 7] << 3)
    }

    data.iter().fold(crc, |crc, &byte| fold_byte(crc ^ u32::from(byte)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_reflected_polynomial() {
        assert_eq!(!crc32(u32::MAX, b"123456789"), 0xcbf43926);
        for initial in [0, u32::MAX, 0x89abcdef] {
            for byte in 0..=u8::MAX {
                let mut crc = initial ^ u32::from(byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb88320 };
                }
                assert_eq!(crc32(initial, &[byte]), crc);
                assert_eq!(fold_byte_nibbles(initial ^ u32::from(byte)), crc);
            }
        }
    }
}
