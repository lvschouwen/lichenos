//! The sectors read last (#830). Both file systems read their folders and tables one sector at a time and the same few
//! again for every entry: the list of 64 apps took 1,962 reads of 12 sectors, about 1.25 ms each.
//!
//! The card holds the truth. A line is a copy of what one good read of this card brought, never of what was written:
//! LittleFS reads back what it wrote, and that check has to see the card. The client keeps the rest of the rule
//! (`super::BlkClient`): a write forgets its sector before it is sent, a failure, a mount and a check empty all, and a
//! device reads only while its own card is up.
use crate::block::SECTOR;

/// Sectors kept, 12 KiB. Measured on the host: 16 are enough for a folder of any length, 24 for the records of all apps
/// in turn; 64 bring hardly more.
pub const LINES: usize = 24;

/// All zero when it is empty, so that a static of it is no data in the image.
pub struct Cache {
    data: [[u8; SECTOR]; LINES],
    /// The sector's number and one, 0 for a free line.
    tag: [u64; LINES],
    /// When the line was read last, by `clock`.
    used: [u32; LINES],
    clock: u32,
}

impl Cache {
    pub const fn new() -> Self {
        Cache { data: [[0; SECTOR]; LINES], tag: [0; LINES], used: [0; LINES], clock: 0 }
    }

    fn line(&self, lba: u64) -> Option<usize> {
        let tag = lba.checked_add(1)?;
        self.tag.iter().position(|t| *t == tag)
    }

    fn touch(&mut self, i: usize) {
        self.clock = self.clock.wrapping_add(1);
        self.used[i] = self.clock;
    }

    pub fn get(&mut self, lba: u64) -> Option<&[u8; SECTOR]> {
        let i = self.line(lba)?;
        self.touch(i);
        self.data.get(i)
    }

    /// Keeps `data`, what the card just answered for `lba`, in place of the line that was not used for the longest time.
    pub fn put(&mut self, lba: u64, data: &[u8]) {
        let (Ok(data), Some(tag)) = (data.try_into(), lba.checked_add(1)) else { return };
        let now = self.clock;
        let age = |i: &usize| if self.tag[*i] == 0 { u32::MAX } else { now.wrapping_sub(self.used[*i]) };
        let Some(i) = self.line(lba).or_else(|| (0..LINES).max_by_key(age)) else { return };
        (self.data[i], self.tag[i]) = (data, tag);
        self.touch(i);
    }

    pub fn forget(&mut self, lba: u64) {
        if let Some(i) = self.line(lba) {
            self.tag[i] = 0;
        }
    }

    pub fn clear(&mut self) {
        self.tag = [0; LINES];
    }
}
