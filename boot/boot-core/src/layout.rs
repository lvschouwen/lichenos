//! The v3 flash layout (#616; sizes of #734, decided 2026-12-11): the single source for offsets, sizes, names and partition types.
//! The stage, the kernel and the bench tool (#661) take their numbers from here; `table_bytes` (feature `loader`)
//! generates the partition table in the IDF binary format, so esptool, IDF tools and the restore path keep reading it.
//!
//! Rules (host-tested): 16 MB in all; the stage owns 0x2000..0x8000 (the ROM's second-stage window); app slots are
//! aligned to 64 KB (MMU page, erase block), records to 4 KB; partitions are sorted, disjoint and adjacent. What lies
//! past the last one (0xD50000 to 16 MB) is reserved and in no partition. Assets, bulk data, app packages and update
//! staging live on the SD card, not in flash.

/// Layout version, reported in BootInfo when the flash table matches this layout exactly (0 otherwise).
/// 2 was never flashed (a paired C6 image per slot, dropped).
pub const LAYOUT_ID: u32 = 3;
pub const FLASH_SIZE: u32 = 16 * 1024 * 1024;

/// The stage image (what the ROM loads): 24 KB.
pub const STAGE_OFFSET: u32 = 0x2000;
pub const STAGE_SIZE: u32 = 0x6000;
/// The partition table sector.
pub const TABLE_OFFSET: u32 = 0x8000;
pub const TABLE_SECTOR: u32 = 0x1000;
const _: () = assert!(STAGE_OFFSET + STAGE_SIZE <= TABLE_OFFSET, "the stage runs into the table");

pub const TYPE_APP: u8 = 0x00;
pub const TYPE_DATA: u8 = 0x01;
pub const SUBTYPE_OTA_0: u8 = 0x10;
pub const SUBTYPE_OTA_1: u8 = 0x11;
/// Bootstate: two 4 KB records (A, B) in one data partition.
pub const SUBTYPE_BOOTSTATE: u8 = 0x50;
/// The 20 KB after the bootstate records, kept for the boot path (later: a panic record).
pub const SUBTYPE_RESERVED_BOOT: u8 = 0x51;
/// Kernel key-value store, log-structured.
pub const SUBTYPE_SYSDATA: u8 = 0x52;
/// Crash dumps and the log ring.
pub const SUBTYPE_CRASH: u8 = 0x53;
/// The C6 recovery bundle: the C6 stage and a radio-less C6 kernel, installable without an SD card (#734).
pub const SUBTYPE_C6REC: u8 = 0x56;

/// Inside a kernel slot: the kernel's ESP image from 0, the KCOLD blob from `SLOT_KCOLD_OFFSET`, the system bundle from
/// `SLOT_BUNDLE_OFFSET` (kcore `kcold::SLOT_OFFSET`, `sysimg::BUNDLE_OFFSET`; the kernel asserts both).
pub const SLOT_KCOLD_OFFSET: u32 = 0x4_0000;
pub const SLOT_BUNDLE_OFFSET: u32 = 0x9_0000;
/// The slot's tail: the C6 bundle (`c6img`) of this slot's kernel, written by the first installation, from which the
/// kernel repairs a C6 that runs c6rec (#984). Nothing vouches for it here: the reader holds it to the manifest in the
/// verified kernel image. `tools/release.py` keeps the slot's image below it.
pub const SLOT_C6_OFFSET: u32 = 0x40_0000;
pub const SLOT_C6_LEN: u32 = KERNEL_A.size - SLOT_C6_OFFSET;
const _: () = assert!(KERNEL_A.size == KERNEL_B.size && SLOT_C6_OFFSET.is_multiple_of(SLOT_ALIGN));
const _: () = assert!(SLOT_BUNDLE_OFFSET < SLOT_C6_OFFSET && SLOT_C6_OFFSET < KERNEL_A.size);
const _: () = assert!(SLOT_C6_LEN >= 2 * C6REC.size, "a full C6 bundle is larger than the recovery one");

