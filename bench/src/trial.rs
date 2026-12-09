//! `set-trial` (#797): put a kernel slot in TRIAL, bound to an image sha, in the stage's bootstate record format.
//!
//! The #790 and #791 rows wrote the bootstate by hand with `write-region`. This builds the record with the kernel's own
//! writer logic (`boot_core::bootstate_write::apply` and `record_bytes`: the same rule the installer's step uses, a new
//! seq with the CRC the stage checks, the attempt bitmap erased) and places it where the kernel's `update` would: in the
//! sector the stage did NOT pick, so a cut write leaves the current record valid. There is no second encoder.
use crate::error::{usage, Result};
use boot_core::bootstate::{pick, Record, RECORD_LEN, SECTOR};
use boot_core::bootstate_write::{apply, record_bytes, sector_offset, Change};
use boot_core::layout::BOOTSTATE;

/// Both bootstate sectors, as one read of the partition.
pub const PARTITION_LEN: usize = 2 * SECTOR as usize;

/// What to write, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Flash offset of the sector to write (a whole sector: the record, the rest erased).
    pub offset: u32,
    pub sector: Vec<u8>,
    /// The record the sector holds.
    pub record: Record,
}

/// `kernel_a`, `kernel_b`, `a`, `b`, `0` or `1`.
pub fn parse_slot(s: &str) -> Result<u8> {
    match s {
        "kernel_a" | "a" | "0" => Ok(0),
        "kernel_b" | "b" | "1" => Ok(1),
        _ => usage(format!("--slot {s}: kernel_a or kernel_b")),
    }
}

/// The first 8 bytes of the image's SHA-256, from 16 hex digits (the record's binding) or the whole 64.
pub fn parse_sha8(hex: &str) -> Result<[u8; 8]> {
    if (hex.len() != 16 && hex.len() != 64) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return usage(format!("--sha: 16 or 64 hex digits (the image's SHA-256), not {} characters", hex.len()));
    }
    let mut out = [0u8; 8];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
            .map_err(|_| crate::error::BenchError::Usage("--sha".into()))?;
    }
    Ok(out)
}

fn record_at(raw: &[u8], sector: usize) -> [u8; RECORD_LEN] {
    let at = sector * SECTOR as usize;
    let mut r = [0xFFu8; RECORD_LEN];
    if let Some(s) = raw.get(at..at + RECORD_LEN) {
        r.copy_from_slice(s);
    }
    r
}

/// The write that makes `slot` TRIAL for `sha8` and preferred, from the partition as read (`raw`, both sectors). `None`
/// when the record already says so (nothing to write).
pub fn plan(raw: &[u8], slot: u8, sha8: [u8; 8]) -> Result<Option<Plan>> {
    if raw.len() != PARTITION_LEN {
        return usage(format!("the bootstate read is {} bytes, not {PARTITION_LEN}", raw.len()));
    }
    let base = pick(&record_at(raw, 0), &record_at(raw, 1));
    let Some(rec) = apply(base.as_ref().map(|(r, _)| r), Change::Trial { slot, sha8 }) else { return Ok(None) };
    // the kernel's `update`: the older sector (A when there is no record at all), at the seq after the current one
    let (target, prev) = base.map_or((0u8, 0u32), |(r, s)| (s ^ 1, r.seq));
    let (record, bytes) = record_bytes(&rec, prev);
    let mut sector = vec![0xFFu8; SECTOR as usize];
    sector[..RECORD_LEN].copy_from_slice(&bytes);
    Ok(Some(Plan { offset: sector_offset(target), sector, record }))
}

