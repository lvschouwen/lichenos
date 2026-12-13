//! The sysdata sector map (#757): who owns which 4 KB sector of the 256 KB `sysdata` partition, and which sectors the
//! kernel may erase and program. The flash driver's write guard (`platform::flash::write_allowed`) opens exactly the
//! writable places here and nothing else of sysdata; a kernel user gets its own place's window and cannot reach a
//! neighbour's sectors. Every place is a redundant pair, written the older sector first (see each owner's format).
//!
//! | sectors | place          | owner                                                                      |
//! |---------|----------------|----------------------------------------------------------------------------|
//! | 0..2    | `C6_INSTALL`   | the C6 install record (#734, `c6mgr::record`, version 3: the stage)     |
//! | 2..4    | `SETTINGS`     | the settings log (#757, `settings`)                                        |
//! | 4..6    | `CRASH_LOG`    | the crash record, should it move to flash; closed (today LP_STORE, `crash`) |
//! | 6..8    | `WIFI_KEY`     | the device key for the saved Wi-Fi networks (#863, `wifistore`)            |
//! | 8..10   | `WIFI_NETS`    | the saved Wi-Fi networks, sealed with that key (#863, `wifistore`)         |
//! | 10..12  | free           | closed until an issue gives them an owner (#886 asks for them)             |
//! | 12..14  | `SECRETS`      | the persisted app secrets, sealed (#772, `secretstore`)                    |
//! | 14..16  | `SECRETS_KEY`  | the device key for them and the pins (#772, `secretvault`)                 |
//! | 16..18  | `SECRET_PINS`  | the card app images the kernel vouches for, sealed (#772, `secretvault`)   |
//! | 18..64  | free           | closed until an issue gives them an owner                                  |
//!
//! Offsets are relative to the partition; the layout's offset is the platform's (boot-core `layout::SYSDATA`).
use crate::nor::SECTOR as SECTOR_BYTES;

/// Sectors in the partition (boot-core `layout::SYSDATA.size` / 4 KB; the platform asserts it).
pub const SECTORS: u32 = 64;
pub const SECTOR: u32 = SECTOR_BYTES as u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub first: u32,
    pub count: u32,
    /// Whether the kernel may erase and program it.
    pub writable: bool,
}

impl Place {
    /// The place's byte offset in the partition.
    #[inline(always)]
    pub const fn offset(&self) -> u32 {
        self.first * SECTOR
    }
    #[inline(always)]
    pub const fn bytes(&self) -> u32 {
        self.count * SECTOR
    }
    /// Whether `[offset, offset + len)` (partition-relative) lies inside this place.
    #[inline(always)]
    pub const fn holds(&self, offset: u32, len: u32) -> bool {
        match offset.checked_add(len) {
            Some(end) => len > 0 && offset >= self.offset() && end <= self.offset() + self.bytes(),
            None => false,
        }
    }
}

pub const C6_INSTALL: Place = Place { first: 0, count: 2, writable: true };
pub const SETTINGS: Place = Place { first: 2, count: 2, writable: true };
pub const CRASH_LOG: Place = Place { first: 4, count: 2, writable: false };
pub const WIFI_KEY: Place = Place { first: 6, count: 2, writable: true };
pub const WIFI_NETS: Place = Place { first: 8, count: 2, writable: true };
pub const SECRETS: Place = Place { first: 12, count: 2, writable: true };
pub const SECRETS_KEY: Place = Place { first: 14, count: 2, writable: true };
pub const SECRET_PINS: Place = Place { first: 16, count: 2, writable: true };

/// Every owned place, in sector order.
pub const MAP: [Place; 8] = [C6_INSTALL, SETTINGS, CRASH_LOG, WIFI_KEY, WIFI_NETS, SECRETS, SECRETS_KEY, SECRET_PINS];

/// Whether the kernel may erase or program `[offset, offset + len)` of sysdata (partition-relative): it must lie
/// inside one writable place. A range across two places is refused even when both are writable. Inlined: the flash
/// driver's guard runs it from its RAM text during an operation (`platform::flash`).
#[inline(always)]
pub const fn write_allowed(offset: u32, len: u32) -> bool {
    let mut i = 0;
    while i < MAP.len() {
        if MAP[i].writable && MAP[i].holds(offset, len) {
            return true;
        }
        i += 1;
    }
    false
}

const fn disjoint_and_inside() -> bool {
    let mut i = 0;
    while i < MAP.len() {
        if MAP[i].count == 0 || MAP[i].first + MAP[i].count > SECTORS {
            return false;
        }
        if i > 0 && MAP[i - 1].first + MAP[i - 1].count > MAP[i].first {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(disjoint_and_inside());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_writable_places_open_and_never_across_two() {
        assert!(write_allowed(0, SECTOR) && write_allowed(SECTOR, SECTOR), "install record A/B");
        assert!(write_allowed(2 * SECTOR, 2 * SECTOR), "settings A/B");
        assert!(write_allowed(4 * SECTOR - 1, 1));
        assert!(
            write_allowed(6 * SECTOR, 2 * SECTOR) && write_allowed(8 * SECTOR, 2 * SECTOR),
            "wifi key and networks"
        );
        for p in [SECRETS, SECRETS_KEY, SECRET_PINS] {
            assert!(write_allowed(p.offset(), p.bytes()), "app secrets");
        }
        for (o, l) in [
            (SECTOR, 2 * SECTOR),      // install B into settings A
            (4 * SECTOR, 1),           // crash log: closed
            (5 * SECTOR, SECTOR),      // crash log B
            (7 * SECTOR, 2 * SECTOR),  // wifi key B into wifi networks A
            (10 * SECTOR, SECTOR),     // free
            (11 * SECTOR, 2 * SECTOR), // free into the secrets
            (13 * SECTOR, 2 * SECTOR), // secrets B into their key A
            (18 * SECTOR, SECTOR),     // free
            (63 * SECTOR, SECTOR),     // the last sector
            (64 * SECTOR, 1),          // past the partition
            (0, 0),                    // empty
            (u32::MAX, 2),             // wraps
            (2 * SECTOR, u32::MAX),    // wraps
        ] {
            assert!(!write_allowed(o, l), "{o:#x}+{l:#x}");
        }
    }

    #[test]
    fn places_hold_their_own_sectors() {
        assert_eq!((SETTINGS.offset(), SETTINGS.bytes()), (0x2000, 0x2000));
        assert!(SETTINGS.holds(0x2000, 0x2000) && !SETTINGS.holds(0x1FFF, 2) && !SETTINGS.holds(0x3FFF, 2));
        assert_eq!(C6_INSTALL.offset(), 0, "the install record keeps sectors 0 and 1");
    }
}
