//! Bootstate (#616): which kernel slot to boot and how each slot has fared. Two redundant records, one per 4 KB sector
//! of the bootstate partition (A at +0, B at +0x1000). Only the kernel writes them: it erases and writes the older
//! sector, the CRC's 16-byte unit last, so a torn write leaves the other record standing. The stage only reads.
//!
//! Record layout (little-endian), `RECORD_LEN` bytes from the sector start:
//!
//! | off | size | field |
//! |---|---|---|
//! | 0 | 4 | magic `LBS1` |
//! | 4 | 4 | seq (the higher valid seq wins; A on a tie) |
//! | 8 | 1 | preferred slot (0 = kernel_a, 1 = kernel_b) |
//! | 9 | 1 | record version (1) |
//! | 10 | 2 | reserved, 0 |
//! | 12 | 12 | slot 0: state u8, bad_reason u8, reserved u16 = 0, sha256[0..8] binding |
//! | 24 | 12 | slot 1, the same |
//! | 36 | 4 | crc32 (`crc32_le(u32::MAX, ..)`) over bytes 0..36 |
//! | 40 | 8 | gap: erased (0xFF); the writer's last program covers it with 0xFF, which changes no bit |
//! | 48 | 32 | attempt bitmap: erased = 0xFF; each trial boot programs one more bit 1 -> 0 (no erase) |
//!
//! The bitmap sits after the CRC because it changes without a rewrite. Attempts used = the number of 0 bits.
//! The writer (feature `writer`, kernel only) is `bootstate_write`.
use crate::crc::crc32_le;

pub const MAGIC: u32 = 0x3153_424C; // "LBS1" little-endian
pub const VERSION: u8 = 1;
pub const SECTOR: u32 = 0x1000;
pub const CRC_END: usize = 36;
/// The bitmap starts on its own 16-byte unit, apart from the CRC (#665 review L4): NOR parts with on-die ECC program
/// in 16-byte units, and a second program into the CRC's unit would break its ECC. The magic stays `LBS1`: the only
/// records written before the move are the #665 bench's (bitmap at 40). They still parse: bits they burned at 40..47
/// are ignored, and the record the bench left on the badge (seq 6, GOOD) has none.
///
/// The bitmap itself needs a part that allows repeated partial programs of a unit: every attempt programs one more
/// bit into a unit that already holds earlier ones. The badge's part (JEDEC 0x0B4018, XTX XT25F, no on-die ECC) does,
/// and #665 proved it on the badge. A part with on-die ECC would need one unit per attempt (#698).
pub const BITMAP_OFF: usize = 48;
pub const BITMAP_LEN: usize = 32;
pub const RECORD_LEN: usize = BITMAP_OFF + BITMAP_LEN;
const _: () = assert!(BITMAP_OFF.is_multiple_of(16) && (CRC_END + 3) / 16 < BITMAP_OFF / 16);
/// A preferred TRIAL slot gets this many attempts.
pub const MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Empty = 0,
    Trial = 1,
    Good = 2,
    Bad = 3,
}

impl State {
    fn from_u8(v: u8) -> Option<State> {
        Some(match v {
            0 => State::Empty,
            1 => State::Trial,
            2 => State::Good,
            3 => State::Bad,
            _ => return None,
        })
    }
}

/// Why a slot was skipped (BootInfo `skip_reason`) or marked BAD (bootstate `bad_reason`). 0 = none. Only the
/// reasons `marks_bad` accepts are ever stored; the others are skip reasons only and `Record::parse` refuses them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    None = 0,
    /// The image's SHA-256 or checksum did not match.
    Sha = 1,
    /// The header or a segment header is malformed, or the chip id is wrong.
    Header = 2,
    /// A segment this stage cannot load (flash-mapped, outside the window, forbidden).
    Segment = 3,
    /// The slot is erased.
    Erased = 4,
    /// Runtime failure: the trial's attempts ran out without a GOOD mark.
    Attempts = 5,
    /// A flash read failed while the slot was read (review-615b M2). Says nothing about the image: never stored.
    Flash = 6,
    /// A GOOD or UNKNOWN slot was jumped to `MAX_ATTEMPTS` times without the kernel confirming a boot (the LP_STORE
    /// backstop, review-615b C3). The other slot boots instead; never stored, the slot is not rolled back.
    Unconfirmed = 7,
    /// The crash count passed this slot over for the other one (#681 `crashloop`): never stored, the slot is not
    /// rolled back.
    CrashLoop = 8,
}

impl Reason {
    pub fn from_u8(v: u8) -> Option<Reason> {
        Some(match v {
            0 => Reason::None,
            1 => Reason::Sha,
            2 => Reason::Header,
            3 => Reason::Segment,
            4 => Reason::Erased,
            5 => Reason::Attempts,
            6 => Reason::Flash,
            7 => Reason::Unconfirmed,
            8 => Reason::CrashLoop,
            _ => return None,
        })
    }