pub const SLOT_ALIGN: u32 = 0x1_0000;
pub const RECORD_ALIGN: u32 = 0x1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub name: &'static str,
    pub ptype: u8,
    pub subtype: u8,
    pub offset: u32,
    pub size: u32,
}

const fn part(name: &'static str, ptype: u8, subtype: u8, offset: u32, size: u32) -> Part {
    Part { name, ptype, subtype, offset, size }
}

pub const BOOTSTATE: Part = part("bootstate", TYPE_DATA, SUBTYPE_BOOTSTATE, 0x9000, 0x2000);
pub const RESERVED_BOOT: Part = part("rsvboot", TYPE_DATA, SUBTYPE_RESERVED_BOOT, 0xB000, 0x5000);
pub const KERNEL_A: Part = part("kernel_a", TYPE_APP, SUBTYPE_OTA_0, 0x1_0000, 0x60_0000);
pub const KERNEL_B: Part = part("kernel_b", TYPE_APP, SUBTYPE_OTA_1, 0x61_0000, 0x60_0000);
pub const SYSDATA: Part = part("sysdata", TYPE_DATA, SUBTYPE_SYSDATA, 0xC1_0000, 0x4_0000);
pub const CRASH: Part = part("crash", TYPE_DATA, SUBTYPE_CRASH, 0xC5_0000, 0x8_0000);
pub const C6REC: Part = part("c6rec", TYPE_DATA, SUBTYPE_C6REC, 0xCD_0000, 0x8_0000);

/// Every partition, in flash order. The table lists exactly these.
pub const PARTS: [Part; 7] = [BOOTSTATE, RESERVED_BOOT, KERNEL_A, KERNEL_B, SYSDATA, CRASH, C6REC];

/// The kernel slots, indexed by slot number (0 = kernel_a, 1 = kernel_b).
pub const KERNEL_SLOTS: [Part; 2] = [KERNEL_A, KERNEL_B];

/// The 16-byte name field of a partition entry (zero padded).
pub fn name_field(name: &str) -> [u8; 16] {
    let mut n = [0u8; 16];
    let b = name.as_bytes();
    let k = b.len().min(15);
    n[..k].copy_from_slice(&b[..k]);
    n
}

#[cfg(feature = "loader")]
mod table {
    use super::*;
    use crate::md5::Md5;
    use crate::partition::{Table, ENTRY_LEN, TABLE_LEN};

    /// The partition table for `PARTS` in the IDF binary format: one 32-byte entry each (magic AA 50), then the MD5
    /// entry (EB EB, 14 bytes 0xFF, the MD5 of all entries before it), then 0xFF to `TABLE_LEN`.
    pub fn table_bytes() -> [u8; TABLE_LEN] {
        let mut t = [0xFFu8; TABLE_LEN];
        let mut md5 = Md5::new();
        for (i, p) in PARTS.iter().enumerate() {
            let e = &mut t[i * ENTRY_LEN..(i + 1) * ENTRY_LEN];
            e[0] = 0xAA;
            e[1] = 0x50;
            e[2] = p.ptype;
            e[3] = p.subtype;
            e[4..8].copy_from_slice(&p.offset.to_le_bytes());
            e[8..12].copy_from_slice(&p.size.to_le_bytes());
            e[12..28].copy_from_slice(&name_field(p.name));
            e[28..32].copy_from_slice(&0u32.to_le_bytes());
            md5.update(&*e);
        }
        let m = PARTS.len() * ENTRY_LEN;
        t[m] = 0xEB;
        t[m + 1] = 0xEB;
        let digest: [u8; 16] = md5.finalize();
        t[m + 16..m + 32].copy_from_slice(&digest);
        t
    }

