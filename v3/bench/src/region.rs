//! Where a flash write may go: the unit-tested bounds checker of `write-region` (#661).
//!
//! - The range is 4 KB aligned at its start; its end is rounded up to 4 KB (esptool erases whole sectors), all in
//!   checked arithmetic, inside the 16 MB flash.
//! - 0x0-0x8FFF (ROM-read bootloader area and the partition table) is refused unless `--boot-region`, and then only
//!   0x2000..0x8FFF; this rule never consults the table, so a table that declares a partition down there changes
//!   nothing, and `--boot-region` works when the table is unreadable.
//! - Anything else lies inside exactly one partition of the badge's own table, read from flash 0x8000 and parsed by
//!   the v3 boot stage's own parser (boot-core). Refused when the table does not parse, has no MD5 entry, has an entry
//!   below 0x9000, overlapping entries or one past the flash, or when the partition is flagged encrypted.
//! - A new partition table (a write at 0x8000) must itself pass [`validate_table_image`].
//! - A partition of type data (nvs, phy_init, otadata, coredump, assets, storage; on #616 bootstate, sysdata, crash,
//!   assets, c6img, storage) is refused unless `--force-data` ([`Allow::force_data`]): only app slots are written
//!   without it. This is the one chokepoint: `write-region`, deploy `blank` lines and `recover --backup` all place
//!   their writes here, and a deploy places every write before the first one.
//! - A range in no partition is refused, unless `--gap` ([`Allow::gap`], `write-region` only): then it must lie wholly
//!   in one unpartitioned gap at or above 0x9000 of a sane table, touching no partition. That is for bench patterns
//!   (v2: 0x12000..0x1FFFF between phy_init and ota_0; #616: 0xB000..0xFFFF, reserved-boot), never for firmware.
use crate::error::{refused, Result};
use boot_core::partition::{self, Entry, PartError, Table, TABLE_LEN};

pub const SECTOR: u32 = 0x1000;
pub const FLASH_SIZE: u32 = 0x0100_0000;
pub const TABLE_OFFSET: u32 = partition::TABLE_OFFSET;
/// Bytes read for the table: the sector's first 3 KB, as the IDF bootloader reads it.
pub const TABLE_READ_LEN: u32 = TABLE_LEN as u32;
/// First byte after the boot area (bootloader / stage and partition table).
pub const BOOT_END: u32 = 0x9000;
/// The lowest byte `--boot-region` may write (0x0-0x1FFF stays untouched; the ROM reads the stage from 0x2000).
pub const BOOT_WRITABLE: u32 = 0x2000;
const FLAG_ENCRYPTED: u32 = 1;

/// What the owner allowed beyond app slots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Allow {
    /// `--boot-region`: 0x2000..0x8FFF (stage, partition table).
    pub boot_region: bool,
    /// `--force-data`: data partitions.
    pub force_data: bool,
    /// `--gap`: a range wholly in one unpartitioned gap (and only that).
    pub gap: bool,
    /// This job erased the whole chip (`deploy --erase-all`): an erased table then really means no data.
    pub chip_erased: bool,
}

impl Allow {
    pub const NONE: Allow = Allow { boot_region: false, force_data: false, gap: false, chip_erased: false };
    pub const BOOT: Allow = Allow { boot_region: true, ..Allow::NONE };
    pub const DATA: Allow = Allow { force_data: true, ..Allow::NONE };
    pub const GAP: Allow = Allow { gap: true, ..Allow::NONE };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Inside 0x2000..0x8FFF, allowed by `--boot-region`.
    Boot { offset: u32, end: u32 },
    /// Wholly inside one unpartitioned gap at or above 0x9000, allowed by `--gap`.
    Gap { offset: u32, end: u32 },
    /// Inside one partition.
    Partition { name: String, offset: u32, end: u32, part_offset: u32, part_size: u32, ptype: u8, subtype: u8 },
}

