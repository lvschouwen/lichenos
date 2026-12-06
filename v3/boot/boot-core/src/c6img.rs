//! The c6img bundle (#719): the C6's flash parts (bootloader, partition table, ota_data, app) packed into the P4's
//! `c6img` partition, so the kernel can restore the C6 through its ROM loader without a host. The bench packs it
//! (`lichen-bench c6img pack`) and writes it with `write-region --force-data`; the kernel reads it back from there.
//!
//! Format (version 1), all numbers little-endian:
//!
//! | bytes | field |
//! |-------|-------|
//! | 0..8 | magic `LICHC6IM` |
//! | 8..12 | format version |
//! | 12..16 | part count, 1..=8 |
//! | 16..20 | bundle length in bytes, header included |
//! | 20..24 | reserved, 0 |
//! | 24..64 | label: the `c6/` build's commit, printable ASCII, zero padded |
//! | 64..576 | 8 part entries of 64 B (unused ones all zero) |
//! | 576..4064 | zero |
//! | 4064..4096 | SHA-256 of bytes 0..4064 |
//!
//! A part entry: C6 flash offset, length, offset of its data in the bundle, a reserved word (0), the MD5 of its data
//! (what the C6 ROM's SPI_FLASH_MD5 reports for the written range) and its SHA-256.
//!
//! The data follows the 4 KB header in flash order, each part starting on a `DATA_ALIGN` boundary of the bundle, the
//! gaps 0xFF; the bundle ends with the last part's last byte. The layout is canonical: everything a part entry says
//! about the bundle is derived from the lengths, so a header that disagrees with them is refused.
//!
//! No hash code in here: the caller passes its SHA-256 (the kernel's view of boot-core has no hash crate, check.sh).
use crate::layout;

pub const MAGIC: [u8; 8] = *b"LICHC6IM";
pub const VERSION: u32 = 1;
pub const HEADER_LEN: usize = 4096;
pub const MAX_PARTS: usize = 8;
pub const LABEL_LEN: usize = 40;
const LABEL_AT: usize = 24;
const PARTS_AT: usize = 64;
pub const ENTRY_LEN: usize = 64;
/// The header's own SHA-256 sits in its last 32 bytes and covers everything before it.
pub const HASH_AT: usize = HEADER_LEN - 32;
/// The largest bundle: the c6img partition.
pub const BUNDLE_MAX: u32 = layout::C6IMG.size;
/// The C6's flash (the badge's C6 module has 8 MB).
pub const C6_FLASH_SIZE: u32 = 8 * 1024 * 1024;
/// The C6's erase sector: every part starts on one, so no two parts share a sector.
pub const SECTOR: u32 = 0x1000;
/// Where part data starts inside the bundle (a sector, so a part can be read from the P4's flash sector by sector).
pub const DATA_ALIGN: u32 = 0x1000;

const _: () = assert!(PARTS_AT + MAX_PARTS * ENTRY_LEN <= HASH_AT);
const _: () = assert!(LABEL_AT + LABEL_LEN <= PARTS_AT);

/// The SHA-256 the caller supplies (the bench: the sha2 crate; the kernel: whatever it has).
pub type Sha256Fn<'a> = &'a dyn Fn(&[u8]) -> [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum C6ImgError {
    /// Fewer than `HEADER_LEN` bytes.
    Short,
    Magic,
    Version,
    /// Part count 0 or over `MAX_PARTS`.
    Count,
    /// The bundle length is over `BUNDLE_MAX`, or over what the caller has.
    TooBig,
    /// The label is not printable ASCII followed by zeros.
    Label,
    /// A reserved field, an unused entry or the padding is not zero.
    Reserved,
    /// A part of length 0.
    Empty,
    /// A part's flash offset is not on a 4 KB sector.
    Unaligned,
    /// A part ends past the C6's 8 MB.
    OutOfRange,
    /// Two parts overlap, or the parts are not in flash order.
    Overlap,
    /// A data offset or the bundle length is not the canonical one the lengths give.
    Length,
    /// The header's SHA-256 does not match.
    HeaderHash,
    /// A part's data does not match its SHA-256.
    PartHash,
    /// A part's data does not match its MD5.
    PartMd5,
}

/// One part as the packer describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartSpec {
    pub flash_offset: u32,
    pub len: u32,
    pub md5: [u8; 16],
    pub sha256: [u8; 32],
}