    /// Does a parsed flash table hold exactly this layout (same entries in the same order, MD5 checked)?
    pub fn matches(t: &Table) -> bool {
        t.md5_checked
            && t.entries().len() == PARTS.len()
            && t.entries().iter().zip(PARTS.iter()).all(|(e, p)| {
                e.ptype == p.ptype
                    && e.subtype == p.subtype
                    && e.offset == p.offset
                    && e.size == p.size
                    && e.name == name_field(p.name)
                    && e.flags == 0
            })
    }
}

#[cfg(feature = "loader")]
pub use table::{matches, table_bytes};

#[cfg(all(test, feature = "loader"))]
mod tests {
    use super::*;
    use crate::partition;

    #[test]
    fn partitions_are_sorted_disjoint_aligned_and_fill_the_flash() {
        assert!(PARTS[0].offset >= TABLE_OFFSET + TABLE_SECTOR, "the first partition overlaps the table");
        for w in PARTS.windows(2) {
            assert_eq!(w[0].offset + w[0].size, w[1].offset, "{} and {} are not adjacent", w[0].name, w[1].name);
        }
        let last = PARTS[PARTS.len() - 1];
        assert_eq!(last.offset + last.size, 0xD5_0000, "the rest of the flash is reserved");
        assert!(last.offset + last.size <= FLASH_SIZE);
        for p in PARTS {
            let align = if p.ptype == TYPE_APP { SLOT_ALIGN } else { RECORD_ALIGN };
            assert!(p.offset.is_multiple_of(align) && p.size.is_multiple_of(align), "{} misaligned", p.name);
            assert!(p.name.len() < 16 && !p.name.is_empty());
        }
        for p in [KERNEL_A, KERNEL_B, SYSDATA, CRASH, C6REC] {
            assert!(p.offset.is_multiple_of(SLOT_ALIGN), "{} not on a 64 KB boundary", p.name);
        }
    }

    #[test]
    fn the_decided_numbers() {
        // #734 decision table, row by row
        let want: [(&str, u32, u32); 7] = [
            ("bootstate", 0x9000, 0x2000),
            ("rsvboot", 0xB000, 0x5000),
            ("kernel_a", 0x10000, 0x600000),
            ("kernel_b", 0x610000, 0x600000),
            ("sysdata", 0xC10000, 0x40000),
            ("crash", 0xC50000, 0x80000),
            ("c6rec", 0xCD0000, 0x80000),
        ];
        const { assert!(SLOT_KCOLD_OFFSET < SLOT_BUNDLE_OFFSET && SLOT_BUNDLE_OFFSET < KERNEL_A.size) };
        for (p, (n, o, s)) in PARTS.iter().zip(want) {
            assert_eq!((p.name, p.offset, p.size), (n, o, s));
        }
        assert_eq!((BOOTSTATE.ptype, BOOTSTATE.subtype), (TYPE_DATA, 0x50));
    }

    #[test]
    fn the_generated_table_parses_back_with_its_md5() {
        let b = table_bytes();
        let t = partition::parse(&b).unwrap();
        assert!(t.md5_checked);
        assert!(matches(&t));
        assert_eq!(t.entries().len(), PARTS.len());
        assert_eq!(t.find(TYPE_APP, SUBTYPE_OTA_1).unwrap().offset, 0x61_0000);
        // the MD5 entry follows the last partition; everything after it is erased
        let m = PARTS.len() * 32;
        assert_eq!(&b[m..m + 2], &[0xEB, 0xEB]);
        assert!(b[m + 2..m + 16].iter().all(|&x| x == 0xFF));
        assert!(b[m + 32..].iter().all(|&x| x == 0xFF));
    }

    #[test]
    fn a_changed_table_does_not_match() {
        let mut b = table_bytes();
        b[4] ^= 0x10; // bootstate offset: the MD5 now fails
        assert_eq!(partition::parse(&b).err(), Some(partition::PartError::BadMd5));
        let v2 = partition::tests::table_bytes(true);
        assert!(!matches(&partition::parse(&v2).unwrap()));
    }
}
