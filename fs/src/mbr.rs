//! Partition lookup: an SD card carries an MBR; a bare volume (a "superfloppy") starts with a boot jump.

use crate::block::SECTOR;

/// A FAT partition: first sector and sector count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partition {
    pub start: u64,
    pub count: u64,
}

const FAT_TYPES: [u8; 6] = [0x01, 0x04, 0x06, 0x0B, 0x0C, 0x0E];

/// Finds the FAT volume described by sector 0. `total` is the device size in sectors; a partition reaching past it
/// is refused (a corrupt table must not make the driver read outside the card). `None` means no FAT volume found.
pub fn find_fat_partition(sector0: &[u8; SECTOR], total: u64) -> Option<Partition> {
    if sector0[510] != 0x55 || sector0[511] != 0xAA {
        return None;
    }
    // A FAT boot sector begins with a jump and carries a sane BPB. A GRUB MBR also starts EB 63 90, so the jump alone
    // is not enough (#630 review L1): the BPB fields must be plausible too.
    if (sector0[0] == 0xEB || sector0[0] == 0xE9) && plausible_bpb(sector0) {
        return Some(Partition { start: 0, count: total });
    }
    (0..4).find_map(|i| {
        let e = &sector0[446 + 16 * i..446 + 16 * (i + 1)];
        let start = u64::from(u32::from_le_bytes([e[8], e[9], e[10], e[11]]));
        let count = u64::from(u32::from_le_bytes([e[12], e[13], e[14], e[15]]));
        let fits = count > 0 && start.checked_add(count).is_some_and(|end| end <= total);
        (FAT_TYPES.contains(&e[4]) && fits).then_some(Partition { start, count })
    })
}

/// Bytes per sector a power of two in 512..=4096, sectors per cluster a power of two, reserved sectors >= 1, one or
/// two FATs. Cheap sanity only; the engine validates the rest at mount.
fn plausible_bpb(s: &[u8; SECTOR]) -> bool {
    let bytes = u16::from_le_bytes([s[11], s[12]]);
    let reserved = u16::from_le_bytes([s[14], s[15]]);
    (512..=4096).contains(&bytes)
        && bytes.is_power_of_two()
        && s[13].is_power_of_two()
        && reserved >= 1
        && (1..=2).contains(&s[16])
}

/// True when sector 0 claims to be FAT although `find_fat_partition` refused it: a partition entry of a FAT type, or a
/// boot-sector jump with the "FAT" file system label of a BPB. Such a medium is a damaged FAT card, not a blank or
/// foreign one (a GRUB MBR has the jump but no label).
pub(crate) fn claims_fat(sector0: &[u8; SECTOR]) -> bool {
    if sector0[510] != 0x55 || sector0[511] != 0xAA {
        return false;
    }
    let boot = (sector0[0] == 0xEB || sector0[0] == 0xE9) && (&sector0[54..57] == b"FAT" || &sector0[82..85] == b"FAT");
    boot || (0..4).any(|i| FAT_TYPES.contains(&sector0[446 + 16 * i + 4]))
}

/// The partition type of the LittleFS system partition (#840): "non-FS data", which no FAT driver or desktop claims.
pub const LFS_TYPE: u8 = 0xDA;

/// The LittleFS system partition of an MBR (#840): the first entry of type [`LFS_TYPE`] that fits the device.
pub fn find_lfs_partition(sector0: &[u8; SECTOR], total: u64) -> Option<Partition> {
    lfs_entry(sector0, total).map(|(_, p)| p)
}

fn entry_range(sector0: &[u8; SECTOR], i: usize) -> (u8, u64, u64) {
    let e = &sector0[446 + 16 * i..446 + 16 * (i + 1)];
    let start = u64::from(u32::from_le_bytes([e[8], e[9], e[10], e[11]]));
    let count = u64::from(u32::from_le_bytes([e[12], e[13], e[14], e[15]]));
    (e[4], start, count)
}

fn lfs_entry(sector0: &[u8; SECTOR], total: u64) -> Option<(usize, Partition)> {
    if sector0[510] != 0x55 || sector0[511] != 0xAA {
        return None;
    }
    (0..4).find_map(|i| {
        let (kind, start, count) = entry_range(sector0, i);
        let fits = count > 0 && start.checked_add(count).is_some_and(|end| end <= total);
        (kind == LFS_TYPE && fits).then_some((i, Partition { start, count }))
    })
}

/// Whether the table is inconsistent around the system partition: it starts at sector 0 (on the MBR itself), or another
/// entry overlaps it. Such a table is damaged (or hostile), not a card to mount half of: a mount that read the overlap
/// would serve one volume's blocks as the other's.
pub fn lfs_overlaps(sector0: &[u8; SECTOR], total: u64) -> bool {
    let Some((me, p)) = lfs_entry(sector0, total) else { return false };
    if p.start == 0 {
        return true;
    }
    (0..4).filter(|&i| i != me).any(|i| {
        let (_, start, count) = entry_range(sector0, i);
        count > 0 && start < p.start + p.count && p.start < start.saturating_add(count)
    })
}