/// One part of a validated bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub flash_offset: u32,
    pub len: u32,
    /// Where its data starts in the bundle.
    pub data_offset: u32,
    pub md5: [u8; 16],
    pub sha256: [u8; 32],
}

const NO_PART: Part = Part { flash_offset: 0, len: 0, data_offset: 0, md5: [0; 16], sha256: [0; 32] };

/// A validated header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bundle {
    parts: [Part; MAX_PARTS],
    count: usize,
    pub len: u32,
    pub label: [u8; LABEL_LEN],
}

impl Bundle {
    pub fn parts(&self) -> &[Part] {
        &self.parts[..self.count]
    }
    /// The label without its zero padding.
    pub fn label(&self) -> &[u8] {
        let n = self.label.iter().position(|&b| b == 0).unwrap_or(LABEL_LEN);
        &self.label[..n]
    }
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn align_up(v: u32, a: u32) -> Option<u32> {
    v.checked_add(a - 1).map(|x| x / a * a)
}

/// Where each part's data goes, from the lengths alone; `None` when it does not fit a u32.
fn data_offsets(lens: &[u32], out: &mut [u32; MAX_PARTS]) -> Option<u32> {
    let mut at = HEADER_LEN as u32;
    for (i, &len) in lens.iter().enumerate() {
        at = align_up(at, DATA_ALIGN)?;
        out[i] = at;
        at = at.checked_add(len)?;
    }
    Some(at)
}

/// The flash-side rules for one part, and its order against the part before it.
fn check_flash(p: &Part, prev_end: Option<u32>) -> Result<u32, C6ImgError> {
    if p.len == 0 {
        return Err(C6ImgError::Empty);
    }
    if !p.flash_offset.is_multiple_of(SECTOR) {
        return Err(C6ImgError::Unaligned);
    }
    let end = p.flash_offset.checked_add(p.len).ok_or(C6ImgError::OutOfRange)?;
    if end > C6_FLASH_SIZE {
        return Err(C6ImgError::OutOfRange);
    }
    if prev_end.is_some_and(|e| p.flash_offset < e) {
        return Err(C6ImgError::Overlap);
    }
    Ok(end)
}

fn check_label(l: &[u8]) -> Result<(), C6ImgError> {
    let n = l.iter().position(|&b| b == 0).unwrap_or(l.len());
    if !l[..n].iter().all(|b| b.is_ascii_graphic()) || l[n..].iter().any(|&b| b != 0) {
        return Err(C6ImgError::Label);
    }
    Ok(())
}

fn read_part(e: &[u8]) -> Result<Part, C6ImgError> {
    if word(e, 12) != 0 {
        return Err(C6ImgError::Reserved);
    }
    let mut p = Part { flash_offset: word(e, 0), len: word(e, 4), data_offset: word(e, 8), ..NO_PART };
    p.md5.copy_from_slice(&e[16..32]);
    p.sha256.copy_from_slice(&e[32..64]);
    Ok(p)
}

/// Validate a bundle header. `avail` is how many bundle bytes the caller has (the file, or the c6img partition), so
/// a header that claims more is refused. Every check runs before the hash: a refusal names the first broken rule.
pub fn parse(hdr: &[u8], avail: u32, sha256: Sha256Fn) -> Result<Bundle, C6ImgError> {
    if hdr.len() < HEADER_LEN {
        return Err(C6ImgError::Short);
    }
    let hdr = &hdr[..HEADER_LEN];
    if hdr[..8] != MAGIC {
        return Err(C6ImgError::Magic);
    }
    if word(hdr, 8) != VERSION {
        return Err(C6ImgError::Version);
    }
    let count = word(hdr, 12) as usize;
    if count == 0 || count > MAX_PARTS {
        return Err(C6ImgError::Count);
    }
    let len = word(hdr, 16);
    if len > BUNDLE_MAX || len > avail {
        return Err(C6ImgError::TooBig);
    }
    if word(hdr, 20) != 0 {
        return Err(C6ImgError::Reserved);
    }
    let mut label = [0u8; LABEL_LEN];
    label.copy_from_slice(&hdr[LABEL_AT..LABEL_AT + LABEL_LEN]);
    check_label(&label)?;
    let mut b = Bundle { parts: [NO_PART; MAX_PARTS], count, len, label };
    let mut prev_end = None;
    for i in 0..count {
        let p = read_part(&hdr[PARTS_AT + i * ENTRY_LEN..PARTS_AT + (i + 1) * ENTRY_LEN])?;
        prev_end = Some(check_flash(&p, prev_end)?);
        b.parts[i] = p;
    }
    if hdr[PARTS_AT + count * ENTRY_LEN..HASH_AT].iter().any(|&x| x != 0) {
        return Err(C6ImgError::Reserved);
    }
    let mut lens = [0u32; MAX_PARTS];
    for (l, p) in lens.iter_mut().zip(b.parts()) {
        *l = p.len;
    }
    let mut offs = [0u32; MAX_PARTS];
    let end = data_offsets(&lens[..count], &mut offs).ok_or(C6ImgError::Length)?;
    if end != len || b.parts().iter().zip(offs).any(|(p, o)| p.data_offset != o) {
        return Err(C6ImgError::Length);
    }
    if sha256(&hdr[..HASH_AT])[..] != hdr[HASH_AT..] {
        return Err(C6ImgError::HeaderHash);
    }
    Ok(b)
}

/// Build the header for `parts` (in flash order) and `label`. The result passes `parse`, which it runs before
/// returning, so the packer and the reader cannot disagree.
pub fn encode(parts: &[PartSpec], label: &[u8], sha256: Sha256Fn) -> Result<[u8; HEADER_LEN], C6ImgError> {
    if parts.is_empty() || parts.len() > MAX_PARTS {
        return Err(C6ImgError::Count);
    }
    if label.len() > LABEL_LEN {
        return Err(C6ImgError::Label);
    }
    let mut lens = [0u32; MAX_PARTS];
    for (l, p) in lens.iter_mut().zip(parts) {
        *l = p.len;
    }
    let mut offs = [0u32; MAX_PARTS];
    let len = data_offsets(&lens[..parts.len()], &mut offs).ok_or(C6ImgError::TooBig)?;
    let mut h = [0u8; HEADER_LEN];
    h[..8].copy_from_slice(&MAGIC);
    h[8..12].copy_from_slice(&VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&(parts.len() as u32).to_le_bytes());
    h[16..20].copy_from_slice(&len.to_le_bytes());
    h[LABEL_AT..LABEL_AT + label.len()].copy_from_slice(label);
    for (i, p) in parts.iter().enumerate() {
        let e = &mut h[PARTS_AT + i * ENTRY_LEN..PARTS_AT + (i + 1) * ENTRY_LEN];
        e[0..4].copy_from_slice(&p.flash_offset.to_le_bytes());
        e[4..8].copy_from_slice(&p.len.to_le_bytes());
        e[8..12].copy_from_slice(&offs[i].to_le_bytes());
        e[16..32].copy_from_slice(&p.md5);
        e[32..64].copy_from_slice(&p.sha256);
    }
    let d = sha256(&h[..HASH_AT]);
    h[HASH_AT..].copy_from_slice(&d);
    parse(&h, len, sha256)?;
    Ok(h)
}

/// Check a whole bundle in memory (the bench, before it writes one): the header, the exact length, the gaps (0xFF)
/// and every part's SHA-256 and MD5.
pub fn verify(bundle: &[u8], sha256: Sha256Fn, md5: &dyn Fn(&[u8]) -> [u8; 16]) -> Result<Bundle, C6ImgError> {
    let avail = u32::try_from(bundle.len()).map_err(|_| C6ImgError::TooBig)?;
    let b = parse(bundle, avail, sha256)?;
    if b.len != avail {
        return Err(C6ImgError::Length);
    }
    let mut at = HEADER_LEN;
    for p in b.parts() {
        let (start, end) = (p.data_offset as usize, (p.data_offset + p.len) as usize);
        if bundle[at..start].iter().any(|&x| x != 0xFF) {
            return Err(C6ImgError::Reserved);
        }
        let data = &bundle[start..end];
        if sha256(data) != p.sha256 {
            return Err(C6ImgError::PartHash);
        }
        if md5(data) != p.md5 {
            return Err(C6ImgError::PartMd5);
        }
        at = end;
    }
    Ok(b)
}

#[cfg(all(test, feature = "loader"))]
mod tests {
    use super::*;
    use crate::md5::Md5;
    use proptest::prelude::*;
    use sha2::{Digest, Sha256};
    use std::vec::Vec;

