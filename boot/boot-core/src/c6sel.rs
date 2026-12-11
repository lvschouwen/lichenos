//! The C6 slot selector (#734, owner decision 2026-12-11: C6-local A/B). Two 4 KiB sectors at C6 flash 0x8000 and
//! 0x9000 each hold one record naming the kernel slot the stage boots. Only the P4 writes them, through the C6's ROM
//! loader, slot data first and the selector last (the older record's sector, so a torn write leaves the other one).
//! The stage reads both, boots the slot the newest valid record names, and never switches slots on its own: a slot
//! that does not verify parks the stage and the P4 decides.
//!
//! Record (little-endian, `LEN` bytes at the sector start, the rest of the sector unused):
//!
//! | off | size | field |
//! |---|---|---|
//! | 0 | 4 | magic `LC6S` |
//! | 4 | 1 | version (1) |
//! | 5 | 1 | slot (0 = A, 1 = B) |
//! | 6 | 1 | state: 0 GOOD (the pair proved healthy), 1 TRIAL (a new pair the P4 has not confirmed yet) |
//! | 7 | 1 | reserved, 0 |
//! | 8 | 4 | seq: the higher valid seq wins (wrapping compare); record 0 on a tie |
//! | 12 | 4 | fw_id of the image the P4 put in that slot (informational: the stage checks the image's own hash) |
//! | 16 | 4 | crc32 (`crc32_le`) over bytes 0..16 |
//!
//! A sector without the magic is *absent* (erased, or what an earlier layout left there, IDF's partition table among
//! them); one with the magic and a bad CRC, version or slot is *corrupt*. Both absent selects slot A: that is the
//! single-slot layout this one grows from, and a first install. A corrupt record next to a valid one is ignored; with
//! no valid record and at least one corrupt one the stage parks ("selector corrupt") rather than guess.
//!
//! Trial and GOOD (owner decision 2026-12-11, final): the P4 selects a new pair's C6 slot with a TRIAL record, and
//! writes a GOOD record for it only once the C6 shows the expected firmware identity, protocol compatibility and
//! health; a failed trial is undone by a GOOD record for the old slot. The stage boots a TRIAL slot like a GOOD one and
//! only reports the state (BootInfo, the ID line's `sel=`): the P4 coordinates, the stage never switches on its own.
use crate::crc::crc32_le;

/// C6 flash offsets of the two record sectors.
pub const RECORD_AT: [u32; 2] = [0x8000, 0x9000];
pub const SECTOR: u32 = 0x1000;
pub const LEN: usize = 20;
pub const MAGIC: u32 = 0x5336_434C; // "LC6S" little-endian
pub const VERSION: u8 = 1;
/// The kernel slots, by slot number (owner decision 2026-12-11): A at 0x10000, B at 0x400000, 4032 KiB each.
pub const SLOT_AT: [u32; 2] = [0x1_0000, 0x40_0000];
pub const SLOT_LEN: u32 = 0x3F_0000;
const _: () = assert!(RECORD_AT[1] + SECTOR <= SLOT_AT[0] && SLOT_AT[0] + SLOT_LEN <= SLOT_AT[1]);
const _: () = assert!(SLOT_AT[1] + SLOT_LEN <= 0x80_0000, "slot B runs past the C6's 8 MB flash");
const _: () = assert!(SLOT_AT[0].is_multiple_of(0x1_0000) && SLOT_AT[1].is_multiple_of(0x1_0000), "slots on MMU pages");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Good = 0,
    Trial = 1,
}

impl State {
    pub const fn word(self) -> &'static str {
        match self {
            State::Good => "good",
            State::Trial => "trial",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub slot: u8,
    pub state: State,
    pub seq: u32,
    pub fw_id: u32,
}

/// What one sector holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    Absent,
    Corrupt,
    Valid(Record),
}

impl Record {
    pub fn encode(&self) -> [u8; LEN] {
        let mut b = [0u8; LEN];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4] = VERSION;
        b[5] = self.slot;
        b[6] = self.state as u8;
        b[8..12].copy_from_slice(&self.seq.to_le_bytes());
        b[12..16].copy_from_slice(&self.fw_id.to_le_bytes());
        let crc = crc32_le(0, &b[..16]);
        b[16..20].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Read {
        if b.len() < LEN {
            return Read::Absent;
        }
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        if w(0) != MAGIC {
            return Read::Absent;
        }
        let state = match b[6] {
            0 => State::Good,
            1 => State::Trial,
            _ => return Read::Corrupt,
        };
        if w(16) != crc32_le(0, &b[..16]) || b[4] != VERSION || b[5] > 1 || b[7] != 0 {
            return Read::Corrupt;
        }
        Read::Valid(Record { slot: b[5], state, seq: w(8), fw_id: w(12) })
    }
}