impl Target {
    pub fn describe(&self) -> String {
        match self {
            Target::Boot { offset, end } => format!("boot region 0x{offset:x}..0x{end:x}"),
            Target::Gap { offset, end } => format!("0x{offset:x}..0x{end:x} in an unpartitioned gap"),
            Target::Partition { name, offset, end, part_offset, part_size, .. } => {
                format!("0x{offset:x}..0x{end:x} in partition '{name}' (0x{part_offset:x}+0x{part_size:x})")
            }
        }
    }
}

pub fn entry_name(e: &Entry) -> String {
    let n = e.name.iter().position(|&b| b == 0).unwrap_or(e.name.len());
    String::from_utf8_lossy(&e.name[..n]).into_owned()
}

fn part_error(e: PartError) -> String {
    match e {
        PartError::BadMagic(i) => format!("entry {i} has no partition, MD5 or end magic"),
        PartError::TooMany => "more entries than the bootloader reads".into(),
        PartError::BadMd5 => "the MD5 entry does not match".into(),
        PartError::BadRange(i) => format!("entry {i} has size 0 or overflows"),
        PartError::Empty => "no entries (erased flash?)".into(),
    }
}

/// Parse the table bytes read from 0x8000 with the boot stage's parser.
pub fn parse_table(bytes: &[u8]) -> std::result::Result<Table, String> {
    partition::parse(bytes).map_err(part_error)
}

/// Everything a table must be before a write is placed by it.
pub fn table_sane(t: &Table) -> std::result::Result<(), String> {
    if !t.md5_checked {
        return Err("the partition table has no MD5 entry".into());
    }
    let mut spans: Vec<(u32, u32, String)> = Vec::new();
    for e in t.entries() {
        let end = e.offset.checked_add(e.size).ok_or("an entry overflows")?;
        let name = entry_name(e);
        if e.offset < BOOT_END {
            return Err(format!("partition '{name}' at 0x{:x} is inside the boot area 0x0-0x8FFF", e.offset));
        }
        if end > FLASH_SIZE {
            return Err(format!("partition '{name}' ends at 0x{end:x}, past the 16 MB flash"));
        }
        if let Some((_, _, other)) = spans.iter().find(|(lo, hi, _)| e.offset < *hi && *lo < end) {
            return Err(format!("partitions '{other}' and '{name}' overlap"));
        }
        spans.push((e.offset, end, name));
    }
    Ok(())
}

/// The sector-rounded end of `offset + len`, or why not.
fn span(offset: u32, len: u64) -> Result<u32> {
    if len == 0 {
        return refused("nothing to write (empty file)");
    }
    if !offset.is_multiple_of(SECTOR) {
        return refused(format!("offset 0x{offset:x} is not 4 KB aligned"));
    }
    let rounded = len.div_ceil(SECTOR as u64).checked_mul(SECTOR as u64);
    match rounded.and_then(|r| (offset as u64).checked_add(r)) {
        Some(end) if end <= FLASH_SIZE as u64 => Ok(end as u32),
        _ => refused(format!("0x{offset:x}+0x{len:x} runs past the 16 MB flash")),
    }
}

/// Check one write of `len` bytes at `offset`, app slots only (no `--force-data`).
pub fn check(table: std::result::Result<&Table, &str>, offset: u32, len: u64, boot_region: bool) -> Result<Target> {
    check_allow(table, offset, len, Allow { boot_region, ..Allow::NONE })
}