    fn sha(d: &[u8]) -> [u8; 32] {
        Sha256::digest(d).into()
    }
    const SHA: Sha256Fn = &sha;

    fn spec(flash_offset: u32, data: &[u8]) -> PartSpec {
        PartSpec { flash_offset, len: data.len() as u32, md5: Md5::digest(data), sha256: sha(data) }
    }

    /// The bundle as the bench packs it: header, then each part at its data offset, gaps 0xFF.
    fn pack(parts: &[(u32, Vec<u8>)], label: &[u8]) -> Vec<u8> {
        let specs: Vec<PartSpec> = parts.iter().map(|(o, d)| spec(*o, d)).collect();
        let h = encode(&specs, label, SHA).unwrap();
        let b = parse(&h, BUNDLE_MAX, SHA).unwrap();
        let mut out = h.to_vec();
        for (p, (_, d)) in b.parts().iter().zip(parts) {
            out.resize(p.data_offset as usize, 0xFF);
            out.extend_from_slice(d);
        }
        out
    }

    fn c6_parts() -> Vec<(u32, Vec<u8>)> {
        std::vec![
            (0x0, std::vec![1; 21472]),
            (0x8000, std::vec![2; 3072]),
            (0xD000, std::vec![3; 8192]),
            (0x10000, std::vec![4; 5000])
        ]
    }

