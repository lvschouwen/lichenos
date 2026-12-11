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
//! | 576..4060 | zero |
//! | 4060..4064 | CRC-32 of bytes 0..4060 |
//! | 4064..4096 | SHA-256 of bytes 0..4064 |
//!
//! A part entry: C6 flash offset, length (a multiple of 4: the ROM path writes and MD5s whole words), offset of its
//! data in the bundle, the CRC-32 of its data, its MD5 (what the C6 ROM's SPI_FLASH_MD5 reports for the written range)
//! and its SHA-256.
//!
//! The data follows the 4 KB header in flash order, each part starting on a `DATA_ALIGN` boundary of the bundle, the
//! gaps 0xFF; the bundle ends with the last part's last byte. The layout is canonical: everything a part entry says
//! about the bundle is derived from the lengths, so a header that disagrees with them is refused.
//!
//! Two integrity levels (review-719 M1): the CRC-32s (`crc::crc32_le`, hash-free) are what the kernel checks, the
//! header in `parse` and each part with kcore's `c6rom::PartCheck` before the C6 is erased; the SHA-256s are the
//! bench's (`verify`), with the caller passing its SHA-256 (the kernel's view of boot-core has no hash crate).
use crate::crc::crc32_le;
use crate::layout;

pub const MAGIC: [u8; 8] = *b"LICHC6IM";
pub const VERSION: u32 = 1;
pub const HEADER_LEN: usize = 4096;
pub const MAX_PARTS: usize = 8;
pub const LABEL_LEN: usize = 40;
const LABEL_AT: usize = 24;
const PARTS_AT: usize = 64;
pub const ENTRY_LEN: usize = 64;
/// The header's SHA-256 sits in its last 32 bytes and covers everything before it, the CRC included.
pub const HASH_AT: usize = HEADER_LEN - 32;
/// The header's CRC-32, just before the SHA-256, covers everything before it.
pub const CRC_AT: usize = HASH_AT - 4;
/// The largest bundle: the bundle area of a P4 kernel slot, where the c6-dev image carries it (#734).
pub const BUNDLE_MAX: u32 = layout::KERNEL_A.size - layout::SLOT_BUNDLE_OFFSET;
/// The C6's flash (the badge's C6 module has 8 MB).
pub const C6_FLASH_SIZE: u32 = 8 * 1024 * 1024;
/// The C6's erase sector: every part starts on one, so no two parts share a sector.
pub const SECTOR: u32 = 0x1000;
/// Where part data starts inside the bundle (a sector, so a part can be erased and rewritten on its own).
pub const DATA_ALIGN: u32 = 0x1000;

const _: () = assert!(PARTS_AT + MAX_PARTS * ENTRY_LEN <= CRC_AT);
const _: () = assert!(LABEL_AT + LABEL_LEN <= PARTS_AT);

/// The SHA-256 the caller supplies (the bench: the sha2 crate).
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
    /// A part's length is not a multiple of 4.
    WordLength,
    /// A part's flash offset is not on a 4 KB sector.
    Unaligned,
    /// A part ends past the C6's 8 MB.
    OutOfRange,
    /// Two parts overlap, or the parts are not in flash order.
    Overlap,
    /// A data offset or the bundle length is not the canonical one the lengths give.
    Length,
    /// The header's CRC-32 does not match.
    HeaderCrc,
    /// The header's SHA-256 does not match.
    HeaderHash,
    /// A part's data does not match its CRC-32.
    PartCrc,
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
    pub crc32: u32,
    pub md5: [u8; 16],
    pub sha256: [u8; 32],
}

impl PartSpec {
    /// The spec of `data` at `flash_offset`: the CRC-32 here, the MD5 and SHA-256 from the caller.
    pub fn of(flash_offset: u32, data: &[u8], md5: [u8; 16], sha256: [u8; 32]) -> PartSpec {
        let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        PartSpec { flash_offset, len, crc32: crc32_le(0, data), md5, sha256 }
    }
}

/// One part of a validated bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub flash_offset: u32,
    pub len: u32,
    /// Where its data starts in the bundle.
    pub data_offset: u32,
    pub crc32: u32,
    pub md5: [u8; 16],
    pub sha256: [u8; 32],
}