/// Check one write of `len` bytes at `offset`. `table` is the badge's table as read (or why it could not be read).
pub fn check_allow(table: std::result::Result<&Table, &str>, offset: u32, len: u64, allow: Allow) -> Result<Target> {
    let boot_region = allow.boot_region;
    let end = span(offset, len)?;
    if offset < BOOT_END {
        if !boot_region {
            return refused(format!(
                "0x{offset:x}..0x{end:x} touches 0x0-0x8FFF (bootloader, partition table): needs --boot-region"
            ));
        }
        if offset < BOOT_WRITABLE || end > BOOT_END {
            return refused(format!("--boot-region writes only 0x2000..0x8FFF, not 0x{offset:x}..0x{end:x}"));
        }
        return Ok(Target::Boot { offset, end });
    }
    if boot_region {
        return refused(format!("--boot-region given for 0x{offset:x}, outside 0x2000..0x8FFF"));
    }
    let t = match table {
        Ok(t) => t,
        Err(why) => return refused(format!("cannot place 0x{offset:x} without the badge's partition table: {why}")),
    };
    if let Err(why) = table_sane(t) {
        return refused(format!("the badge's partition table is not usable: {why}"));
    }
    let hits: Vec<&Entry> = t.entries().iter().filter(|e| offset < e.offset + e.size && e.offset < end).collect();
    let e = match hits.as_slice() {
        [] if allow.gap => return Ok(Target::Gap { offset, end }),
        [] => {
            return refused(format!("0x{offset:x}..0x{end:x} is in no partition (a bench pattern there needs --gap)"))
        }
        _ if allow.gap => return refused(format!("--gap given, but 0x{offset:x}..0x{end:x} touches a partition")),
        [e] => *e,
        _ => {
            let names: Vec<String> = hits.iter().map(|e| entry_name(e)).collect();
            return refused(format!("0x{offset:x}..0x{end:x} spans partitions {}", names.join(", ")));
        }
    };
    let name = entry_name(e);
    if offset < e.offset || end > e.offset + e.size {
        return refused(format!(
            "0x{offset:x}..0x{end:x} runs out of partition '{name}' (0x{:x}+0x{:x})",
            e.offset, e.size
        ));
    }
    if e.flags & FLAG_ENCRYPTED != 0 {
        return refused(format!("partition '{name}' is flagged encrypted: a plain write would be garbage"));
    }
    if e.ptype != partition::TYPE_APP && !allow.force_data {
        return refused(format!(
            "partition '{name}' is a data partition (type 0x{:02x}, subtype 0x{:02x}): writing it needs --force-data",
            e.ptype, e.subtype
        ));
    }
    Ok(Target::Partition {
        name,
        offset,
        end,
        part_offset: e.offset,
        part_size: e.size,
        ptype: e.ptype,
        subtype: e.subtype,
    })
}

/// A file written at 0x8000 replaces the table: it must parse with its MD5, be sane and fit the 3 KB the boot reads.
pub fn validate_table_image(bytes: &[u8]) -> Result<Table> {
    if bytes.len() > SECTOR as usize {
        return refused(format!("a partition table image is at most 4 KB, this one is {} bytes", bytes.len()));
    }
    let t = match parse_table(bytes) {
        Ok(t) => t,
        Err(why) => return refused(format!("the new partition table does not parse: {why}")),
    };
    if let Err(why) = table_sane(&t) {
        return refused(format!("the new partition table: {why}"));
    }
    Ok(t)
}

/// Why `ops::read_table` found no table: the sector read all 0xFF. That is NOT proof of an empty chip (#673): a
/// table write cut after its erase leaves 0x8000 erased with the old data partitions intact behind it. Only a
/// whole-chip erase by the same job ([`Allow::chip_erased`]) proves there is nothing to guard.
pub const TABLE_ERASED: &str = "erased (all 0xFF)";

/// The data partitions of `current` (the table on the badge now) that `offset..end` overlaps, by name.
pub fn data_overlaps(current: &Table, offset: u32, end: u32) -> Vec<String> {
    current
        .entries()
        .iter()
        .filter(|e| e.ptype != partition::TYPE_APP && offset < e.offset.saturating_add(e.size) && e.offset < end)
        .map(entry_name)
        .collect()
}

