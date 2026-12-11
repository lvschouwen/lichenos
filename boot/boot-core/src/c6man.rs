//! The C6 manifest (#734, main's decision 2026-12-11): what a P4 kernel slot expects on its paired C6 slot. No C6
//! image sits on the P4; the slot carries this record instead, inside its kernel image (so the image's SHA-256 covers
//! it), and the P4's C6 manager verifies C6 slot i against it through the C6's ROM loader (MD5 of the stage and of the
//! kernel in slot i) before it flips the selector to slot i. Pure, shared by the packer (`lichen-bench c6img
//! manifest`), the P4 kernel and the updater (#640).
//!
//! Layout, little-endian, `LEN` bytes:
//!
//! | off | size | field |
//! |---|---|---|
//! | 0 | 4 | magic `LC6M` |
//! | 4 | 1 | version (1) |
//! | 5 | 1 | link major the C6 kernel speaks |
//! | 6 | 2 | reserved, 0 |
//! | 8 | 4 | fw_id (the C6 kernel's build id: its ID line's `fw=`, its HELLO build_id) |
//! | 12 | 24 | the stage: length, CRC-32 (`crc32_le`), MD5 (what the ROM's SPI_FLASH_MD5 gives for C6 0..length) |
//! | 36 | 24 | the kernel: length, CRC-32, MD5 (slot-relative: the same image in either C6 slot) |
//! | 60 | 4 | CRC-32 over bytes 0..60 |
use crate::crc::crc32_le;

pub const LEN: usize = 64;
pub const MAGIC: u32 = 0x4D36_434C; // "LC6M" little-endian
pub const VERSION: u8 = 1;

