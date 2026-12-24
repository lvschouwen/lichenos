//! The public release keys in the P4 stage (#886, docs/update-trust.md): a record at a fixed place of the stage's flash
//! that the kernel reads each time it checks an update. The stage itself never looks at it. Neither an app nor an update
//! can write there (the kernel's flash driver covers bootstate, sysdata places and the armed slot): a key comes and goes
//! with a stage written over a cable, and `boot-esp32p4/release-keys.txt` is where the owner fills it in.
//!
//! # Record (`RECORD_LEN` bytes at `FLASH_OFFSET`, little-endian)
//! | off | len | field |
//! |---|---|---|
//! | 0 | 4 | magic `LKEY` |
//! | 4 | 1 | format (1) |
//! | 5 | 1 | filled slots: bit 0 slot 0, bit 1 slot 1 |
//! | 6 | 2 | reserved, 0 |
//! | 8 | 32 | the key of slot 0, zeros when empty |
//! | 40 | 32 | the key of slot 1, zeros when empty |
//! | 72 | 4 | reserved, 0 |
//! | 76 | 4 | CRC-32 (zlib's) of bytes 0..76 |
//!
//! An older stage has code at that place: no magic, so no key, and the kernel refuses every update.
use crate::crc::crc32_le;
use crate::layout::STAGE_OFFSET;

pub const RECORD_LEN: usize = 80;
/// First in the stage's first segment (link.ld): behind the ESP image header (24 bytes) and the segment header (8).
pub const FLASH_OFFSET: u32 = STAGE_OFFSET + 0x20;
const MAGIC: [u8; 4] = *b"LKEY";
const FORMAT: u8 = 1;
const KEYS_AT: usize = 8;
const CRC_AT: usize = RECORD_LEN - 4;
/// The CRC-32 of any bytes followed by their own CRC-32.
const CRC_RESIDUE: u32 = 0x2144_DF1C;

pub type Key = [u8; 32];
/// Slot 0 and slot 1; `None` is an empty slot.
pub type Slots = [Option<Key>; 2];

/// The bytes the stage carries for `slots`.
pub fn record(slots: &Slots) -> [u8; RECORD_LEN] {
    let mut r = [0u8; RECORD_LEN];
    r[..4].copy_from_slice(&MAGIC);
    r[4] = FORMAT;
    for (i, key) in slots.iter().enumerate() {
        if let Some(k) = key {
            r[5] |= 1 << i;
            r[KEYS_AT + 32 * i..][..32].copy_from_slice(k);
        }
    }
    let crc = crc32_le(0, &r[..CRC_AT]);
    r[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
    r
}

/// The keys in a record, `None` for the whole of it when it is damaged: an older stage, erased flash, a misread, another
/// format, one key twice. Whether a key is a usable one is the kernel's check (kcore `updsig::trusted`). It borrows: this
/// runs in the kernel's cold code, where every byte counts.
pub fn parse(r: &[u8; RECORD_LEN]) -> Option<[Option<&Key>; 2]> {
    let filled = r[5];
    if r[..4] != MAGIC || r[4] != FORMAT || filled > 3 || crc32_le(0, r) != CRC_RESIDUE {
        return None;
    }
    let (a, rest) = r[KEYS_AT..].split_first_chunk()?;
    let b = rest.first_chunk()?;
    if filled == 3 && a == b {
        return None;
    }
    Some([(filled & 1 != 0).then_some(a), (filled & 2 != 0).then_some(b)])
}

/// The slots of `release-keys.txt`: a line `slot 0` and a line `slot 1`, each followed by `empty` or by the two lines
/// `release_key.py public` prints. The stage's build script reads it; `tools/check_update_images.py` checks the
/// fingerprints and that the keys can be trusted.
pub fn parse_source(text: &str) -> Result<Slots, &'static str> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    let mut slots: Slots = [None; 2];
    for (name, slot) in ["slot 0", "slot 1"].into_iter().zip(&mut slots) {
        if lines.next() != Some(name) {
            return Err("expected the lines `slot 0` and `slot 1`, in this order");
        }
        let line = lines.next().ok_or("a slot has no content: `empty`, or a public key and its fingerprint")?;
        if line == "empty" {
            continue;
        }
        let hex = line.strip_prefix("public key").ok_or("a slot holds `empty` or `public key <64 hex digits>`")?;
        *slot = Some(hex_key(hex.trim()).ok_or("a public key is 64 hex digits")?);
        if !lines.next().is_some_and(|l| l.starts_with("fingerprint ")) {
            return Err("a public key is followed by its fingerprint line");
        }
    }
    if lines.next().is_some() {
        return Err("there is text after slot 1");
    }
    if slots.contains(&Some([0; 32])) || (slots[0].is_some() && slots[0] == slots[1]) {
        return Err("a key of zeros, or the same key in both slots");
    }
    Ok(slots)
}

