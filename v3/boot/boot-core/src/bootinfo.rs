//! BootInfo v2: what the stage hands the kernel in a1 (#615 boot contract). Entry contract, both routes: a0 = hart id;
//! a1 = `ADDR_ESP32P4` exactly when the stage booted the kernel. Under load-ram the ROM leaves junk in a1 (0x14), so
//! the kernel accepts a BootInfo only at that exact address with the magic, the same major version, a size of at least
//! `SIZE` and a good CRC; it copies the block into its .bss before using it. No BootInfo = the load-ram dev path: no
//! trial, no watchdog handover.
//!
//! Layout (little-endian), 128 bytes:
//!
//! | off | size | field |
//! |---|---|---|
//! | 0 | 4 | magic `LBI1` |
//! | 4 | 2 | major (2) |
//! | 6 | 2 | size (128; a later minor may grow it, the CRC still covers the first 128) |
//! | 8 | 4 | crc32 (`crc32_le(u32::MAX, ..)`) over bytes 0..128 with this field 0 |
//! | 12 | 4 | stage build id |
//! | 16 | 1 | slot (0 = kernel_a, 1 = kernel_b) |
//! | 17 | 1 | flags (`FLAG_*`) |
//! | 18 | 1 | attempts used by this trial before this boot |
//! | 19 | 1 | skipped slot (0xFF none) |
//! | 20 | 1 | skip reason (`bootstate::Reason`) |
//! | 21 | 3 | reserved, 0 |
//! | 24 | 4 | partition offset |
//! | 28 | 4 | partition size |
//! | 32 | 4 | image length |
//! | 36 | 4 | entry |
//! | 40 | 32 | image sha256 |
//! | 72 | 8 | raw reset reason, core 0 and core 1 (u32 each) |
//! | 80 | 4 | bootstate seq (0 without a record) |
//! | 84 | 4 | L2 cache size register |
//! | 88 | 4 | layout id (0 = the flash table is not `layout::LAYOUT_ID`'s: do not write bootstate) |
//! | 92 | 4 | reserved, 0 |
//! | 96 | 8 | mtime at the jump |
//! | 104 | 8 | the skipped slot's claimed sha256[0..8] (zero without a skip or a claim; #665: BAD binds it) |
//! | 112 | 16 | reserved, 0 |
use crate::crc::crc32_le;

pub const MAGIC: u32 = 0x3149_424C; // "LBI1" little-endian
pub const MAJOR: u16 = 2;
pub const SIZE: usize = 128;
/// Where the ESP32-P4 stage puts it (handoff page 0x4FF00000 + 0xC00, #740) and the only a1 the kernel accepts.
pub const ADDR_ESP32P4: u32 = 0x4FF0_0C00;
/// Where a pre-#740 kernel (linked at 0x4FF10000) takes it, the only a1 it accepts: the stage still hands it
/// there (handoff.rs `Layout::legacy`), so a rollback to such a kernel keeps its trial and watchdog handover.
pub const ADDR_ESP32P4_LEGACY: u32 = 0x4FF0_FC00;
pub const SKIPPED_NONE: u8 = 0xFF;

