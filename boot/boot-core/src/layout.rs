//! The v3 flash layout (#616, decided 2026-11-28): the single source for offsets, sizes, names and partition types.
//! The stage, the kernel and the bench tool (#661) take their numbers from here; `table_bytes` (feature `loader`)
//! generates the partition table in the IDF binary format, so esptool, IDF tools and the restore path keep reading it.
//!
//! Rules (host-tested): 16 MB in all; the stage owns 0x2000..0x8000 (the ROM's second-stage window); app slots are
//! aligned to 64 KB (MMU page, erase block), records to 4 KB; partitions are sorted, disjoint and end at 16 MB.

/// Layout version, reported in BootInfo when the flash table matches this layout exactly (0 otherwise).
/// 2: the C6 image partition split into one per P4 kernel slot (#734, 2026-12-11), storage shrunk to make room.
pub const LAYOUT_ID: u32 = 2;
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
/// The C6 bundles paired with the P4 kernel slots (#734): slot A's, slot B's.
pub const SUBTYPE_C6IMG: u8 = 0x54;
pub const SUBTYPE_C6IMG_B: u8 = 0x55;
/// As v2: assets (read-only, copied to PSRAM, never mapped) and storage.
pub const SUBTYPE_ASSETS: u8 = 0x40;
pub const SUBTYPE_STORAGE: u8 = 0x83;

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
pub const KERNEL_A: Part = part("kernel_a", TYPE_APP, SUBTYPE_OTA_0, 0x1_0000, 0x20_0000);
pub const KERNEL_B: Part = part("kernel_b", TYPE_APP, SUBTYPE_OTA_1, 0x21_0000, 0x20_0000);
pub const SYSDATA: Part = part("sysdata", TYPE_DATA, SUBTYPE_SYSDATA, 0x41_0000, 0x1_0000);
pub const CRASH: Part = part("crash", TYPE_DATA, SUBTYPE_CRASH, 0x42_0000, 0x4_0000);
pub const ASSETS: Part = part("assets", TYPE_DATA, SUBTYPE_ASSETS, 0x46_0000, 0x30_0000);
/// Each P4 kernel slot's own C6 bundle (#734, plan decision a: a P4 rollback brings its own C6 pair). In a partition
/// of its own, not appended to the slot: the P4 slot image (1.87 MB) and a C6 bundle with the radio (0.56 MB, more
/// with BLE) do not fit one 2 MB slot together (measured 2026-12-11). Each is as large as the C6's flash slot it fills.
pub const C6IMG_A: Part = part("c6img_a", TYPE_DATA, SUBTYPE_C6IMG, 0x76_0000, 0x20_0000);
pub const C6IMG_B: Part = part("c6img_b", TYPE_DATA, SUBTYPE_C6IMG_B, 0x96_0000, 0x20_0000);
pub const STORAGE: Part = part("storage", TYPE_DATA, SUBTYPE_STORAGE, 0xB6_0000, FLASH_SIZE - 0xB6_0000);

/// Every partition, in flash order. The table lists exactly these.
pub const PARTS: [Part; 10] =
    [BOOTSTATE, RESERVED_BOOT, KERNEL_A, KERNEL_B, SYSDATA, CRASH, ASSETS, C6IMG_A, C6IMG_B, STORAGE];

/// The kernel slots, indexed by slot number (0 = kernel_a, 1 = kernel_b).
pub const KERNEL_SLOTS: [Part; 2] = [KERNEL_A, KERNEL_B];
/// The C6 bundle paired with each kernel slot, by the same index.
pub const C6IMG_SLOTS: [Part; 2] = [C6IMG_A, C6IMG_B];
const _: () = assert!(C6IMG_A.size == C6IMG_B.size, "the paired C6 partitions differ in size");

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
        assert_eq!(last.offset + last.size, FLASH_SIZE);
        for p in PARTS {
            let align = if p.ptype == TYPE_APP { SLOT_ALIGN } else { RECORD_ALIGN };
            assert!(p.offset.is_multiple_of(align) && p.size.is_multiple_of(align), "{} misaligned", p.name);
            assert!(p.name.len() < 16 && !p.name.is_empty());
        }
        for p in [KERNEL_A, KERNEL_B, SYSDATA, CRASH, ASSETS, C6IMG_A, C6IMG_B, STORAGE] {
            assert!(p.offset.is_multiple_of(SLOT_ALIGN), "{} not on a 64 KB boundary", p.name);
        }
    }

    #[test]
    fn the_decided_numbers() {
        // #616 decision table, row by row
        let want: [(&str, u32, u32); 10] = [
            ("bootstate", 0x9000, 0x2000),
            ("rsvboot", 0xB000, 0x5000),
            ("kernel_a", 0x10000, 0x200000),
            ("kernel_b", 0x210000, 0x200000),
            ("sysdata", 0x410000, 0x10000),
            ("crash", 0x420000, 0x40000),
            ("assets", 0x460000, 0x300000),
            ("c6img_a", 0x760000, 0x200000),
            ("c6img_b", 0x960000, 0x200000),
            ("storage", 0xB60000, 0x4A0000),
        ];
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
        assert_eq!(t.find(TYPE_APP, SUBTYPE_OTA_1).unwrap().offset, 0x21_0000);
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