    fn md5(d: &[u8]) -> [u8; 16] {
        Md5::digest(d)
    }

    #[test]
    fn a_packed_bundle_round_trips() {
        let bytes = pack(&c6_parts(), b"fw-1234abcd");
        let b = verify(&bytes, SHA, &md5).unwrap();
        assert_eq!(b.label(), b"fw-1234abcd");
        let offs: Vec<u32> = b.parts().iter().map(|p| p.data_offset).collect();
        // 21472 B rounds up to 0x6000 after the header, then 3072 B to 0x8000, 8192 B to 0xA000
        assert_eq!(offs, [0x1000, 0x7000, 0x8000, 0xA000]);
        assert_eq!(b.len as usize, bytes.len());
        assert_eq!(bytes.len(), 0xA000 + 5000);
        assert_eq!(b.parts()[3].flash_offset, 0x10000);
    }

    /// The C6 restore path skips 64 KB blocks whose ROM MD5 is this constant (kcore's c6rom): pin it to our MD5.
    #[test]
    fn the_erased_block_md5_the_rom_reader_skips() {
        assert_eq!(lichen_kcore::c6rom::ERASED_BLOCK_MD5, Md5::digest(&[0xFF; 0x1_0000]));
    }

    #[test]
    fn todays_c6_build_fits_the_partition() {
        // c6/build on 2026-12-06: bootloader 21,472, table 3,072, ota_data 8,192, app 1,669,008 bytes
        let lens = [21472, 3072, 8192, 1_669_008];
        let mut offs = [0; MAX_PARTS];
        let end = data_offsets(&lens, &mut offs).unwrap();
        assert_eq!(end, 1_709_968);
        assert!(end <= BUNDLE_MAX);
    }

    fn refuse(parts: &[PartSpec]) -> C6ImgError {
        encode(parts, b"x", SHA).unwrap_err()
    }

