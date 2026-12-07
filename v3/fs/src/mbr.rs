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
    // A FAT boot sector begins with a jump; an MBR begins with boot code that is never EB xx 90 / E9.
    if sector0[0] == 0xEB || sector0[0] == 0xE9 {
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