/// The stage's choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Boot this slot; `from` is the record that named it (None: no record at all, slot A by default, which counts
    /// as GOOD: it is the layout the single slot ran).
    Boot { slot: u8, from: Option<usize>, state: State },
    /// No valid record and at least one corrupt one: park and report.
    Corrupt,
}

/// The newest valid of the two records (`seq` compared wrapping: the newer is less than 2^31 ahead).
pub fn choose(r: [Read; 2]) -> Choice {
    let boot = |i: usize, x: Record| Choice::Boot { slot: x.slot, from: Some(i), state: x.state };
    match r {
        [Read::Valid(a), Read::Valid(b)] => {
            if (b.seq.wrapping_sub(a.seq) as i32) > 0 {
                boot(1, b)
            } else {
                boot(0, a)
            }
        }
        [Read::Valid(a), _] => boot(0, a),
        [_, Read::Valid(b)] => boot(1, b),
        [Read::Absent, Read::Absent] => Choice::Boot { slot: 0, from: None, state: State::Good },
        _ => Choice::Corrupt,
    }
}

/// Which sector the P4 writes next: the one `choose` did not pick (the older record, or an absent or corrupt one), so
/// the record in use stays intact until the new one is complete; and the seq that makes the new record the newest.
pub fn next_write(r: [Read; 2]) -> (usize, u32) {
    let seq = |x: Read| match x {
        Read::Valid(v) => Some(v.seq),
        _ => None,
    };
    match choose(r) {
        Choice::Boot { from: Some(i), .. } => (1 - i, seq(r[i]).unwrap_or(0).wrapping_add(1)),
        _ => (0, 1),
    }
}

/// The record the P4 writes next to name `slot` in `state`, and the C6 flash offset of its sector (`next_write`).
pub fn write_next(r: [Read; 2], slot: u8, state: State, fw_id: u32) -> (u32, [u8; LEN]) {
    let (sector, seq) = next_write(r);
    (RECORD_AT[sector], Record { slot, state, seq, fw_id }.encode())
}