/// What a new table would do to the data of the current one (review-661 H1): the current data partitions that a
/// partition of `new` overlaps without being that very partition (same offset, size, type and subtype). Writes
/// placed by the new table could then land on that data without `--force-data`.
pub fn reshaped_data(current: &Table, new: &Table) -> Vec<String> {
    let same = |a: &Entry, b: &Entry| (a.offset, a.size, a.ptype, a.subtype) == (b.offset, b.size, b.ptype, b.subtype);
    current
        .entries()
        .iter()
        .filter(|c| c.ptype != partition::TYPE_APP)
        .filter(|c| {
            new.entries().iter().any(|n| {
                n.offset < c.offset.saturating_add(c.size) && c.offset < n.offset.saturating_add(n.size) && !same(c, n)
            })
        })
        .map(entry_name)
        .collect()
}

/// The partition named `name` in `t`.
pub fn find_by_name<'a>(t: &'a Table, name: &str) -> Option<&'a Entry> {
    t.entries().iter().find(|e| entry_name(e) == name)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use boot_core::partition::ENTRY_LEN;
    use md5::{Digest, Md5};
    use proptest::prelude::*;

    pub fn entry(ptype: u8, subtype: u8, offset: u32, size: u32, name: &str, flags: u32) -> [u8; 32] {
        let mut e = [0u8; 32];
        e[0] = 0xAA;
        e[1] = 0x50;
        e[2] = ptype;
        e[3] = subtype;
        e[4..8].copy_from_slice(&offset.to_le_bytes());
        e[8..12].copy_from_slice(&size.to_le_bytes());
        e[12..12 + name.len()].copy_from_slice(name.as_bytes());
        e[28..32].copy_from_slice(&flags.to_le_bytes());
        e
    }

    /// A table image (padded to 3 KB with 0xFF) from entries, with an MD5 entry when `md5`.
    pub fn table_bytes(entries: &[[u8; 32]], md5: bool) -> Vec<u8> {
        let mut b: Vec<u8> = entries.concat();
        if md5 {
            let mut m = [0xFFu8; ENTRY_LEN];
            m[0] = 0xEB;
            m[1] = 0xEB;
            let d: [u8; 16] = Md5::digest(&b).into();
            m[16..].copy_from_slice(&d);
            b.extend_from_slice(&m);
        }
        b.resize(TABLE_LEN, 0xFF);
        b
    }

    /// The badge-shaped v3 layout: nvs, otadata, ota_0, ota_1, a data partition.
    pub fn badge_table() -> Vec<u8> {
        table_bytes(
            &[
                entry(1, 0x02, 0x9000, 0x6000, "nvs", 0),
                entry(1, 0x00, 0xF000, 0x2000, "otadata", 0),
                entry(0, 0x10, 0x20000, 0x40_0000, "ota_0", 0),
                entry(0, 0x11, 0x42_0000, 0x40_0000, "ota_1", 0),
                entry(1, 0x82, 0xB4_0000, 0x4B_0000, "storage", 0),
            ],
            true,
        )
    }

    /// The v2 table on the badge today, exactly as firmware/partitions.csv.
    pub fn v2_table() -> Vec<u8> {
        table_bytes(
            &[
                entry(1, 0x02, 0x9000, 0x6000, "nvs", 0),
                entry(1, 0x00, 0xF000, 0x2000, "otadata", 0),
                entry(1, 0x01, 0x11000, 0x1000, "phy_init", 0),
                entry(0, 0x10, 0x20000, 0x40_0000, "ota_0", 0),
                entry(0, 0x11, 0x42_0000, 0x40_0000, "ota_1", 0),
                entry(1, 0x03, 0x82_0000, 0x2_0000, "coredump", 0),
                entry(1, 0x40, 0x84_0000, 0x30_0000, "assets", 0),
                entry(1, 0x83, 0xB4_0000, 0x4C_0000, "storage", 0),
            ],
            true,
        )
    }

    /// The #616 Foundation table (issue comment of 2026-11-28): bootstate A/B (data 0x50), kernel_a/kernel_b, then
    /// the data partitions. Subtypes other than bootstate's are this fixture's choice; the layout comes from the
    /// generator, never from here.
    pub fn foundation_table() -> Vec<u8> {
        table_bytes(
            &[
                entry(1, 0x50, 0x9000, 0x1000, "bootstate_a", 0),
                entry(1, 0x50, 0xA000, 0x1000, "bootstate_b", 0),
                entry(0, 0x10, 0x10000, 0x20_0000, "kernel_a", 0),
                entry(0, 0x11, 0x21_0000, 0x20_0000, "kernel_b", 0),
                entry(1, 0x51, 0x41_0000, 0x1_0000, "sysdata", 0),
                entry(1, 0x03, 0x42_0000, 0x4_0000, "crash", 0),
                entry(1, 0x40, 0x46_0000, 0x30_0000, "assets", 0),
                entry(1, 0x41, 0x76_0000, 0x20_0000, "c6img", 0),
                entry(1, 0x83, 0x96_0000, 0x6A_0000, "storage", 0),
            ],
            true,
        )
    }

    fn t() -> Table {
        parse_table(&badge_table()).unwrap()
    }

    #[test]
    fn the_v2_table_places_slots_and_guards_phy_init_and_the_gap() {
        let v2 = parse_table(&v2_table()).unwrap();
        assert!(table_sane(&v2).is_ok());
        assert!(
            matches!(check(Ok(&v2), 0x42_0000, 0x1000, false), Ok(Target::Partition { ref name, .. }) if name == "ota_1")
        );
        let e = check(Ok(&v2), 0x11000, 0x10, false).unwrap_err().to_string();
        assert!(e.contains("phy_init") && e.contains("--force-data"), "{e}");
        assert!(check_allow(Ok(&v2), 0x11000, 0x10, Allow::DATA).is_ok(), "only with the flag");
        for off in [0x12000, 0x1F000] {
            assert!(check_allow(Ok(&v2), off, 0x1000, Allow::DATA).is_err(), "0x{off:x} is the unpartitioned gap");
        }
        for (off, name) in [(0x9000, "nvs"), (0xF000, "otadata"), (0x82_0000, "coredump"), (0xB4_0000, "storage")] {
            let e = check(Ok(&v2), off, 0x10, false).unwrap_err().to_string();
            assert!(e.contains(name) && e.contains("--force-data"), "{e}");
        }
    }

    #[test]
    fn the_foundation_table_places_kernels_and_guards_its_data() {
        let f = parse_table(&foundation_table()).unwrap();
        assert!(table_sane(&f).is_ok());
        assert!(
            matches!(check(Ok(&f), 0x21_0000, 0x1_0000, false), Ok(Target::Partition { ref name, .. }) if name == "kernel_b")
        );
        assert!(check(Ok(&f), 0x9000, 0x1000, false).is_err(), "bootstate needs --force-data");
        assert!(check_allow(Ok(&f), 0xA000, 0x1000, Allow::DATA).is_ok());
        assert!(check_allow(Ok(&f), 0xB000, 0x1000, Allow::DATA).is_err(), "reserved-boot is in no partition");
        assert!(check_allow(Ok(&f), 0x2000, 0x1000, Allow::DATA).is_err());
        assert_eq!(check_allow(Ok(&f), 0xB000, 0x5000, Allow::GAP), Ok(Target::Gap { offset: 0xB000, end: 0x10000 }));
        assert!(check_allow(Ok(&f), 0xB000, 0x5001, Allow::GAP).is_err(), "one byte into kernel_a");
        assert!(check(Ok(&f), 0x20_F000, 0x2000, false).is_err(), "kernel_a into kernel_b");
    }

    #[test]
    fn gap_writes_only_with_the_flag_and_only_in_the_gap() {
        let v2 = parse_table(&v2_table()).unwrap();
        assert_eq!(
            check_allow(Ok(&v2), 0x12000, 0x1000, Allow::GAP),
            Ok(Target::Gap { offset: 0x12000, end: 0x13000 })
        );
        assert!(check_allow(Ok(&v2), 0x12000, 0xE000, Allow::GAP).is_ok(), "the whole gap up to ota_0");
        assert!(check_allow(Ok(&v2), 0x12000, 0xE001, Allow::GAP).is_err(), "into ota_0");
        assert!(check_allow(Ok(&v2), 0x11000, 0x1000, Allow::GAP).is_err(), "phy_init is no gap");
        assert!(check_allow(Ok(&v2), 0x20000, 0x1000, Allow::GAP).is_err(), "--gap never places a slot write");
        assert!(check_allow(Ok(&v2), 0x2000, 0x1000, Allow::GAP).is_err(), "the boot area is no gap");
        assert!(check_allow(Err("erased"), 0x12000, 0x1000, Allow::GAP).is_err(), "no table, no gap");
        let past = parse_table(&table_bytes(&[entry(0, 0x10, 0x20000, 0x1000, "a", 0)], false)).unwrap();
        assert!(check_allow(Ok(&past), 0x30000, 0x1000, Allow::GAP).is_err(), "an insane table has no gaps either");
    }

    const GAP_DATA: Allow = Allow { gap: true, force_data: true, ..Allow::NONE };

    /// The lead's conditions for `--gap` (#661): refused without the flag, never across a gap edge, never below
    /// 0x9000, and `--force-data` beside it widens nothing.
    #[test]
    fn gap_edges_the_boot_area_and_force_data_never_widen_a_gap_write() {
        let v2 = parse_table(&v2_table()).unwrap();
        for allow in [Allow::NONE, Allow::DATA] {
            let e = check_allow(Ok(&v2), 0x12000, 0x1000, allow).unwrap_err().to_string();
            assert!(e.contains("no partition") && e.contains("--gap"), "{allow:?}: {e}");
        }
        for allow in [Allow::GAP, GAP_DATA] {
            // across the lower edge (phy_init ends at 0x12000) and the upper edge (ota_0 starts at 0x20000)
            assert!(check_allow(Ok(&v2), 0x11000, 0x2000, allow).is_err(), "{allow:?}: phy_init into the gap");
            assert!(check_allow(Ok(&v2), 0x1F000, 0x2000, allow).is_err(), "{allow:?}: the gap into ota_0");
            // below 0x9000: the ROM area, the stage, the table, and a range from the table into nvs
            for (off, len) in [(0x0, 0x1000), (0x2000, 0x1000), (0x8000, 0x1000), (0x8000, 0x2000)] {
                assert!(check_allow(Ok(&v2), off, len, allow).is_err(), "{allow:?}: 0x{off:x}+0x{len:x}");
            }
            // a data partition stays refused when --gap is given, even with --force-data beside it
            for off in [0x9000, 0x11000, 0x82_0000] {
                assert!(check_allow(Ok(&v2), off, 0x1000, allow).is_err(), "{allow:?}: 0x{off:x}");
            }
        }
        assert_eq!(check_allow(Ok(&v2), 0x12000, 0x1000, GAP_DATA), check_allow(Ok(&v2), 0x12000, 0x1000, Allow::GAP));
    }

    /// #616 leaves one gap at or above 0x9000, reserved-boot 0xB000..0xFFFF; it is a gap only while the table has no
    /// partition there.
    #[test]
    fn reserved_boot_is_a_gap_only_while_the_table_has_nothing_there() {
        let f = parse_table(&foundation_table()).unwrap();
        let gaps: Vec<u32> = (0x9000..FLASH_SIZE)
            .step_by(SECTOR as usize)
            .filter(|o| check_allow(Ok(&f), *o, 1, Allow::GAP).is_ok())
            .collect();
        assert_eq!(gaps, (0xB000..0x10000).step_by(SECTOR as usize).collect::<Vec<u32>>(), "the only gap");
        let mut entries = vec![entry(1, 0x52, 0xB000, 0x5000, "panic", 0)];
        entries.extend(
            [
                entry(1, 0x50, 0x9000, 0x1000, "bootstate_a", 0),
                entry(1, 0x50, 0xA000, 0x1000, "bootstate_b", 0),
                entry(0, 0x10, 0x10000, 0x20_0000, "kernel_a", 0),
            ]
            .iter()
            .copied(),
        );
        let with_record = parse_table(&table_bytes(&entries, true)).unwrap();
        assert!(check_allow(Ok(&with_record), 0xB000, 0x1000, Allow::GAP).is_err(), "a partition now");
        assert!(check_allow(Ok(&with_record), 0xB000, 0x1000, Allow::DATA).is_ok());
    }

    /// The bench's read-back test target with `--force-data`: v2 coredump today, #616 crash after the cutover.
    #[test]
    fn the_scratch_data_partitions_take_a_forced_write() {
        let v2 = parse_table(&v2_table()).unwrap();
        let f = parse_table(&foundation_table()).unwrap();
        for (t, off, name) in [(&v2, 0x82_0000, "coredump"), (&f, 0x42_0000, "crash")] {
            assert!(check(Ok(t), off, 0x1000, false).is_err(), "{name} without the flag");
            let got = check_allow(Ok(t), off, 0x1000, Allow::DATA).unwrap();
            assert!(matches!(got, Target::Partition { name: ref n, .. } if n == name), "{got:?}");
            assert!(check_allow(Ok(t), off, 0x1000, Allow::GAP).is_err(), "{name}: --gap is for gaps only");
        }
    }

    #[test]
    fn a_write_inside_one_partition_is_placed() {
        let got = check(Ok(&t()), 0x20000, 0x12345, false).unwrap();
        assert!(matches!(got, Target::Partition { ref name, end: 0x33000, .. } if name == "ota_0"), "{got:?}");
    }

    #[test]
    fn unaligned_empty_and_past_flash_are_refused() {
        assert!(check(Ok(&t()), 0x20001, 16, false).is_err());
        assert!(check(Ok(&t()), 0x20000, 0, false).is_err());
        assert!(check(Ok(&t()), 0xFFF000, 0x2000, false).is_err());
        assert!(check(Ok(&t()), 0xFFFF_F000, u64::MAX, false).is_err());
    }

    #[test]
    fn the_rounded_end_must_stay_inside_the_partition() {
        // ota_0 is 0x20000..0x420000: a file ending one byte into the next sector past it is refused
        assert!(check(Ok(&t()), 0x41F000, 0x1000, false).is_ok());
        assert!(check(Ok(&t()), 0x41F000, 0x1001, false).is_err());
    }

    #[test]
    fn spanning_two_partitions_or_a_gap_is_refused() {
        let e = check(Ok(&t()), 0x41F000, 0x2000, false).unwrap_err();
        assert!(e.to_string().contains("ota_0, ota_1"), "{e}");
        // 0x11000..0x20000 is the gap after otadata
        assert!(check(Ok(&t()), 0x11000, 0x1000, false).is_err());
    }

    #[test]
    fn the_boot_area_needs_the_flag_and_then_only_0x2000_to_0x8fff() {
        assert!(check(Ok(&t()), 0x2000, 0x100, false).is_err());
        assert!(check(Ok(&t()), 0x8000, 0xC00, false).is_err());
        assert_eq!(check(Ok(&t()), 0x2000, 0x6000, true), Ok(Target::Boot { offset: 0x2000, end: 0x8000 }));
        assert_eq!(check(Ok(&t()), 0x8000, 0xC00, true), Ok(Target::Boot { offset: 0x8000, end: 0x9000 }));
        assert!(check(Ok(&t()), 0x0, 0x100, true).is_err());
        assert!(check(Ok(&t()), 0x1000, 0x100, true).is_err());
        assert!(check(Ok(&t()), 0x8000, 0x1001, true).is_err());
        // the flag is for the boot area only
        assert!(check(Ok(&t()), 0x20000, 0x100, true).is_err());
    }

    #[test]
    fn boot_region_works_without_a_readable_table_and_the_rest_does_not() {
        assert!(check(Err("erased"), 0x2000, 0x100, true).is_ok());
        assert!(check(Err("erased"), 0x20000, 0x100, false).is_err());
    }

    #[test]
    fn a_table_declaring_a_partition_in_the_boot_area_changes_nothing() {
        let bad = parse_table(&table_bytes(&[entry(0, 0x10, 0x0, 0x10_0000, "ota_0", 0)], true)).unwrap();
        assert!(check(Ok(&bad), 0x0, 0x100, false).is_err());
        assert!(check(Ok(&bad), 0x10000, 0x100, false).is_err(), "an insane table places nothing");
    }

    #[test]
    fn a_table_without_md5_overlapping_or_encrypted_is_refused() {
        let no_md5 = parse_table(&table_bytes(&[entry(0, 0x10, 0x20000, 0x1000, "ota_0", 0)], false)).unwrap();
        assert!(check(Ok(&no_md5), 0x20000, 0x100, false).is_err());
        let overlap = parse_table(&table_bytes(
            &[entry(0, 0x10, 0x20000, 0x2000, "a", 0), entry(0, 0x11, 0x21000, 0x2000, "b", 0)],
            true,
        ))
        .unwrap();
        assert!(check(Ok(&overlap), 0x20000, 0x100, false).is_err());
        let enc = parse_table(&table_bytes(&[entry(0, 0x10, 0x20000, 0x2000, "a", 1)], true)).unwrap();
        assert!(check(Ok(&enc), 0x20000, 0x100, false).is_err());
        let past = parse_table(&table_bytes(&[entry(0, 0x10, 0xFF_F000, 0x2000, "a", 0)], true)).unwrap();
        assert!(check(Ok(&past), 0xFF_F000, 0x100, false).is_err());
    }

    #[test]
    fn a_new_table_image_must_be_valid() {
        assert!(validate_table_image(&badge_table()).is_ok());
        let mut bad_md5 = badge_table();
        bad_md5[5] ^= 1;
        assert!(validate_table_image(&bad_md5).is_err());
        assert!(validate_table_image(&vec![0xFF; 0xC00]).is_err());
        assert!(validate_table_image(&vec![0xFF; 0x1001]).is_err());
    }

    proptest! {
        /// Whatever is accepted lies inside one partition (or the allowed boot window), never in 0x0-0x1FFF.
        #[test]
        fn accepted_writes_stay_inside(offset in 0u32..0x0100_0000, len in 0u64..0x50_0000, boot: bool, data: bool, gap: bool, v2: bool) {
            let table = parse_table(&if v2 { v2_table() } else { foundation_table() }).unwrap();
            if let Ok(target) = check_allow(Ok(&table), offset, len, Allow { boot_region: boot, force_data: data, gap, chip_erased: false }) {
                prop_assert!(offset.is_multiple_of(SECTOR));
                match target {
                    Target::Boot { offset: o, end } => prop_assert!(o >= BOOT_WRITABLE && end <= BOOT_END && boot),
                    Target::Gap { offset: o, end } => {
                        prop_assert!(gap && !boot && o >= BOOT_END);
                        prop_assert!(table.entries().iter().all(|e| end <= e.offset || e.offset + e.size <= o));
                    }
                    Target::Partition { offset: o, end, part_offset, part_size, ptype, .. } => {
                        prop_assert!(!boot && o >= BOOT_END);
                        prop_assert!(data || ptype == partition::TYPE_APP, "a data partition only with --force-data");
                        prop_assert!(o >= part_offset && end <= part_offset + part_size);
                        prop_assert!(end as u64 >= o as u64 + len);
                    }
                }
            }
        }
    }
}