    /// Whether the kernel marks `skipped_slot` BAD for this skip reason (the one rule, so the kernel does not hand-roll
    /// it): the image is corrupt (SHA, HEADER, SEGMENT, ERASED) or its trial ran out (ATTEMPTS). Not on NONE, FLASH (a
    /// read error says nothing about the image) or UNCONFIRMED (a GOOD slot is never rolled back automatically).
    pub fn marks_bad(self) -> bool {
        matches!(self, Reason::Sha | Reason::Header | Reason::Segment | Reason::Erased | Reason::Attempts)
    }

    /// A corruption reason (SHA, HEADER, SEGMENT, ERASED): a BAD mark for it is re-verified, not trusted (#697).
    pub fn corrupt(self) -> bool {
        self.marks_bad() && self != Reason::Attempts
    }

    /// A valid stored `bad_reason`: NONE or a reason that marks BAD.
    fn storable(self) -> bool {
        self == Reason::None || self.marks_bad()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRecord {
    pub state: State,
    pub bad_reason: Reason,
    /// The first 8 bytes of the image SHA-256 the state belongs to.
    pub sha8: [u8; 8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub seq: u32,
    pub preferred: u8,
    pub slots: [SlotRecord; 2],
    /// Zero bits in the attempt bitmap.
    pub attempts: u32,
}

impl Record {
    /// The record bytes with an erased (all 0xFF) bitmap: what the kernel writes for a new seq.
    pub fn to_bytes(&self) -> [u8; RECORD_LEN] {
        let mut b = [0u8; RECORD_LEN];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&self.seq.to_le_bytes());
        b[8] = self.preferred;
        b[9] = VERSION;
        for (i, s) in self.slots.iter().enumerate() {
            let o = 12 + i * 12;
            b[o] = s.state as u8;
            b[o + 1] = s.bad_reason as u8;
            b[o + 4..o + 12].copy_from_slice(&s.sha8);
        }
        let crc = crc32_le(u32::MAX, &b[..CRC_END]);
        b[CRC_END..CRC_END + 4].copy_from_slice(&crc.to_le_bytes());
        b[CRC_END + 4..].fill(0xFF); // the gap and the bitmap stay erased
        b
    }

    /// `None` unless magic, version, CRC, the preferred slot and both states are valid. A CRC of 0xFFFF_FFFF is
    /// refused even when it matches: that is an erased CRC field, so a record whose CRC program has not started can
    /// never parse (#665; the writer skips any seq that would produce it).
    pub fn parse(b: &[u8; RECORD_LEN]) -> Option<Record> {
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let crc = w(CRC_END);
        if w(0) != MAGIC || b[9] != VERSION || crc == u32::MAX || crc != crc32_le(u32::MAX, &b[..CRC_END]) || b[8] > 1 {
            return None;
        }
        let slot = |i: usize| -> Option<SlotRecord> {
            let o = 12 + i * 12;
            let mut sha8 = [0u8; 8];
            sha8.copy_from_slice(&b[o + 4..o + 12]);
            let bad_reason = Reason::from_u8(b[o + 1]).filter(|r| r.storable())?;
            Some(SlotRecord { state: State::from_u8(b[o])?, bad_reason, sha8 })
        };
        let attempts = b[BITMAP_OFF..].iter().map(|x| x.count_zeros()).sum();
        Some(Record { seq: w(4), preferred: b[8], slots: [slot(0)?, slot(1)?], attempts })
    }
}

/// `b` is newer than `a` in serial-number arithmetic (RFC 1982 style): the seq may wrap past u32::MAX (review-615 M3).
pub fn seq_newer(b: u32, a: u32) -> bool {
    (b.wrapping_sub(a) as i32) > 0
}

/// The record that counts from the two sector reads, and which sector it came from (0 = A, 1 = B).
pub fn pick(a: &[u8; RECORD_LEN], b: &[u8; RECORD_LEN]) -> Option<(Record, u8)> {
    match (Record::parse(a), Record::parse(b)) {
        (Some(x), Some(y)) if seq_newer(y.seq, x.seq) => Some((y, 1)),
        (Some(x), _) => Some((x, 0)),
        (None, Some(y)) => Some((y, 1)),
        (None, None) => None,
    }
}

/// For the kernel: the byte offset in the record and the value that programs the next attempt bit (1 -> 0, lowest
/// bit first), or `None` when the bitmap is used up.
pub fn next_attempt(b: &[u8; RECORD_LEN]) -> Option<(usize, u8)> {
    (BITMAP_OFF..RECORD_LEN).find(|&i| b[i] != 0).map(|i| (i, b[i] & (b[i] - 1)))
}

/// The record in force says `slot` is GOOD for the image whose SHA-256 starts with `sha8` (the C6 manager's "the P4's
/// pair is GOOD", #734): read only, after the kernel's own confirm wrote it or because it was GOOD before this boot.
pub fn slot_good(a: &[u8; RECORD_LEN], b: &[u8; RECORD_LEN], slot: u8, sha8: &[u8; 8]) -> bool {
    pick(a, b)
        .and_then(|(r, _)| r.slots.get(usize::from(slot)).copied())
        .is_some_and(|s| s.state == State::Good && s.sha8 == *sha8)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;

    pub(crate) fn rec(seq: u32, preferred: u8, s0: State, s1: State) -> Record {
        Record {
            seq,
            preferred,
            slots: [
                SlotRecord { state: s0, bad_reason: Reason::None, sha8: [0xA0; 8] },
                SlotRecord { state: s1, bad_reason: Reason::None, sha8: [0xB1; 8] },
            ],
            attempts: 0,
        }
    }

    #[test]
    fn golden_bytes() {
        let b = rec(7, 1, State::Good, State::Trial).to_bytes();
        assert_eq!(&b[0..4], b"LBS1");
        assert_eq!(&b[4..12], &[7, 0, 0, 0, 1, 1, 0, 0]);
        assert_eq!(&b[12..24], &[2, 0, 0, 0, 0xA0, 0xA0, 0xA0, 0xA0, 0xA0, 0xA0, 0xA0, 0xA0]);
        assert_eq!(&b[24..28], &[1, 0, 0, 0]);
        assert_eq!(u32::from_le_bytes(b[36..40].try_into().unwrap()), crc32_le(u32::MAX, &b[..36]));
        assert!(b[40..].iter().all(|&x| x == 0xFF));
        assert_eq!(Record::parse(&b), Some(rec(7, 1, State::Good, State::Trial)));
    }

    #[test]
    fn a_slot_is_good_only_for_its_own_image_in_the_record_in_force() {
        let old = rec(4, 0, State::Good, State::Good).to_bytes();
        let new = rec(5, 1, State::Good, State::Trial).to_bytes();
        assert!(slot_good(&old, &new, 0, &[0xA0; 8]));
        assert!(!slot_good(&old, &new, 1, &[0xB1; 8]), "the newer record says TRIAL");
        assert!(slot_good(&new, &old, 0, &[0xA0; 8]), "either sector order");
        assert!(!slot_good(&old, &new, 0, &[0xA1; 8]), "GOOD for another image");
        assert!(!slot_good(&old, &new, 2, &[0xA0; 8]), "no such slot");
        let erased = [0xFF; RECORD_LEN];
        assert!(!slot_good(&erased, &erased, 0, &[0xA0; 8]));
    }

    #[test]
    fn attempts_count_programmed_bits_without_touching_the_crc() {
        let mut b = rec(1, 0, State::Trial, State::Good).to_bytes();
        for n in 1..=5u32 {
            let (i, v) = next_attempt(&b).unwrap();
            assert_eq!(v & !b[i], 0, "a program only clears bits");
            b[i] = v;
            assert_eq!(Record::parse(&b).unwrap().attempts, n);
        }
        b[BITMAP_OFF..].fill(0);
        assert_eq!(next_attempt(&b), None);
        assert_eq!(Record::parse(&b).unwrap().attempts, 256);
    }

    #[test]
    fn corrupt_records_are_refused() {
        let good = rec(1, 0, State::Good, State::Empty).to_bytes();
        for (i, v) in [(0usize, 0u8), (9, 2), (8, 2), (12, 4), (25, 6), (20, 0x55), (37, 0)] {
            let mut b = good;
            b[i] = v;
            assert_eq!(Record::parse(&b), None, "byte {i} = {v:#x}");
        }
        assert_eq!(Record::parse(&[0xFF; RECORD_LEN]), None, "erased");
        // a correct CRC over meaningless fields is still refused
        // FLASH and UNCONFIRMED are skip reasons only, never a stored bad_reason (review-615b M2, C3)
        for (i, v) in [(12usize, 4u8), (13, 6), (13, 7), (13, 8), (25, 6), (8, 2), (9, 2)] {
            let mut b = good;
            b[i] = v;
            let c = crc32_le(u32::MAX, &b[..CRC_END]);
            b[CRC_END..CRC_END + 4].copy_from_slice(&c.to_le_bytes());
            assert_eq!(Record::parse(&b), None, "byte {i} = {v:#x} with a fresh CRC");
        }
    }

    #[test]
    fn the_newer_valid_record_wins() {
        let a = rec(4, 0, State::Good, State::Empty).to_bytes();
        let b = rec(5, 1, State::Good, State::Trial).to_bytes();
        assert_eq!(pick(&a, &b).map(|(r, s)| (r.seq, s)), Some((5, 1)));
        assert_eq!(pick(&b, &a).map(|(r, s)| (r.seq, s)), Some((5, 0)));
        let mut torn = b;
        torn[37] ^= 1;
        assert_eq!(pick(&a, &torn).map(|(r, s)| (r.seq, s)), Some((4, 0)));
        assert_eq!(pick(&a, &a).map(|(_, s)| s), Some(0), "a tie goes to A");
        assert_eq!(pick(&[0xFF; RECORD_LEN], &[0xFF; RECORD_LEN]), None);
        // across the wrap: seq 1 follows u32::MAX
        let old = rec(u32::MAX, 0, State::Good, State::Empty).to_bytes();
        let new = rec(1, 1, State::Good, State::Trial).to_bytes();
        assert_eq!(pick(&old, &new).map(|(r, s)| (r.seq, s)), Some((1, 1)));
        assert_eq!(pick(&new, &old).map(|(r, s)| (r.seq, s)), Some((1, 0)));
        assert!(seq_newer(0, u32::MAX) && !seq_newer(u32::MAX, 0) && !seq_newer(5, 5));
    }

    #[test]
    fn only_corruption_and_attempts_mark_bad() {
        use Reason::*;
        for (r, bad) in [
            (None, false),
            (Sha, true),
            (Header, true),
            (Segment, true),
            (Erased, true),
            (Attempts, true),
            (Flash, false),
        ] {
            assert_eq!(r.marks_bad(), bad, "{r:?}");
            assert_eq!(Reason::from_u8(r as u8), Some(r));
        }
        assert!(!Unconfirmed.marks_bad());
        assert!(!CrashLoop.marks_bad());
        assert_eq!((Flash as u8, Unconfirmed as u8, CrashLoop as u8, Reason::from_u8(9)), (6, 7, 8, Option::None));
        let mut b = rec(1, 0, State::Bad, State::Empty);
        b.slots[0].bad_reason = Attempts;
        assert_eq!(Record::parse(&b.to_bytes()), Some(b), "a stored ATTEMPTS still parses");
    }

    /// Solve for the 4 bytes at `at` that make the CRC over 0..CRC_END equal `target` (the CRC is affine over GF(2)).
    fn forge_crc(b: &mut [u8; RECORD_LEN], at: usize, target: u32) {
        let crc = |b: &[u8; RECORD_LEN]| crc32_le(u32::MAX, &b[..CRC_END]);
        b[at..at + 4].fill(0);
        let c0 = crc(b);
        // columns: the CRC change of each of the 32 bits, then Gauss-Jordan elimination
        let mut rows: std::vec::Vec<(u32, u32)> = (0..32)
            .map(|k| {
                let mut t = *b;
                t[at + k / 8] ^= 1 << (k % 8);
                (crc(&t) ^ c0, 1u32 << k)
            })
            .collect();
        let mut want = target ^ c0;
        let mut x = 0u32;
        for bit in 0..32 {
            let Some(p) = rows.iter().position(|r| r.0 >> bit & 1 == 1) else { continue };
            let piv = rows.swap_remove(p);
            for r in rows.iter_mut().filter(|r| r.0 >> bit & 1 == 1) {
                *r = (r.0 ^ piv.0, r.1 ^ piv.1);
            }
            if want >> bit & 1 == 1 {
                want ^= piv.0;
                x ^= piv.1;
            }
        }
        assert_eq!(want, 0, "the 4 bytes span the CRC space");
        b[at..at + 4].copy_from_slice(&x.to_le_bytes());
        assert_eq!(crc(b), target);
    }

    /// #665: an erased CRC field (0xFFFF_FFFF) never parses, even over fields whose CRC happens to be that value, so a
    /// record whose CRC program has not started is always refused.
    #[test]
    fn an_erased_crc_field_is_refused_even_when_it_matches() {
        let mut b = rec(3, 0, State::Good, State::Trial).to_bytes();
        forge_crc(&mut b, 28, u32::MAX); // slot 1's sha8 bytes carry the forge
        b[CRC_END..CRC_END + 4].fill(0xFF);
        assert_eq!(Record::parse(&b), None);
        // the same forge to another value parses: the refusal is about the erased value only
        forge_crc(&mut b, 28, 0x1234_5678);
        b[CRC_END..CRC_END + 4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert!(Record::parse(&b).is_some());
    }

    proptest! {
        #[test]
        fn parse_never_panics(v in proptest::collection::vec(any::<u8>(), RECORD_LEN)) {
            let b: [u8; RECORD_LEN] = v.try_into().unwrap();
            let _ = Record::parse(&b);
            let _ = next_attempt(&b);
        }
    }
}