/// What the P4's manager acts on: the slot the stage boots and whether its record is TRIAL; None when it parks.
pub fn selection(r: [Read; 2]) -> Option<(u8, bool)> {
    match choose(r) {
        Choice::Boot { slot, state, .. } => Some((slot, state == State::Trial)),
        Choice::Corrupt => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(slot: u8, seq: u32) -> Read {
        Read::Valid(Record { slot, state: State::Good, seq, fw_id: 0x1234_5678 })
    }

    fn boot(slot: u8, from: usize) -> Choice {
        Choice::Boot { slot, from: Some(from), state: State::Good }
    }

    #[test]
    fn a_record_round_trips_and_damage_is_corrupt_not_absent() {
        let r = Record { slot: 1, state: State::Trial, seq: 7, fw_id: 0x9279_c5e8 };
        let b = r.encode();
        assert_eq!(Record::decode(&b), Read::Valid(r));
        for i in [4, 5, 6, 8, 12, 16] {
            let mut d = b;
            d[i] ^= 1;
            assert_eq!(Record::decode(&d), Read::Corrupt, "byte {i}");
        }
        assert_eq!(Record::decode(&[0xFF; LEN]), Read::Absent, "erased");
        // what the single-slot layout left at 0x8000: an IDF partition table entry (magic AA 50)
        let mut idf = [0xFFu8; LEN];
        idf[0] = 0xAA;
        idf[1] = 0x50;
        assert_eq!(Record::decode(&idf), Read::Absent);
        assert_eq!(Record::decode(&b[..LEN - 1]), Read::Absent);
    }

    #[test]
    fn slot_out_of_range_is_corrupt_even_with_a_good_crc() {
        let mut b = Record { slot: 0, state: State::Good, seq: 1, fw_id: 0 }.encode();
        b[5] = 2;
        let crc = crc32_le(0, &b[..16]);
        b[16..20].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(Record::decode(&b), Read::Corrupt);
    }

    #[test]
    fn the_newest_valid_record_wins_and_nothing_valid_parks_unless_both_are_absent() {
        assert_eq!(choose([rec(0, 5), rec(1, 6)]), boot(1, 1));
        assert_eq!(choose([rec(1, 9), rec(0, 6)]), boot(1, 0));
        assert_eq!(choose([rec(0, 3), rec(1, 3)]), boot(0, 0), "a tie: record 0");
        // seq wraps: 0 is newer than u32::MAX
        assert_eq!(choose([rec(0, u32::MAX), rec(1, 0)]), boot(1, 1));
        assert_eq!(choose([rec(1, 4), Read::Corrupt]), boot(1, 0));
        assert_eq!(choose([Read::Absent, rec(1, 4)]), boot(1, 1));
        assert_eq!(choose([Read::Absent, Read::Absent]), Choice::Boot { slot: 0, from: None, state: State::Good });
        assert_eq!(choose([Read::Corrupt, Read::Absent]), Choice::Corrupt);
        assert_eq!(choose([Read::Corrupt, Read::Corrupt]), Choice::Corrupt);
    }

    #[test]
    fn the_next_write_goes_to_the_sector_not_in_use_and_becomes_the_newest() {
        let r = [rec(0, 5), rec(1, 6)];
        let (sector, seq) = next_write(r);
        assert_eq!((sector, seq), (0, 7));
        let mut after = r;
        after[sector] = rec(0, seq);
        assert_eq!(choose(after), boot(0, 0));
        assert_eq!(next_write([Read::Absent, Read::Absent]), (0, 1));
        assert_eq!(next_write([Read::Corrupt, rec(1, 2)]), (0, 3));
        assert_eq!(next_write([Read::Corrupt, Read::Corrupt]), (0, 1));
    }

    /// The final decision's trial/GOOD: the stage boots a TRIAL slot and reports it; the P4 confirms with a GOOD record
    /// for the same slot, or undoes it with a GOOD record for the old one; either write supersedes the trial.
    #[test]
    fn a_trial_boots_and_is_confirmed_or_undone_by_the_next_record() {
        let good_a = rec(0, 4);
        let trial_b = Read::Valid(Record { slot: 1, state: State::Trial, seq: 5, fw_id: 2 });
        let start = [good_a, trial_b];
        assert_eq!(choose(start), Choice::Boot { slot: 1, from: Some(1), state: State::Trial });
        let (sector, seq) = next_write(start);
        assert_eq!((sector, seq), (0, 6), "the GOOD record goes over the old one, the trial stays until it is done");
        let mut confirmed = start;
        confirmed[sector] = Read::Valid(Record { slot: 1, state: State::Good, seq, fw_id: 2 });
        assert_eq!(choose(confirmed), Choice::Boot { slot: 1, from: Some(0), state: State::Good });
        let mut undone = start;
        undone[sector] = Read::Valid(Record { slot: 0, state: State::Good, seq, fw_id: 1 });
        assert_eq!(choose(undone), Choice::Boot { slot: 0, from: Some(0), state: State::Good });
    }

    #[test]
    fn the_written_record_is_what_the_stage_then_boots() {
        let r = [rec(0, 5), Read::Corrupt];
        assert_eq!(selection(r), Some((0, false)));
        let (at, bytes) = write_next(r, 1, State::Trial, 7);
        assert_eq!(at, RECORD_AT[1], "over the corrupt sector, the record in use untouched");
        let mut after = r;
        after[1] = Record::decode(&bytes);
        assert_eq!(selection(after), Some((1, true)));
        assert_eq!(after[1], Read::Valid(Record { slot: 1, state: State::Trial, seq: 6, fw_id: 7 }));
        assert_eq!(selection([Read::Corrupt, Read::Absent]), None);
        assert_eq!(selection([Read::Absent, Read::Absent]), Some((0, false)));
    }

    #[test]
    fn a_torn_write_of_the_next_record_keeps_the_old_choice() {
        let r = [rec(1, 8), Read::Absent];
        let (sector, _) = next_write(r);
        let mut torn = r;
        torn[sector] = Read::Corrupt;
        assert_eq!(choose(torn), boot(1, 0));
    }
}