    #[test]
    fn bad_parts_are_refused() {
        let s = |o, l| PartSpec { flash_offset: o, len: l, md5: [0; 16], sha256: [0; 32] };
        assert_eq!(refuse(&[s(0x0, 0x2000), s(0x1000, 0x10)]), C6ImgError::Overlap);
        assert_eq!(refuse(&[s(0x8000, 0x10), s(0x0, 0x10)]), C6ImgError::Overlap);
        assert_eq!(refuse(&[s(0x800, 0x10)]), C6ImgError::Unaligned);
        assert_eq!(refuse(&[s(C6_FLASH_SIZE - 0x1000, 0x1001)]), C6ImgError::OutOfRange);
        assert_eq!(refuse(&[s(0xFFFF_F000, 0x2000)]), C6ImgError::OutOfRange);
        assert_eq!(refuse(&[s(0, 0)]), C6ImgError::Empty);
        assert_eq!(refuse(&[]), C6ImgError::Count);
        assert_eq!(refuse(&[s(0, 1); 9]), C6ImgError::Count);
        // two parts whose data is over 2 MB together
        assert_eq!(refuse(&[s(0, 0x10_0000), s(0x10_0000, 0x10_0000)]), C6ImgError::TooBig);
        assert_eq!(encode(&[s(0, 1)], b"bad label", SHA).unwrap_err(), C6ImgError::Label);
        assert_eq!(encode(&[s(0, 1)], &[b'a'; 41], SHA).unwrap_err(), C6ImgError::Label);
        // adjacent parts are fine
        assert!(encode(&[s(0, 0x1000), s(0x1000, 0x10)], b"", SHA).is_ok());
    }

    /// Change header bytes, re-seal the hash, and parse.
    fn tamper(h: &[u8; HEADER_LEN], f: impl Fn(&mut [u8])) -> Result<Bundle, C6ImgError> {
        let mut t = *h;
        f(&mut t);
        let d = sha(&t[..HASH_AT]);
        t[HASH_AT..].copy_from_slice(&d);
        parse(&t, BUNDLE_MAX, SHA)
    }

    #[test]
    fn a_header_that_disagrees_with_its_lengths_is_refused() {
        let bytes = pack(&c6_parts(), b"lbl");
        let h: [u8; HEADER_LEN] = bytes[..HEADER_LEN].try_into().unwrap();
        assert!(tamper(&h, |_| {}).is_ok());
        let at = |i: usize, f: usize| PARTS_AT + i * ENTRY_LEN + f;
        // a data offset moved by one sector
        assert_eq!(
            tamper(&h, |t| t[at(1, 8)..at(1, 12)].copy_from_slice(&0x8000u32.to_le_bytes())),
            Err(C6ImgError::Length)
        );
        // a length off by one: the next data offset no longer follows
        assert_eq!(tamper(&h, |t| t[at(3, 4)] ^= 1), Err(C6ImgError::Length));
        // the bundle length off by one
        assert_eq!(tamper(&h, |t| t[16] ^= 1), Err(C6ImgError::Length));
        assert_eq!(tamper(&h, |t| t[at(0, 12)] = 1), Err(C6ImgError::Reserved));
        assert_eq!(tamper(&h, |t| t[at(5, 0)] = 1), Err(C6ImgError::Reserved));
        assert_eq!(tamper(&h, |t| t[HASH_AT - 1] = 1), Err(C6ImgError::Reserved));
        assert_eq!(tamper(&h, |t| t[20] = 1), Err(C6ImgError::Reserved));
        assert_eq!(tamper(&h, |t| t[8] = 2), Err(C6ImgError::Version));
        assert_eq!(tamper(&h, |t| t[0] = b'X'), Err(C6ImgError::Magic));
        assert_eq!(tamper(&h, |t| t[LABEL_AT + 5] = b'z'), Err(C6ImgError::Label));
        // a bundle longer than the caller has
        assert_eq!(parse(&h, bytes.len() as u32 - 1, SHA), Err(C6ImgError::TooBig));
        assert_eq!(parse(&h[..HEADER_LEN - 1], BUNDLE_MAX, SHA), Err(C6ImgError::Short));
        // the hash covers everything before it
        let mut t = h;
        t[at(2, 20)] ^= 1;
        assert_eq!(parse(&t, BUNDLE_MAX, SHA), Err(C6ImgError::HeaderHash));
    }