const NO_PART: Part = Part { flash_offset: 0, len: 0, data_offset: 0, crc32: 0, md5: [0; 16], sha256: [0; 32] };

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

    /// A Lichen C6 bundle (`lichen-bench c6img pack-lichen`) as the P4's C6 manager uses `c6rec` (#734): the fw_id its
    /// label names, the stage part (at `c6::STAGE_AT`) and the kernel part (at either slot's start; one image runs
    /// from both). The bundle must be exactly that layout (stage, both selector sectors, one kernel), so an IDF bundle
    /// or anything else is never taken for one; the selector parts are left out, the manager writes its own. None
    /// otherwise, or when the label is no build id.
    pub fn lichen(&self) -> Option<(u32, Part, Part)> {
        use crate::c6sel::{RECORD_AT, SLOT_AT};
        let fw_id = core::str::from_utf8(self.label()).ok().map(crate::c6::parse_build_id).filter(|&f| f != 0)?;
        let [stage, r0, r1, kernel] = self.parts() else { return None };
        let layout = stage.flash_offset == crate::c6::STAGE_AT
            && [r0.flash_offset, r1.flash_offset] == RECORD_AT
            && SLOT_AT.contains(&kernel.flash_offset);
        layout.then_some((fw_id, *stage, *kernel))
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
    if !p.len.is_multiple_of(4) {
        return Err(C6ImgError::WordLength);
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

fn read_part(e: &[u8]) -> Part {
    let mut p =
        Part { flash_offset: word(e, 0), len: word(e, 4), data_offset: word(e, 8), crc32: word(e, 12), ..NO_PART };
    p.md5.copy_from_slice(&e[16..32]);
    p.sha256.copy_from_slice(&e[32..64]);
    p
}

/// The fixed fields; returns (part count, bundle length).
fn check_fixed(hdr: &[u8], avail: u32) -> Result<(usize, u32), C6ImgError> {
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
    if word(hdr, 20) != 0 || hdr[PARTS_AT + count * ENTRY_LEN..CRC_AT].iter().any(|&x| x != 0) {
        return Err(C6ImgError::Reserved);
    }
    Ok((count, len))
}

/// Validate a bundle header, hash-free (the kernel's check): every field rule, then the header CRC-32. `avail` is how
/// many bundle bytes the caller has (the file, or the c6img partition), so a header that claims more is refused. A
/// refusal names the first broken rule. The parts' data is not read: check each with `c6rom::PartCheck` (kernel) or
/// the whole bundle with `verify` (bench).
pub fn parse(hdr: &[u8], avail: u32) -> Result<Bundle, C6ImgError> {
    if hdr.len() < HEADER_LEN {
        return Err(C6ImgError::Short);
    }
    let hdr = &hdr[..HEADER_LEN];
    let (count, len) = check_fixed(hdr, avail)?;
    let mut label = [0u8; LABEL_LEN];
    label.copy_from_slice(&hdr[LABEL_AT..LABEL_AT + LABEL_LEN]);
    check_label(&label)?;
    let mut b = Bundle { parts: [NO_PART; MAX_PARTS], count, len, label };
    let mut prev_end = None;
    let mut lens = [0u32; MAX_PARTS];
    for i in 0..count {
        let p = read_part(&hdr[PARTS_AT + i * ENTRY_LEN..PARTS_AT + (i + 1) * ENTRY_LEN]);
        prev_end = Some(check_flash(&p, prev_end)?);
        (b.parts[i], lens[i]) = (p, p.len);
    }
    let mut offs = [0u32; MAX_PARTS];
    let end = data_offsets(&lens[..count], &mut offs).ok_or(C6ImgError::Length)?;
    if end != len || b.parts().iter().zip(offs).any(|(p, o)| p.data_offset != o) {
        return Err(C6ImgError::Length);
    }
    if crc32_le(0, &hdr[..CRC_AT]) != word(hdr, CRC_AT) {
        return Err(C6ImgError::HeaderCrc);
    }
    Ok(b)
}

/// The header's SHA-256 (the bench's check, on top of `parse`).
pub fn check_sha(hdr: &[u8], sha256: Sha256Fn) -> Result<(), C6ImgError> {
    if hdr.len() < HEADER_LEN || sha256(&hdr[..HASH_AT])[..] != hdr[HASH_AT..HEADER_LEN] {
        return Err(C6ImgError::HeaderHash);
    }
    Ok(())
}

/// Build the header for `parts` (in flash order) and `label`. The result passes `parse` and `check_sha`, which it
/// runs before returning, so the packer and the reader cannot disagree.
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
        for (k, w) in [p.flash_offset, p.len, offs[i], p.crc32].iter().enumerate() {
            e[4 * k..4 * k + 4].copy_from_slice(&w.to_le_bytes());
        }
        e[16..32].copy_from_slice(&p.md5);
        e[32..64].copy_from_slice(&p.sha256);
    }
    seal(&mut h, sha256);
    parse(&h, len)?;
    check_sha(&h, sha256)?;
    Ok(h)
}