/// The partition's offset and length, for the read.
pub const fn partition() -> (u32, u32) {
    (BOOTSTATE.offset, BOOTSTATE.size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot_core::bootstate::{Reason, SlotRecord, State};

    const SHA: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    fn erased() -> Vec<u8> {
        vec![0xFF; PARTITION_LEN]
    }

    fn with(mut raw: Vec<u8>, sector: usize, bytes: &[u8]) -> Vec<u8> {
        let at = sector * SECTOR as usize;
        raw[at..at + bytes.len()].copy_from_slice(bytes);
        raw
    }

    fn picked(raw: &[u8]) -> (Record, u8) {
        pick(&record_at(raw, 0), &record_at(raw, 1)).expect("a valid record")
    }

    #[test]
    fn the_partition_matches_the_stages_layout() {
        assert_eq!(partition(), (0x9000, 0x2000));
        assert_eq!(PARTITION_LEN as u32, BOOTSTATE.size);
    }

    #[test]
    fn an_erased_partition_gets_seq_1_in_sector_a_and_the_stage_parses_it() {
        let p = plan(&erased(), 1, SHA).unwrap().unwrap();
        assert_eq!(p.offset, 0x9000);
        let raw = with(erased(), 0, &p.sector);
        let (r, s) = picked(&raw);
        assert_eq!((s, r.seq, r.preferred, r.attempts), (0, 1, 1, 0));
        assert_eq!(r.slots[1], SlotRecord { state: State::Trial, bad_reason: Reason::None, sha8: SHA });
        assert_eq!(r.slots[0].state, State::Empty);
        assert_eq!(p.record, r);
        // the whole sector: the record, then erased bytes (the attempt bitmap erased: no attempt used)
        assert_eq!(p.sector.len(), 0x1000);
        assert!(p.sector[RECORD_LEN..].iter().all(|b| *b == 0xFF));
    }

    #[test]
    fn a_new_trial_goes_to_the_older_sector_at_the_next_seq_and_keeps_the_other_slot() {
        let good = Record {
            seq: 5,
            preferred: 0,
            slots: [
                SlotRecord { state: State::Good, bad_reason: Reason::None, sha8: [9; 8] },
                SlotRecord { state: State::Bad, bad_reason: Reason::Sha, sha8: [7; 8] },
            ],
            attempts: 0,
        };
        let raw = with(erased(), 0, &good.to_bytes());
        let p = plan(&raw, 1, SHA).unwrap().unwrap();
        assert_eq!(p.offset, 0xA000, "sector B: the one the stage did not pick");
        let raw = with(raw, 1, &p.sector);
        let (r, s) = picked(&raw);
        assert_eq!((s, r.seq, r.preferred), (1, 6, 1));
        assert_eq!(r.slots[1].state, State::Trial);
        assert_eq!(r.slots[1].sha8, SHA);
        assert_eq!(r.slots[0], good.slots[0], "the GOOD slot is untouched");
        // and the other way round: the next one lands back in sector A
        let p2 = plan(&raw, 0, [3; 8]).unwrap().unwrap();
        assert_eq!((p2.offset, p2.record.seq), (0x9000, 7));
    }

    #[test]
    fn a_record_that_already_says_it_needs_no_write() {
        let p = plan(&erased(), 0, SHA).unwrap().unwrap();
        let raw = with(erased(), 0, &p.sector);
        assert_eq!(plan(&raw, 0, SHA).unwrap(), None);
        assert!(plan(&raw, 0, [0; 8]).unwrap().is_some(), "another image sha is a change");
    }

    #[test]
    fn inputs_are_checked() {
        assert!(plan(&[0xFF; 100], 0, SHA).is_err());
        assert_eq!(parse_slot("kernel_b").unwrap(), 1);
        assert_eq!(parse_slot("a").unwrap(), 0);
        assert!(parse_slot("ota_0").is_err());
        assert_eq!(parse_sha8("0102030405060708").unwrap(), SHA);
        let full = format!("0102030405060708{}", "ab".repeat(24));
        assert_eq!(parse_sha8(&full).unwrap(), SHA);
        assert!(parse_sha8("0102").is_err());
        assert!(parse_sha8("zz02030405060708").is_err());
    }
}