/// One image as the ROM sees it on the C6's flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Image {
    pub len: u32,
    pub crc32: u32,
    pub md5: [u8; 16],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Manifest {
    pub fw_id: u32,
    pub link_major: u8,
    pub stage: Image,
    pub kernel: Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestError {
    /// No manifest: a build without one embeds zeros (the manager then only releases and reports).
    Absent,
    Version,
    Crc,
    /// A length of 0, not whole words, or over its C6 region (the stage's 32 KiB, a kernel slot).
    Length,
}

fn put_image(b: &mut [u8], i: &Image) {
    b[0..4].copy_from_slice(&i.len.to_le_bytes());
    b[4..8].copy_from_slice(&i.crc32.to_le_bytes());
    b[8..24].copy_from_slice(&i.md5);
}

fn get_image(b: &[u8]) -> Image {
    let mut md5 = [0u8; 16];
    md5.copy_from_slice(&b[8..24]);
    Image {
        len: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        crc32: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        md5,
    }
}

impl Manifest {
    pub fn encode(&self) -> [u8; LEN] {
        let mut b = [0u8; LEN];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4] = VERSION;
        b[5] = self.link_major;
        b[8..12].copy_from_slice(&self.fw_id.to_le_bytes());
        put_image(&mut b[12..36], &self.stage);
        put_image(&mut b[36..60], &self.kernel);
        let crc = crc32_le(0, &b[..60]);
        b[60..64].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Manifest, ManifestError> {
        if b.len() < LEN || u32::from_le_bytes([b[0], b[1], b[2], b[3]]) != MAGIC {
            return Err(ManifestError::Absent);
        }
        if u32::from_le_bytes([b[60], b[61], b[62], b[63]]) != crc32_le(0, &b[..60]) {
            return Err(ManifestError::Crc);
        }
        if b[4] != VERSION || b[6] != 0 || b[7] != 0 {
            return Err(ManifestError::Version);
        }
        let m = Manifest {
            fw_id: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            link_major: b[5],
            stage: get_image(&b[12..36]),
            kernel: get_image(&b[36..60]),
        };
        let fits = |i: &Image, room: u32| i.len != 0 && i.len.is_multiple_of(4) && i.len <= room;
        if !fits(&m.stage, crate::c6::STAGE_SLOT) || !fits(&m.kernel, crate::c6sel::SLOT_LEN) {
            return Err(ManifestError::Length);
        }
        Ok(m)
    }
}

/// The manifest another P4 slot carries (#734: an install into the C6 slot it pairs with must be exactly its image),
/// found by scanning that slot's image, which holds it as 64 plain bytes somewhere in its read-only data: no other
/// locator exists. The caller scans only an image whose SHA-256 verified, fed in order, in chunks of any size. A
/// candidate counts only when it decodes (magic, version and CRC over 60 bytes), each position once; the result is the
/// one manifest found, `None` for none and `Ambiguous` for two or more (even equal ones: no guess which one the
/// kernel reads).
#[derive(Debug, Clone)]
pub struct Scan {
    tail: [u8; LEN - 1],
    tail_len: usize,
    found: Option<Manifest>,
    count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    None,
    One(Manifest),
    Ambiguous,
}

impl Scan {
    pub const fn new() -> Scan {
        Scan { tail: [0; LEN - 1], tail_len: 0, found: None, count: 0 }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        // a manifest across the chunk boundary: the last 63 bytes before it with the first 63 of this one
        let mut seam = [0u8; 2 * (LEN - 1)];
        let head = chunk.len().min(LEN - 1);
        seam[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
        seam[self.tail_len..self.tail_len + head].copy_from_slice(&chunk[..head]);
        // only candidates that start in the old tail: one wholly in this chunk is the chunk's own
        self.look(&seam[..self.tail_len + head], self.tail_len);
        self.look(chunk, chunk.len());
        // the new tail: the last 63 bytes of the seam and the chunk together
        let keep = (self.tail_len + chunk.len()).min(LEN - 1);
        let mut t = [0u8; LEN - 1];
        let from_chunk = keep.min(chunk.len());
        let from_tail = keep - from_chunk;
        t[..from_tail].copy_from_slice(&self.tail[self.tail_len - from_tail..self.tail_len]);
        t[from_tail..keep].copy_from_slice(&chunk[chunk.len() - from_chunk..]);
        (self.tail, self.tail_len) = (t, keep);
    }

    /// The candidates of `b` that start before `starts`.
    fn look(&mut self, b: &[u8], starts: usize) {
        let magic = MAGIC.to_le_bytes();
        for i in 0..b.len().saturating_sub(LEN - 1).min(starts) {
            if b[i..i + 4] != magic {
                continue;
            }
            if let Ok(m) = Manifest::decode(&b[i..i + LEN]) {
                self.found = Some(m);
                self.count = self.count.saturating_add(1);
            }
        }
    }

    pub fn result(&self) -> Found {
        match (self.count, self.found) {
            (1, Some(m)) => Found::One(m),
            (0, _) | (_, None) => Found::None,
            _ => Found::Ambiguous,
        }
    }
}

/// Why another slot gave no manifest to trust (`find_verified`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindError {
    /// The slot's image did not verify (header, checksum, SHA-256) or could not be read: nothing in it is trusted.
    Image,
    /// It verified and holds no manifest.
    None,
    /// It verified and holds more than one.
    Ambiguous,
}

/// The C6 manifest of the P4 kernel image at flash `base` (at most `max_len` bytes): the image's SHA-256 is verified
/// first (as the stage checks it before a boot, `image::verify`), then the whole verified image, `image_len` bytes, is
/// scanned, and exactly one manifest must be in it (#734 decision: never a manifest from unverified bytes, never the
/// first of several; this gate must not fail open). `tick` runs once per chunk read.
#[cfg(feature = "loader")]
pub fn find_verified<F: crate::flash::FlashRead>(
    flash: &mut F,
    base: u32,
    max_len: u32,
    tick: &mut dyn FnMut(),
) -> Result<Manifest, FindError> {
    use crate::image::{verify, VerifyOpts, CHIP_ID_ESP32P4};
    let opts = VerifyOpts { chip_id: CHIP_ID_ESP32P4, require_hash: true };
    let v = verify(flash, base, max_len, opts, tick).map_err(|_| FindError::Image)?;
    let mut scan = Scan::new();
    let mut buf = [0u8; 256];
    let mut at = 0;
    while at < v.image_len {
        let n = (v.image_len - at).min(buf.len() as u32) as usize;
        flash.read(base + at, &mut buf[..n]).map_err(|_| FindError::Image)?;
        scan.feed(&buf[..n]);
        at += n as u32;
        tick();
    }
    match scan.result() {
        Found::One(m) => Ok(m),
        Found::None => Err(FindError::None),
        Found::Ambiguous => Err(FindError::Ambiguous),
    }
}

impl Default for Scan {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(image: &[u8], chunk: usize) -> Found {
        let mut s = Scan::new();
        for c in image.chunks(chunk) {
            s.feed(c);
        }
        s.result()
    }

    /// #734 (a gate that must not fail open): exactly one CRC-valid manifest, counted once whatever the chunking,
    /// even across a chunk boundary; none, or two (equal or not), is no manifest to install against.
    #[test]
    fn a_scan_finds_exactly_one_manifest_in_any_chunking_and_refuses_zero_or_two() {
        extern crate std;
        let m = sample().encode();
        let mut image = std::vec![0xA5u8; 20_000];
        image[7_000..7_064].copy_from_slice(&m);
        // a stray magic with nothing valid after it, and a corrupt copy: not candidates
        image[100..104].copy_from_slice(&MAGIC.to_le_bytes());
        let mut bad = m;
        bad[30] ^= 1;
        image[11_000..11_064].copy_from_slice(&bad);
        for chunk in [1, 7, 63, 64, 65, 1000, 7_001, 7_030, 20_000] {
            assert_eq!(scan(&image, chunk), Found::One(sample()), "chunk {chunk}");
        }
        let mut two = image.clone();
        two[15_001..15_065].copy_from_slice(&m);
        let mut other = sample();
        other.fw_id ^= 1;
        let mut differ = image.clone();
        differ[12_000..12_064].copy_from_slice(&other.encode());
        for chunk in [1, 63, 64, 4096, 20_000] {
            assert_eq!(scan(&two, chunk), Found::Ambiguous, "an equal copy, chunk {chunk}");
            assert_eq!(scan(&differ, chunk), Found::Ambiguous, "another manifest, chunk {chunk}");
        }
        assert_eq!(scan(&[0xA5; 5000], 512), Found::None);
    }

    /// #734 decision: a manifest is trusted only from an image whose SHA-256 verified, and the scan covers the whole
    /// verified image (a manifest near its end, past any fixed bound, is found; one past the image's end is not).
    #[cfg(feature = "loader")]
    #[test]
    fn a_manifest_is_taken_only_from_a_verified_image_and_from_all_of_it() {
        extern crate std;
        use crate::testutil::{build_image, VecFlash};
        let m = sample().encode();
        let image = |at: usize, copies: usize| {
            let mut rodata = std::vec![0x11u8; 700_000];
            for c in 0..copies {
                rodata[at + c * 100..at + c * 100 + LEN].copy_from_slice(&m);
            }
            build_image(0x4FF0_0000, &[(0x4FF0_0000, rodata)], true)
        };
        let find =
            |img: std::vec::Vec<u8>| find_verified(&mut VecFlash::at(0x61_0000, img), 0x61_0000, 0x60_0000, &mut || {});
        assert_eq!(find(image(699_000, 1)), Ok(sample()), "near the end of a 700 KB image");
        assert_eq!(find(image(10, 2)), Err(FindError::Ambiguous));
        assert_eq!(find(build_image(0x4FF0_0000, &[(0x4FF0_0000, std::vec![0; 4096])], true)), Err(FindError::None));
        // one flipped byte anywhere in the image: its manifest is not trusted, valid as it is
        let mut bad = image(500, 1);
        bad[300_000] ^= 1;
        assert_eq!(find(bad), Err(FindError::Image));
        // without its SHA-256 an image is not one to trust
        let mut rodata = std::vec![0x11u8; 4096];
        rodata[8..8 + LEN].copy_from_slice(&m);
        assert_eq!(find(build_image(0x4FF0_0000, &[(0x4FF0_0000, rodata)], false)), Err(FindError::Image));
        // a manifest right after the image (in the slot, not in what verified) is not found
        let mut slot = build_image(0x4FF0_0000, &[(0x4FF0_0000, std::vec![0; 4096])], true);
        slot.extend_from_slice(&m);
        assert_eq!(find(slot), Err(FindError::None));
    }

    fn sample() -> Manifest {
        Manifest {
            fw_id: 0x9a6a_9865,
            link_major: 1,
            stage: Image { len: 16_336, crc32: 0x1111_2222, md5: [3; 16] },
            kernel: Image { len: 543_184, crc32: 0x4444_5555, md5: [6; 16] },
        }
    }

    #[test]
    fn a_manifest_round_trips_and_every_flipped_byte_is_refused() {
        let b = sample().encode();
        assert_eq!(Manifest::decode(&b), Ok(sample()));
        for i in 0..LEN {
            let mut d = b;
            d[i] ^= 0x01;
            assert!(Manifest::decode(&d).is_err(), "byte {i}");
        }
        assert_eq!(Manifest::decode(&[0; LEN]), Err(ManifestError::Absent), "a build without one");
        assert_eq!(Manifest::decode(&b[..LEN - 1]), Err(ManifestError::Absent));
    }

    #[test]
    fn lengths_must_be_words_that_fit_their_c6_region() {
        let reseal = |mut m: Manifest, f: &dyn Fn(&mut Manifest)| {
            f(&mut m);
            Manifest::decode(&m.encode())
        };
        assert_eq!(reseal(sample(), &|m| m.stage.len = 0), Err(ManifestError::Length));
        assert_eq!(reseal(sample(), &|m| m.stage.len = 0x8004), Err(ManifestError::Length), "over the stage's 32 KiB");
        assert_eq!(reseal(sample(), &|m| m.kernel.len = 543_185), Err(ManifestError::Length), "not whole words");
        assert_eq!(reseal(sample(), &|m| m.kernel.len = crate::c6sel::SLOT_LEN + 4), Err(ManifestError::Length));
        assert!(reseal(sample(), &|m| m.kernel.len = crate::c6sel::SLOT_LEN).is_ok());
    }
}
