//! The part check before a write (review-719 M1): the kernel streams a part of the c6img bundle through `PartCheck`
//! before anything erases the C6, and only a passed check yields the `Verified` that `Job::Write` takes. Hash-free:
//! the c6img header carries a CRC-32 per part for exactly this (its SHA-256s are the bench's check).
use super::{in_flash, RomError, SECTOR};

/// CRC-32 as zlib and `esp_rom_crc32_le(0, ..)`: reflected 0xEDB88320, inverted on entry and exit, so it chains
/// (`crc32(crc32(0, a), b) == crc32(0, a ++ b)`). The same function as boot-core's `crc::crc32_le`, which a boot-core
/// test pins this to (kcore cannot depend on boot-core).
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
        }
    }
    !c
}

/// A part to write, as the c6img header describes it (`c6img::Part`: flash offset, length, CRC-32, MD5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub offset: u32,
    pub len: u32,
    pub crc32: u32,
    pub md5: [u8; 16],
}

/// Proof that a part's bytes matched its CRC-32 and that it is writable (sector-aligned, whole words, inside the 8 MB).
/// The field is private to this module: only `PartCheck::finish` makes one.
#[derive(Debug, PartialEq, Eq)]
pub struct Verified(Part);

impl Verified {
    pub fn part(&self) -> Part {
        self.0
    }
}

/// The streaming check: feed the part's bytes in order, in chunks of any size, then `finish`.
#[derive(Debug, Clone)]
pub struct PartCheck {
    part: Part,
    crc: u32,
    seen: u64,
}

impl PartCheck {
    pub fn new(part: Part) -> PartCheck {
        PartCheck { part, crc: 0, seen: 0 }
    }

    pub fn update(&mut self, chunk: &[u8]) {
        self.crc = crc32(self.crc, chunk);
        self.seen += chunk.len() as u64;
    }

    pub fn finish(self) -> Result<Verified, RomError> {
        let p = self.part;
        if !p.offset.is_multiple_of(SECTOR) || !p.len.is_multiple_of(4) || !in_flash(p.offset, p.len) {
            return Err(RomError::BadArg);
        }
        if self.seen != u64::from(p.len) {
            return Err(RomError::PartLength);
        }
        if self.crc != p.crc32 {
            return Err(RomError::PartCrc);
        }
        Ok(Verified(p))
    }
}

/// A part written in one pass from a source that cannot be read twice (#734: a C6 image streamed from SD or a USB
/// upload into the C6 slot the selector does not name). Only its geometry is known before FLASH_BEGIN erases the
/// range: the bytes are CRC-checked as they are sent (the last block is withheld on a mismatch) and the ROM's MD5 of
/// the range is checked against the part's afterwards. That is safe only where an erased or half-written range is
/// never booted: the caller's rule (the manager streams only into a C6 slot the selector does not name, and the
/// selector moves there only after the ROM's MD5 matched the paired P4 slot's manifest). `new` is the only maker.
#[derive(Debug, PartialEq, Eq)]
pub struct Streamed(Part, Option<[u32; 2]>);

impl Streamed {
    pub fn new(p: Part) -> Result<Streamed, RomError> {
        if !p.offset.is_multiple_of(SECTOR) || p.len == 0 || !p.len.is_multiple_of(4) || !in_flash(p.offset, p.len) {
            return Err(RomError::BadArg);
        }
        Ok(Streamed(p, None))
    }

    /// The same part written header last (#938, review-938 M1): its first sector erased first, the rest of the part
    /// streamed, the first sector last (`stage_writes`' order for a kernel slot), then the ROM's MD5 of the whole part
    /// against `p.md5`. `head` and `rest` are the CRC-32 of the first `min(len, SECTOR)` bytes and of the rest, from a
    /// read of the source before (the caller's): each phase's last block is withheld on a mismatch. A cut or a failure
    /// before the last phase leaves a range whose first sector is erased, which no stage boots.
    pub fn head_last(p: Part, head: u32, rest: u32) -> Result<Streamed, RomError> {
        Streamed::new(p).map(|s| Streamed(s.0, Some([head, rest])))
    }

    pub fn part(&self) -> Part {
        self.0
    }

    pub(super) fn crcs(&self) -> Option<[u32; 2]> {
        self.1
    }
}

/// The order a stage (the one copy at C6 flash 0) is rewritten in (#734), as `(offset, len, blank)` writes, each its own
/// `Job::Write` with its ROM MD5 checked: sector 0 erased first (`blank`: written as 0xFF, so the ROM boots no stage from
/// here on), the rest of the image, sector 0 with its header last. A cut anywhere leaves a stage whose header the ROM
/// refuses (blank, or the old header over a new body that fails its checksum) until the last write, which completes it;
/// the P4 then rewrites it through the ROM loader. `len` is the stage's, a multiple of 4 inside its 32 KiB.
pub fn stage_writes(len: u32) -> [(u32, u32, bool); 3] {
    let head = len.min(SECTOR);
    [(0, SECTOR, true), (SECTOR, len.saturating_sub(SECTOR), false), (0, head, false)]
}