fn hex_key(s: &str) -> Option<Key> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut k = [0u8; 32];
    for (i, out) in k.iter_mut().enumerate() {
        *out = digit(b[2 * i])? << 4 | digit(b[2 * i + 1])?;
    }
    Some(k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    // patterns, not keys: this module does not judge a curve point
    const A: Key = [0x11; 32];
    const B: Key = [0x22; 32];

    #[test]
    fn a_record_gives_back_its_slots() {
        for slots in [[None, None], [Some(A), None], [None, Some(B)], [Some(A), Some(B)]] {
            assert_eq!(parse(&record(&slots)).map(|s| s.map(|k| k.copied())), Some(slots));
        }
        assert_eq!(FLASH_OFFSET, 0x2020);
    }

    /// The same record in tools/test_check_update_images.py: the gate reads what this writes.
    #[test]
    fn the_bytes_are_the_ones_the_gate_reads() {
        let r = record(&[Some(A), Some(B)]);
        assert_eq!(r[..8], *b"LKEY\x01\x03\0\0");
        assert_eq!((&r[8..40], &r[40..72], &r[72..76]), (&A[..], &B[..], &[0u8; 4][..]));
        assert_eq!(r[76..], 0x279F_0DFCu32.to_le_bytes());
    }

    #[test]
    fn anything_else_has_no_keys() {
        assert_eq!(parse(&[0xFF; RECORD_LEN]), None, "erased flash");
        assert_eq!(parse(&[0; RECORD_LEN]), None);
        let good = record(&[Some(A), Some(B)]);
        for i in 0..RECORD_LEN * 8 {
            let mut bad = good;
            bad[i / 8] ^= 1 << (i % 8);
            assert_eq!(parse(&bad), None, "bit {i}");
        }
        assert_eq!(parse(&record(&[Some(A), Some(A)])), None, "one key twice");
        // a good CRC over a wrong header: another magic, another format, a third slot
        for (at, v) in [(0, 0u8), (4, 2), (5, 7)] {
            let mut bad = good;
            bad[at] = v;
            let crc = crc32_le(0, &bad[..CRC_AT]);
            bad[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(parse(&bad), None, "byte {at}");
        }
    }

    #[test]
    fn the_owners_file_takes_what_the_tool_prints() {
        let (a, b) = ("11".repeat(32), "22".repeat(32));
        let text = |s0: &str, s1: &str| format!("# keys\n\nslot 0\n{s0}\n\n# next\nslot 1\n{s1}\n");
        let key = |h: &str| format!("public key   {h}\nfingerprint  0000 0000");
        assert_eq!(parse_source(&text("empty", "empty")), Ok([None, None]));
        assert_eq!(parse_source(&text(&key(&a), &key(&b))), Ok([Some(A), Some(B)]));
        assert_eq!(parse_source(&text("empty", &key(&b))), Ok([None, Some(B)]));
        for bad in [
            text(&key(&a), &key(&a)),
            text(&key(&"00".repeat(32)), "empty"),
            text(&key(&a[1..]), "empty"),
            text(&key(&a.replace('1', "g")), "empty"),
            text(&format!("public key {a}"), "empty"),
            text("", "empty"),
            text("empty", "empty\nempty"),
            text("empty", ""),
            "slot 1\nempty\nslot 0\nempty\n".into(),
            "".into(),
        ] {
            assert!(parse_source(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_file_in_the_tree_is_readable() {
        assert!(parse_source(include_str!("../../boot-esp32p4/release-keys.txt")).is_ok());
    }
}