/// Write the header's CRC-32 and SHA-256.
pub fn seal(h: &mut [u8; HEADER_LEN], sha256: Sha256Fn) {
    let c = crc32_le(0, &h[..CRC_AT]);
    h[CRC_AT..HASH_AT].copy_from_slice(&c.to_le_bytes());
    let d = sha256(&h[..HASH_AT]);
    h[HASH_AT..].copy_from_slice(&d);
}

/// Check a whole bundle in memory (the bench, before it writes one): the header (CRC and SHA-256), the exact length,
/// the gaps (0xFF) and every part's CRC-32, SHA-256 and MD5.
pub fn verify(bundle: &[u8], sha256: Sha256Fn, md5: &dyn Fn(&[u8]) -> [u8; 16]) -> Result<Bundle, C6ImgError> {
    let avail = u32::try_from(bundle.len()).map_err(|_| C6ImgError::TooBig)?;
    let b = parse(bundle, avail)?;
    check_sha(bundle, sha256)?;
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
        if crc32_le(0, data) != p.crc32 {
            return Err(C6ImgError::PartCrc);
        }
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
        PartSpec::of(flash_offset, data, Md5::digest(data), sha(data))
    }

    /// The bundle as the bench packs it: header, then each part at its data offset, gaps 0xFF.
    fn pack(parts: &[(u32, Vec<u8>)], label: &[u8]) -> Vec<u8> {
        let specs: Vec<PartSpec> = parts.iter().map(|(o, d)| spec(*o, d)).collect();
        let h = encode(&specs, label, SHA).unwrap();
        let b = parse(&h, BUNDLE_MAX).unwrap();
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
    fn a_lichen_bundle_gives_its_fw_id_stage_and_kernel_and_nothing_else_does() {
        let parts = |kernel_at: u32| {
            std::vec![
                (0x0, std::vec![1; 4096]),
                (0x8000, std::vec![2; 20]),
                (0x9000, std::vec![0xFF; 4096]),
                (kernel_at, std::vec![4; 8192])
            ]
        };
        for at in crate::c6sel::SLOT_AT {
            let b = parse(&pack(&parts(at), b"0c41ceff"), BUNDLE_MAX).unwrap();
            let (fw, stage, kernel) = b.lichen().unwrap();
            assert_eq!((fw, stage.flash_offset, stage.len), (0x0c41_ceff, 0, 4096));
            assert_eq!((kernel.flash_offset, kernel.len, kernel.data_offset), (at, 8192, b.parts()[3].data_offset));
        }
        let not_a_build = parse(&pack(&parts(0x1_0000), b"recovery"), BUNDLE_MAX).unwrap();
        assert_eq!(not_a_build.lichen(), None, "the label is no build id");
        let no_kernel = parse(&pack(&parts(0x2_0000), b"0c41ceff"), BUNDLE_MAX).unwrap();
        assert_eq!(no_kernel.lichen(), None, "no part at a slot start");
        let idf = parse(&pack(&c6_parts(), b"0c41ceff"), BUNDLE_MAX).unwrap();
        assert_eq!(idf.lichen(), None, "an IDF bundle (partition table, otadata, app) is no Lichen bundle");
        let mut three = parts(0x1_0000);
        three.remove(2);
        assert_eq!(parse(&pack(&three, b"0c41ceff"), BUNDLE_MAX).unwrap().lichen(), None, "a selector sector missing");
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
        let s = |o, l| PartSpec { flash_offset: o, len: l, crc32: 0, md5: [0; 16], sha256: [0; 32] };
        assert_eq!(refuse(&[s(0x0, 0x2000), s(0x1000, 0x10)]), C6ImgError::Overlap);
        assert_eq!(refuse(&[s(0x8000, 0x10), s(0x0, 0x10)]), C6ImgError::Overlap);
        assert_eq!(refuse(&[s(0x800, 0x10)]), C6ImgError::Unaligned);
        assert_eq!(refuse(&[s(C6_FLASH_SIZE - 0x1000, 0x1004)]), C6ImgError::OutOfRange);
        assert_eq!(refuse(&[s(0xFFFF_F000, 0x2000)]), C6ImgError::OutOfRange);
        assert_eq!(refuse(&[s(0, 0)]), C6ImgError::Empty);
        // the ROM path writes whole words (review-719 L1): a part the C6 writer would refuse never parses
        assert_eq!(refuse(&[s(0, 6)]), C6ImgError::WordLength);
        assert_eq!(refuse(&[s(0, 0x1000), s(0x1000, 1_669_010)]), C6ImgError::WordLength);
        assert_eq!(refuse(&[]), C6ImgError::Count);
        assert_eq!(refuse(&[s(0, 4); 9]), C6ImgError::Count);
        // two parts whose data is over the bundle area together
        assert_eq!(refuse(&[s(0, 0x30_0000), s(0x30_0000, 0x30_0000)]), C6ImgError::TooBig);
        assert_eq!(encode(&[s(0, 4)], b"bad label", SHA).unwrap_err(), C6ImgError::Label);
        assert_eq!(encode(&[s(0, 4)], &[b'a'; 41], SHA).unwrap_err(), C6ImgError::Label);
        // adjacent parts are fine
        assert!(encode(&[s(0, 0x1000), s(0x1000, 0x10)], b"", SHA).is_ok());
    }

    /// Change header bytes, re-seal the hash, and parse.
    fn tamper(h: &[u8; HEADER_LEN], f: impl Fn(&mut [u8])) -> Result<Bundle, C6ImgError> {
        let mut t = *h;
        f(&mut t);
        seal(&mut t, SHA);
        parse(&t, BUNDLE_MAX)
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
        // a length off by one word: the bundle length no longer follows (off by one byte is not a word length)
        assert_eq!(tamper(&h, |t| t[at(3, 4)] ^= 4), Err(C6ImgError::Length));
        assert_eq!(tamper(&h, |t| t[at(3, 4)] ^= 1), Err(C6ImgError::WordLength));
        // the bundle length off by one
        assert_eq!(tamper(&h, |t| t[16] ^= 1), Err(C6ImgError::Length));
        assert_eq!(tamper(&h, |t| t[at(5, 0)] = 1), Err(C6ImgError::Reserved));
        assert_eq!(tamper(&h, |t| t[CRC_AT - 1] = 1), Err(C6ImgError::Reserved));
        assert_eq!(tamper(&h, |t| t[20] = 1), Err(C6ImgError::Reserved));
        assert_eq!(tamper(&h, |t| t[8] = 2), Err(C6ImgError::Version));
        assert_eq!(tamper(&h, |t| t[0] = b'X'), Err(C6ImgError::Magic));
        assert_eq!(tamper(&h, |t| t[LABEL_AT + 5] = b'z'), Err(C6ImgError::Label));
        // a bundle longer than the caller has
        assert_eq!(parse(&h, bytes.len() as u32 - 1), Err(C6ImgError::TooBig));
        assert_eq!(parse(&h[..HEADER_LEN - 1], BUNDLE_MAX), Err(C6ImgError::Short));
        // the CRC covers everything before it (a part's CRC and MD5 included), and parse needs no SHA-256
        let mut t = h;
        t[at(2, 20)] ^= 1;
        assert_eq!(parse(&t, BUNDLE_MAX), Err(C6ImgError::HeaderCrc));
        let mut t = h;
        t[at(3, 12)] ^= 1;
        assert_eq!(parse(&t, BUNDLE_MAX), Err(C6ImgError::HeaderCrc));
        // a header with a fresh CRC but a stale SHA-256 passes the kernel's parse and fails the bench's check
        let c = crc32_le(0, &t[..CRC_AT]);
        t[CRC_AT..HASH_AT].copy_from_slice(&c.to_le_bytes());
        assert!(parse(&t, BUNDLE_MAX).is_ok());
        assert_eq!(check_sha(&t, SHA), Err(C6ImgError::HeaderHash));
        assert_eq!(check_sha(&h, SHA), Ok(()));
    }

    #[test]
    fn verify_checks_the_data_and_the_exact_length() {
        let good = pack(&c6_parts(), b"lbl");
        let mut b = good.clone();
        b[0x7000 + 10] ^= 1;
        assert_eq!(verify(&b, SHA, &md5), Err(C6ImgError::PartCrc));
        // the header's CRC-32 of a part is what the kernel's streaming check compares
        let p = parse(&good, BUNDLE_MAX).unwrap().parts()[1];
        assert_eq!(p.crc32, crc32_le(0, &good[0x7000..0x7000 + 3072]));
        assert_ne!(p.crc32, crc32_le(0, &b[0x7000..0x7000 + 3072]));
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

    /// review-719 M1, end to end: a bundle whose header is intact but one part's data is not. The kernel's hash-free
    /// path (parse, then kcore's streaming PartCheck over the part's bundle range) refuses that part, so it never
    /// becomes a Job::Write; the intact parts pass.
    #[test]
    fn a_corrupt_part_under_an_intact_header_fails_the_kernels_check() {
        use lichen_kcore::c6rom::{self, PartCheck, RomError};
        let mut bytes = pack(&c6_parts(), b"lbl");
        bytes[0xA000 + 4000] ^= 0x01; // inside the app part
        let b = parse(&bytes, bytes.len() as u32).unwrap();
        let check = |p: &Part| {
            let mut c = PartCheck::new(c6rom::Part { offset: p.flash_offset, len: p.len, crc32: p.crc32, md5: p.md5 });
            for chunk in bytes[p.data_offset as usize..(p.data_offset + p.len) as usize].chunks(1024) {
                c.update(chunk);
            }
            c.finish().map(|_| ())
        };
        let results: Vec<_> = b.parts().iter().map(check).collect();
        assert_eq!(results, [Ok(()), Ok(()), Ok(()), Err(RomError::PartCrc)]);
    }

    proptest! {
        /// kcore's CRC-32 (the part check) is boot-core's (the format), chained in any split.
        #[test]
        fn kcore_crc32_is_the_formats(data in proptest::collection::vec(any::<u8>(), 0..300), cut in 0usize..300) {
            let cut = cut.min(data.len());
            let chained = lichen_kcore::c6rom::crc32(lichen_kcore::c6rom::crc32(0, &data[..cut]), &data[cut..]);
            prop_assert_eq!(chained, crc32_le(0, &data));
        }
    }

    fn sealed(mut h: Vec<u8>) -> Vec<u8> {
        h.resize(HEADER_LEN, 0);
        let mut a: [u8; HEADER_LEN] = h[..].try_into().unwrap();
        seal(&mut a, SHA);
        a.to_vec()
    }

    proptest! {
        #[test]
        fn random_headers_never_panic(h in proptest::collection::vec(any::<u8>(), 0..HEADER_LEN + 8), avail in any::<u32>()) {
            let _ = parse(&h, avail);
            let _ = check_sha(&h, SHA);
            let _ = parse(&sealed(h), avail);
        }

        /// Random part tables in an otherwise well-formed, correctly hashed header: whatever is accepted has its parts
        /// in range, sector aligned, in order and disjoint, and its data inside the bundle.
        #[test]
        fn an_accepted_header_never_has_a_bad_part(
            parts in proptest::collection::vec((0u32..0x900, any::<bool>(), 0u32..0x2_0000, any::<u32>(), any::<bool>()), 1..=MAX_PARTS),
            canonical in any::<bool>(),
            sorted in any::<bool>(),
            count_off in 0u32..2,
        ) {
            // mostly sector-aligned offsets, sometimes off by half a sector, sometimes sorted: so that both the accepted
            // and the refused side are reached, not just the alignment check
            let mut parts: Vec<(u32, u32, u32)> =
                parts.iter().map(|&(s, j, l, d, w)| (s * SECTOR + if j { 0 } else { 0x800 } * u32::from(s % 7 == 0), if w { l * 4 } else { l }, d)).collect();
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
            if let Ok(b) = parse(&sealed(h), BUNDLE_MAX) {
                let mut prev = 0;
                for p in b.parts() {
                    prop_assert!(p.len > 0 && p.len % 4 == 0 && p.flash_offset % SECTOR == 0);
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
