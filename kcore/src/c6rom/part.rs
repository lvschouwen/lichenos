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
    /// against `p.md5`. Only a part `PreRead` read and matched can be streamed so; each phase's last block is withheld
    /// when its bytes differ from that read's. A cut or a failure before the last phase leaves the first sector erased,
    /// which no stage boots. A failure inside the last phase can leave the first sector's earlier blocks (its header)
    /// written: the install record then sends the next boot to the ROM check before any release, and the C6's stage
    /// checks the image's SHA-256.
    pub fn head_last(p: Part, read: Checked) -> Result<Streamed, RomError> {
        if read.part != p {
            return Err(RomError::BadArg);
        }
        Streamed::new(p).map(|s| Streamed(s.0, Some(read.crcs)))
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

/// A part read whole from its source and matched against its description; only `PreRead::finish` makes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    part: Part,
    /// CRC-32 of the first `min(len, SECTOR)` bytes and of the rest: the header-last stream's two phases.
    crcs: [u32; 2],
}

/// The read of a part before anything is erased for it (#938, review-938 HIGH-1 a and M1): feed its bytes in order, in
/// chunks of any size, then `finish` with the MD5 the caller took of the same bytes (kcore has no MD5).
#[derive(Debug, Clone)]
pub struct PreRead {
    check: PartCheck,
    crcs: [u32; 2],
    pos: u32,
}

impl PreRead {
    pub fn new(part: Part) -> PreRead {
        PreRead { check: PartCheck::new(part), crcs: [0; 2], pos: 0 }
    }

    /// The bytes fed so far.
    pub fn pos(&self) -> u32 {
        self.pos
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.check.update(bytes);
        let head = (SECTOR.saturating_sub(self.pos) as usize).min(bytes.len());
        self.crcs[0] = crc32(self.crcs[0], &bytes[..head]);
        self.crcs[1] = crc32(self.crcs[1], &bytes[head..]);
        self.pos = self.pos.saturating_add(bytes.len() as u32);
    }

    /// Length, geometry, CRC-32 (`PartCheck`) and MD5: the MD5 too, as a body made to match a CRC must not pass.
    pub fn finish(self, md5: [u8; 16]) -> Result<Checked, RomError> {
        let part = self.check.finish()?.part();
        if md5 != part.md5 {
            return Err(RomError::Md5Mismatch);
        }
        Ok(Checked { part, crcs: self.crcs })
    }
}