/// The slot runs a trial: the kernel burns one attempt bit right after validating BootInfo.
pub const FLAG_TRIAL: u8 = 1 << 0;
/// The preferred slot was not the one booted.
pub const FLAG_FALLBACK: u8 = 1 << 1;
/// Nothing normal verified: boot without apps.
pub const FLAG_SAFE: u8 = 1 << 2;
/// The slot's sha does not match bootstate (or there is none): bootable, no trial.
pub const FLAG_UNKNOWN: u8 = 1 << 3;
/// The crash count changed this boot (#681 `crashloop`): SAFE, or the other slot. The console has the count.
pub const FLAG_CRASH: u8 = 1 << 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BootInfo {
    pub stage_build: u32,
    pub slot: u8,
    pub flags: u8,
    pub attempts: u8,
    pub skipped_slot: u8,
    pub skip_reason: u8,
    pub partition_offset: u32,
    pub partition_size: u32,
    pub image_len: u32,
    pub entry: u32,
    pub sha256: [u8; 32],
    pub reset_reason: [u32; 2],
    pub bootstate_seq: u32,
    pub l2_cache_reg: u32,
    pub layout_id: u32,
    pub mtime: u64,
    /// The claimed sha256[0..8] of `skipped_slot` (from its header walk), zero when nothing was skipped or the walk
    /// failed: the kernel's BAD record binds this, so the mark belongs to the image that failed.
    pub skipped_sha8: [u8; 8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootInfoError {
    Magic,
    Major(u16),
    /// Smaller than this version's `SIZE`.
    Size(u16),
    Crc,
}

fn put(b: &mut [u8], at: usize, v: &[u8]) {
    b[at..at + v.len()].copy_from_slice(v);
}

impl BootInfo {
    pub fn to_bytes(&self) -> [u8; SIZE] {
        let mut b = [0u8; SIZE];
        put(&mut b, 0, &MAGIC.to_le_bytes());
        put(&mut b, 4, &MAJOR.to_le_bytes());
        put(&mut b, 6, &(SIZE as u16).to_le_bytes());
        put(&mut b, 12, &self.stage_build.to_le_bytes());
        put(&mut b, 16, &[self.slot, self.flags, self.attempts, self.skipped_slot, self.skip_reason]);
        put(&mut b, 24, &self.partition_offset.to_le_bytes());
        put(&mut b, 28, &self.partition_size.to_le_bytes());
        put(&mut b, 32, &self.image_len.to_le_bytes());
        put(&mut b, 36, &self.entry.to_le_bytes());
        put(&mut b, 40, &self.sha256);
        put(&mut b, 72, &self.reset_reason[0].to_le_bytes());
        put(&mut b, 76, &self.reset_reason[1].to_le_bytes());
        put(&mut b, 80, &self.bootstate_seq.to_le_bytes());
        put(&mut b, 84, &self.l2_cache_reg.to_le_bytes());
        put(&mut b, 88, &self.layout_id.to_le_bytes());
        put(&mut b, 96, &self.mtime.to_le_bytes());
        put(&mut b, 104, &self.skipped_sha8);
        let crc = crc32_le(u32::MAX, &b);
        put(&mut b, 8, &crc.to_le_bytes());
        b
    }

    /// Check magic, major, size and CRC, then decode.
    pub fn from_bytes(b: &[u8; SIZE]) -> Result<BootInfo, BootInfoError> {
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let h = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        if w(0) != MAGIC {
            return Err(BootInfoError::Magic);
        }
        if h(4) != MAJOR {
            return Err(BootInfoError::Major(h(4)));
        }
        if (h(6) as usize) < SIZE {
            return Err(BootInfoError::Size(h(6)));
        }
        let mut z = *b;
        z[8..12].fill(0);
        if crc32_le(u32::MAX, &z) != w(8) {
            return Err(BootInfoError::Crc);
        }
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&b[40..72]);
        let mut skipped_sha8 = [0u8; 8];
        skipped_sha8.copy_from_slice(&b[104..112]);
        Ok(BootInfo {
            stage_build: w(12),
            slot: b[16],
            flags: b[17],
            attempts: b[18],
            skipped_slot: b[19],
            skip_reason: b[20],
            partition_offset: w(24),
            partition_size: w(28),
            image_len: w(32),
            entry: w(36),
            sha256,
            reset_reason: [w(72), w(76)],
            bootstate_seq: w(80),
            l2_cache_reg: w(84),
            layout_id: w(88),
            mtime: u64::from(w(96)) | u64::from(w(100)) << 32,
            skipped_sha8,
        })
    }
}

/// The kernel's gate: a1 must be exactly `expected`; only then are the `SIZE` bytes read (and copied, so the caller
/// owns them before the handoff page is reused).
///
/// # Safety
/// If `a1 == expected`, the `SIZE` bytes at `expected` must be readable RAM.
pub unsafe fn recognise(a1: usize, expected: u32) -> Option<Result<BootInfo, BootInfoError>> {
    if a1 != expected as usize {
        return None;
    }
    // SAFETY: per the caller, `expected` is readable RAM; it is 4-aligned by the stage's layout.
    let raw = unsafe { core::ptr::read_volatile(a1 as *const [u8; SIZE]) };
    Some(BootInfo::from_bytes(&raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sample() -> BootInfo {
        BootInfo {
            stage_build: 0xC9F5_4FEE,
            slot: 1,
            flags: FLAG_TRIAL | FLAG_FALLBACK,
            attempts: 2,
            skipped_slot: 0,
            skip_reason: 1,
            partition_offset: 0x21_0000,
            partition_size: 0x20_0000,
            image_len: 0x1_6900,
            entry: 0x4FF1_0000,
            sha256: [0xAB; 32],
            reset_reason: [3, 0x15],
            bootstate_seq: 9,
            l2_cache_reg: 0x400,
            layout_id: 1,
            mtime: 0x1_2345_6789,
            skipped_sha8: *b"SKIPSHA8",
        }
    }

    #[test]
    fn golden_and_roundtrip() {
        let b = sample().to_bytes();
        assert_eq!(&b[0..8], &[b'L', b'B', b'I', b'1', 2, 0, 128, 0]);
        assert_eq!(&b[16..24], &[1, 3, 2, 0, 1, 0, 0, 0]);
        assert_eq!(&b[24..28], &0x21_0000u32.to_le_bytes());
        assert_eq!(&b[96..104], &0x1_2345_6789u64.to_le_bytes());
        assert_eq!(&b[104..112], b"SKIPSHA8");
        assert!(b[112..].iter().all(|&x| x == 0) && b[92..96].iter().all(|&x| x == 0));
        assert_eq!(BootInfo::from_bytes(&b), Ok(sample()));
    }

    #[test]
    fn refusals() {
        let good = sample().to_bytes();
        let mut b = good;
        b[0] ^= 1;
        assert_eq!(BootInfo::from_bytes(&b), Err(BootInfoError::Magic));
        let mut b = good;
        b[4] = 1; // v1
        assert_eq!(BootInfo::from_bytes(&b), Err(BootInfoError::Major(1)));
        let mut b = good;
        b[6] = 64;
        assert_eq!(BootInfo::from_bytes(&b), Err(BootInfoError::Size(64)));
        for i in [12usize, 16, 40, 71, 100, 127] {
            let mut b = good;
            b[i] ^= 0x40;
            assert_eq!(BootInfo::from_bytes(&b), Err(BootInfoError::Crc), "byte {i}");
        }
        // a larger minor: accepted, the CRC covers the first 128 bytes
        let mut b = good;
        b[6] = 160;
        let mut z = b;
        z[8..12].fill(0);
        let c = crc32_le(u32::MAX, &z);
        b[8..12].copy_from_slice(&c.to_le_bytes());
        assert!(BootInfo::from_bytes(&b).is_ok());
    }

    #[test]
    fn only_the_exact_address_is_read() {
        // SAFETY: neither address equals `expected`, so nothing is read.
        unsafe {
            assert_eq!(recognise(0x14, ADDR_ESP32P4), None);
            assert_eq!(recognise(ADDR_ESP32P4 as usize + 4, ADDR_ESP32P4), None);
        }
        let buf: std::boxed::Box<[u8; SIZE]> = std::boxed::Box::new(sample().to_bytes());
        let p = &*buf as *const [u8; SIZE] as usize;
        // SAFETY: `p` is the live boxed buffer of SIZE bytes.
        assert_eq!(unsafe { recognise(p, p as u32) }, if p <= u32::MAX as usize { Some(Ok(sample())) } else { None });
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(v in proptest::collection::vec(any::<u8>(), SIZE)) {
            let b: [u8; SIZE] = v.try_into().unwrap();
            let _ = BootInfo::from_bytes(&b);
        }
    }
}