    #[test]
    fn verify_checks_the_data_and_the_exact_length() {
        let good = pack(&c6_parts(), b"lbl");
        let mut b = good.clone();
        b[0x7000 + 10] ^= 1;
        assert_eq!(verify(&b, SHA, &md5), Err(C6ImgError::PartHash));
        let mut b = good.clone();
        b.push(0xFF);
        assert_eq!(verify(&b, SHA, &md5), Err(C6ImgError::Length));
        let mut b = good.clone();
        b.pop();
        assert_eq!(verify(&b, SHA, &md5), Err(C6ImgError::TooBig));
        let mut b = good.clone();
        b[0x1000 + 21472] = 0; // the gap after the bootloader
        assert_eq!(verify(&b, SHA, &md5), Err(C6ImgError::Reserved));
        let wrong_md5 = |_: &[u8]| [0u8; 16];
        assert_eq!(verify(&good, SHA, &wrong_md5), Err(C6ImgError::PartMd5));
    }

    fn sealed(mut h: Vec<u8>) -> Vec<u8> {
        h.resize(HEADER_LEN, 0);
        let d = sha(&h[..HASH_AT]);
        h[HASH_AT..].copy_from_slice(&d);
        h
    }

    proptest! {
        #[test]
        fn random_headers_never_panic(h in proptest::collection::vec(any::<u8>(), 0..HEADER_LEN + 8), avail in any::<u32>()) {
            let _ = parse(&h, avail, SHA);
            let _ = parse(&sealed(h), avail, SHA);
        }

        /// Random part tables in an otherwise well-formed, correctly hashed header: whatever is accepted has its parts
        /// in range, sector aligned, in order and disjoint, and its data inside the bundle.
        #[test]
        fn an_accepted_header_never_has_a_bad_part(
            parts in proptest::collection::vec((0u32..0x900, any::<bool>(), 0u32..0x8_0000, any::<u32>()), 1..=MAX_PARTS),
            canonical in any::<bool>(),
            sorted in any::<bool>(),
            count_off in 0u32..2,
        ) {
            // mostly sector-aligned offsets, sometimes off by half a sector, sometimes sorted: so that both the accepted
            // and the refused side are reached, not just the alignment check
            let mut parts: Vec<(u32, u32, u32)> =
                parts.iter().map(|&(s, j, l, d)| (s * SECTOR + if j { 0 } else { 0x800 } * u32::from(s % 7 == 0), l, d)).collect();
            if sorted {
                parts.sort();
            }
            let mut h = std::vec![0u8; PARTS_AT];
            h[..8].copy_from_slice(&MAGIC);
            h[8..12].copy_from_slice(&VERSION.to_le_bytes());
            h[12..16].copy_from_slice(&(parts.len() as u32 + count_off).to_le_bytes());
            let lens: Vec<u32> = parts.iter().map(|p| p.1).collect();
            let mut offs = [0u32; MAX_PARTS];
            let end = data_offsets(&lens, &mut offs).unwrap_or(0);
            h[16..20].copy_from_slice(&end.to_le_bytes());
            for (i, (fo, len, doff)) in parts.iter().enumerate() {
                h.extend_from_slice(&fo.to_le_bytes());
                h.extend_from_slice(&len.to_le_bytes());
                h.extend_from_slice(&(if canonical { offs[i] } else { *doff }).to_le_bytes());
                h.extend_from_slice(&[0; 52]);
            }
            if let Ok(b) = parse(&sealed(h), BUNDLE_MAX, SHA) {
                let mut prev = 0;
                for p in b.parts() {
                    prop_assert!(p.len > 0 && p.flash_offset % SECTOR == 0);
                    prop_assert!(p.flash_offset >= prev);
                    prev = p.flash_offset + p.len;
                    prop_assert!(prev <= C6_FLASH_SIZE);
                    prop_assert!(p.data_offset >= HEADER_LEN as u32 && p.data_offset + p.len <= b.len);
                }
                prop_assert!(b.len <= BUNDLE_MAX);
                // no two parts overlap, checked pairwise and independently of the order rule
                for (i, p) in b.parts().iter().enumerate() {
                    for q in &b.parts()[i + 1..] {
                        prop_assert!(p.flash_offset + p.len <= q.flash_offset || q.flash_offset + q.len <= p.flash_offset);
                    }
                }
            }
        }
    }
}
