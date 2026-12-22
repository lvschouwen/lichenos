//! The install record: two redundant records, one per 4 KB sector of its place in P4 sysdata, as boot-core's
//! bootstate. The kernel erases and writes the older sector (the one `current` did not pick), the CRC last, and reads
//! it back before it answers `Event::Record(true)`; a torn write leaves the other record standing. Because a record is
//! written before the first erase of a session, a torn first write means nothing was erased yet.
//!
//! Layout (little-endian), `LEN` bytes from the sector start:
//!
//! | off | size | field |
//! |---|---|---|
//! | 0 | 4 | magic `LC6R` |
//! | 4 | 4 | seq (the higher valid seq wins; sector 0 on a tie) |
//! | 8 | 1 | version (4) |
//! | 9 | 1 | install: 0 clean, 1 installing |
//! | 10 | 1 | sessions used for fw_id (installing only; 0 when clean) |
//! | 11 | 1 | sessions used across fw_ids since the last clean record (installing only; 0 when clean) |
//! | 12 | 4 | fw_id being installed (clean: the fw_id that last verified) |
//! | 16 | 1 | good_pending: 1 when this P4 wrote a TRIAL selector the C6 GOOD record has not followed yet (A/B, #734) |
//! | 17 | 1 | stage: 1 when bytes 18..40 name the stage this P4 last wrote (#734), else 0 and they are 0 |
//! | 18 | 1 | that stage's link major (it boots every pair of that major) |
//! | 19 | 1 | card: tries of the fw_id in bytes 40..44 whose repair from the card began and did not verify (#938), else 0 |
//! | 20 | 4 | that stage's length |
//! | 24 | 16 | that stage's MD5 (what the ROM's SPI_FLASH_MD5 gives for C6 0..length) |
//! | 40 | 4 | that fw_id (0 when byte 19 is 0) |
//! | 44 | 4 | crc32 (`c6rom::crc32(0, ..)`, zlib) over bytes 0..44 |
//!
//! The card marker (#938): the manager's own repair from the card counts a try in the record it writes before the
//! erase, so a cut counts too. Every failure past the erase leaves the next boot a try: the pre-read had matched the
//! file, so even a failed MD5 is most likely a glitch. At `SESSIONS_PER_FW` the card is not tried for that fw_id
//! again: never an erase on every boot. A verified repair of that fw_id, or a ROM check that finds the pair's kernel in
//! its slot, drops the count; a repair that ended before its erase takes its try back; every other record keeps it (the
//! sessions above start over at each clean record, so they cannot bound this). A version 4 record written when byte 19 was a
//! flag reads as one try. One fw_id is held: another pair's card repair starts its own count.
//!
//! The stage field (review-734 M1): an install that rewrites the C6's one stage records it here before the write, so
//! the boot check accepts it for every pair of its link major (a rollback, the old pair's ROM check) instead of
//! rewriting it from c6rec. A boot session that writes c6rec's stage drops it (c6rec's is accepted anyway). A missing
//! or corrupt record names no stage: a stage that is neither the pair's nor c6rec's is then rewritten from c6rec
//! (with c6rec), or the C6 is released onto what it has (without).
use crate::c6rom::crc32;

pub const MAGIC: u32 = 0x5236_434C; // "LC6R" little-endian
/// 4 (#938): bytes 19 and 40..44 are the card marker; 3 (#734 stage update): bytes 17..40 are the recorded stage. An
/// older record reads as none (a development badge, no migration): the next boot's ROM check, if one runs, finds the C6
/// as it is.
pub const VERSION: u8 = 4;
pub const LEN: usize = 48;
const CRC_AT: usize = 44;

/// The stage this P4 last wrote and verified on the C6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stage {
    pub len: u32,
    pub md5: [u8; 16],
    pub link_major: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Install {
    /// No install in progress: the C6's flash is whatever image it holds, whole.
    Clean,
    /// A session began: the C6's flash may be partly erased or written and is never released without verifying.
    Installing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub seq: u32,
    pub install: Install,
    pub fw_id: u32,
    pub sessions: u8,
    pub total: u8,
    /// A TRIAL selector record was written for this P4's pair and its GOOD record is still due (decision 2026-12-11:
    /// a cut between the P4's GOOD and the C6's leaves TRIAL, and the next boot finishes it).
    pub good_pending: bool,
    pub stage: Option<Stage>,
    /// The fw_id whose repair from the card began and did not verify, and how often (#938, `c6mgr::Manager::auto_repair`).
    pub card_tries: Option<(u32, u8)>,
}

impl Record {
    pub fn encode(&self) -> [u8; LEN] {
        let mut b = [0u8; LEN];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&self.seq.to_le_bytes());
        b[8] = VERSION;
        b[9] = match self.install {
            Install::Clean => 0,
            Install::Installing => 1,
        };
        b[10] = self.sessions;
        b[11] = self.total;
        b[12..16].copy_from_slice(&self.fw_id.to_le_bytes());
        b[16] = u8::from(self.good_pending);
        if let Some(st) = self.stage {
            b[17] = 1;
            b[18] = st.link_major;
            b[20..24].copy_from_slice(&st.len.to_le_bytes());
            b[24..40].copy_from_slice(&st.md5);
        }
        if let Some((fw, tries)) = self.card_tries {
            b[19] = tries;
            b[40..44].copy_from_slice(&fw.to_le_bytes());
        }
        let crc = crc32(0, &b[..CRC_AT]);
        b[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// A record from a sector's first bytes, or None for an erased, torn or foreign one.
    pub fn parse(b: &[u8]) -> Option<Record> {
        let b: &[u8; LEN] = b.first_chunk()?;
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let mut md5 = [0u8; 16];
        md5.copy_from_slice(&b[24..40]);
        let r = Record {
            seq: w(4),
            install: if b[9] == 1 { Install::Installing } else { Install::Clean },
            fw_id: w(12),
            sessions: b[10],
            total: b[11],
            good_pending: b[16] == 1,
            stage: (b[17] == 1).then_some(Stage { len: w(20), md5, link_major: b[18] }),
            card_tries: (b[19] != 0).then(|| (w(40), b[19])),
        };
        // only the canonical bytes of what was read: magic, version, CRC, flags of 0 or 1, unused fields 0
        (r.encode() == *b).then_some(r)
    }

    pub fn installing(&self) -> bool {
        self.install == Install::Installing
    }
}

/// The record in force and its sector: the higher valid seq, sector 0 on a tie.
pub fn current(s0: Option<Record>, s1: Option<Record>) -> Option<(u8, Record)> {
    match (s0, s1) {
        (Some(a), Some(b)) if b.seq > a.seq => Some((1, b)),
        (Some(a), _) => Some((0, a)),
        (None, Some(b)) => Some((1, b)),
        (None, None) => None,
    }
}

/// The sector the next write goes to: the one not holding the record in force.
pub fn next_sector(cur: Option<(u8, Record)>) -> u8 {
    match cur {
        Some((s, _)) => 1 - s,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Version 3 (#734): the recorded stage round-trips; no stage is all zeros; a flipped byte is no record.
    #[test]
    fn the_recorded_stage_round_trips_and_a_damaged_record_is_none() {
        let st = Stage { len: 0x3F00, md5: [7; 16], link_major: 1 };
        let r = Record {
            seq: 9,
            install: Install::Installing,
            fw_id: 0xC0C0,
            sessions: 1,
            total: 2,
            good_pending: true,
            stage: Some(st),
            card_tries: None,
        };
        assert_eq!(Record::parse(&r.encode()), Some(r));
        let clean = Record { stage: None, install: Install::Clean, ..r };
        assert_eq!(Record::parse(&clean.encode()), Some(clean));
        assert!(clean.encode()[17..44].iter().all(|&b| b == 0));
        let marked = Record { card_tries: Some((0xCF56_7B09, 3)), ..r };
        assert_eq!(Record::parse(&marked.encode()), Some(marked));
        // records already in flash (version 4 as #938 first wrote it): no mark, and a mark, read as one try
        let base = Record {
            seq: 9,
            install: Install::Installing,
            fw_id: 0xC0C0,
            sessions: 1,
            total: 2,
            good_pending: true,
            stage: None,
            card_tries: None,
        };
        let mut old = [0u8; LEN];
        old[..18].copy_from_slice(&[0x4C, 0x43, 0x36, 0x52, 9, 0, 0, 0, 4, 1, 1, 2, 0xC0, 0xC0, 0, 0, 1, 0]);
        old[44..].copy_from_slice(&[0x33, 0x84, 0x4C, 0x67]);
        assert_eq!(Record::parse(&old), Some(base));
        old[19] = 1;
        old[40..].copy_from_slice(&[0x09, 0x7B, 0x56, 0xCF, 0xF5, 0xF9, 0x51, 0x00]);
        assert_eq!(Record::parse(&old), Some(Record { card_tries: Some((0xCF56_7B09, 1)), ..base }));
        for rec in [r, marked] {
            for i in 0..LEN {
                let mut b = rec.encode();
                b[i] ^= 0x10;
                assert_eq!(Record::parse(&b), None, "byte {i}");
            }
        }
    }
}
