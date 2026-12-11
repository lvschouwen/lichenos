//! The slot image with a system bundle (#782, ADR-001 section 3): the kernel's ESP image, padded with 0xFF to the bundle
//! offset 0x40000, then the bundle (`tools/sysbundle.py`). The bundle opens with a 4 KiB header block, `LSYB`, a u16
//! version (1), a u16 image count and a u32 total length (the header block and every image), the rest of the block 0xFF.
//! `run`, `recover --image` and `deploy` all write a slot through here.
//!
//! A kernel-only image must not leave an older bundle behind. The kernel starts what its own table names and checks each
//! image's SHA-256, so a stale bundle could only start an identical image; the bench still invalidates it: a kernel-only
//! write is padded with 0xFF through the bundle's header block, so the sector at 0x40000 is erased and the kernel finds
//! no bundle (no services), never a half-old one.
//!
//! A slot-boot profile with cold kernel code (#793, `tools/kcold_pack.py slot`) adds a KCOLD blob at `KCOLD_OFFSET`
//! (0x1BF000, the top of the bundle's room: `sysbundle.BUNDLE_END_MAX`): header `LKCD` and body, hashed. The slot image is
//! then the kernel, the bundle if any, 0xFF up to the blob, the blob (#802). The blob is checked here by the rules of
//! `kcore::kcold::parse` (the bench cannot depend on the kernel crates), the bundle must end where the blob starts and the
//! padding between them must be erased bytes. A kernel image whose `.lichen.kcold` descriptor is not all zero (prod and the
//! sys images since #793: `kernel.bin` is only the ESP image, the cold code lives in the blob) is refused unless the blob at
//! `KCOLD_OFFSET` is the one the descriptor names (`descriptor`, the same check as `kcold_pack.py verify-slot`): a prod
//! `kernel.bin` written to a slot without its blob would fail every cold call, and with services in the table every start,
//! at the next boot. Write `kernel.slot.bin`.

use crate::error::{refused, Result};
use sha2::{Digest, Sha256};

/// The bundle's offset inside a kernel slot (ADR-001 Q1).
pub const OFFSET: usize = 0x4_0000;
/// The header block: the first erase-aligned unit of the bundle.
pub const HEADER_LEN: usize = 0x1000;
pub const MAGIC: [u8; 4] = *b"LSYB";
pub const VERSION: u16 = 1;
/// The most images a bundle names (the kernel's table is no longer).
pub const MAX_IMAGES: u16 = 16;

/// Where the KCOLD blob sits in a kernel slot (kcore `kcold::SLOT_OFFSET`); the bundle's room ends here.
pub const KCOLD_OFFSET: usize = 0x1B_F000;
const BLOB_MAGIC: [u8; 4] = *b"LKCD";
/// The descriptor the kernel image carries (kcore `kcold::DESC_MAGIC`).
const DESC_MAGIC: [u8; 4] = *b"LKCH";
const BLOB_VERSION: u16 = 1;
const BLOB_HEADER: usize = 256;
const BLOB_MAX_ENTRIES: usize = 32;
/// The cold body's most bytes (the KCOLD region, 256 KiB).
const BLOB_BODY_MAX: usize = 256 * 1024;
const BLOB_OFF_SHA: usize = 16;
const BLOB_OFF_TABLE: usize = 48;

/// What a slot image holds past the kernel.
#[derive(Debug, PartialEq, Eq)]
pub enum Shape {
    KernelOnly,
    Bundled {
        images: u16,
        total: usize,
    },
    /// A kernel and a KCOLD blob, no bundle (the sector at 0x40000 stays erased).
    KernelKcold {
        blob: usize,
    },
    /// A kernel, a bundle and a KCOLD blob.
    BundledKcold {
        images: u16,
        total: usize,
        blob: usize,
    },
}

impl Shape {
    /// Whether the ESP image must end before the bundle offset (everything but a plain kernel-only image).
    pub fn past_offset(&self) -> bool {
        !matches!(self, Shape::KernelOnly)
    }
}

/// Check a KCOLD blob the way `kcore::kcold::parse` does: header, entries, length, offsets, SHA-256.
fn check_blob(b: &[u8]) -> Result<()> {
    if b.len() < BLOB_HEADER || b[..4] != BLOB_MAGIC {
        return refused("the KCOLD blob at 0x1BF000 is cut short or has the wrong magic");
    }
    let version = u16::from_le_bytes([b[4], b[5]]);
    let n = u16::from_le_bytes([b[6], b[7]]) as usize;
    let len = u32::from_le_bytes([b[8], b[9], b[10], b[11]]) as usize;
    if version != BLOB_VERSION || n == 0 || n > BLOB_MAX_ENTRIES {
        return refused(format!("the KCOLD blob has version {version} and {n} entries (version 1, 1 to 32)"));
    }
    if b[12..BLOB_OFF_SHA].iter().any(|&x| x != 0) || b[BLOB_OFF_TABLE + 4 * n..BLOB_HEADER].iter().any(|&x| x != 0) {
        return refused("the KCOLD blob header has reserved bytes that are not zero");
    }
    if len == 0 || len > BLOB_BODY_MAX || b.len() != BLOB_HEADER + len {
        return refused(format!(
            "the KCOLD blob says a {len}-byte body, the image holds {} past its header",
            b.len() - BLOB_HEADER
        ));
    }
    for i in 0..n {
        let o = BLOB_OFF_TABLE + 4 * i;
        let e = u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as usize;
        // u32::MAX: an id this image has no cold function for (kcore `kcold::ABSENT`)
        if e != u32::MAX as usize && (e >= len || !e.is_multiple_of(2)) {
            return refused(format!("the KCOLD blob entry {i} ({e:#x}) is outside the body or odd"));
        }
    }
    let mut h = Sha256::new();
    h.update(&b[..BLOB_OFF_SHA]);
    h.update([0u8; 32]);
    h.update(&b[BLOB_OFF_SHA + 32..BLOB_HEADER]);
    h.update(&b[BLOB_HEADER..]);
    if h.finalize().as_slice() != &b[BLOB_OFF_SHA..BLOB_OFF_SHA + 32] {
        return refused("the KCOLD blob's SHA-256 does not match its bytes");
    }
    Ok(())
}

/// A slot image with a blob at `KCOLD_OFFSET` (the caller saw the magic there).
fn parse_kcold(data: &[u8], slot_size: u32) -> Result<Shape> {
    let blob = &data[KCOLD_OFFSET..];
    check_blob(blob)?;
    if data.len() as u64 > slot_size as u64 {
        return refused(format!("the KCOLD blob ends at {:#x}, past the {slot_size:#x}-byte slot", data.len()));
    }
    let mid = &data[OFFSET..KCOLD_OFFSET];
    if mid[..HEADER_LEN].iter().all(|&b| b == 0xFF) {
        if mid.iter().any(|&b| b != 0xFF) {
            return refused(
                "bytes between the kernel and the KCOLD blob that are not erased, and no bundle header at 0x40000",
            );
        }
        return Ok(Shape::KernelKcold { blob: blob.len() });
    }
    // the header is read with the blob behind it, so a bundle that runs over the blob is named as that, not as short
    let (images, total) = header(&data[OFFSET..])?;
    if OFFSET + total > KCOLD_OFFSET {
        return refused(format!(
            "the bundle ends at {:#x}, past {KCOLD_OFFSET:#x} where the KCOLD blob starts",
            OFFSET + total
        ));
    }
    if mid[total..].iter().any(|&b| b != 0xFF) {
        return refused("bytes between the bundle and the KCOLD blob that are not erased");
    }
    Ok(Shape::BundledKcold { images, total, blob: blob.len() })
}

/// The bundle header fields of `h` (the slot image from `OFFSET`): images and total length, validated.
fn header(h: &[u8]) -> Result<(u16, usize)> {
    if h.len() < HEADER_LEN || h[..4] != MAGIC {
        return refused(
            "the slot image runs past 0x40000 but holds no bundle header there (a kernel over the bundle offset?)",
        );
    }
    let version = u16::from_le_bytes([h[4], h[5]]);
    let images = u16::from_le_bytes([h[6], h[7]]);
    let total = u32::from_le_bytes([h[8], h[9], h[10], h[11]]) as usize;
    if version != VERSION {
        return refused(format!("bundle version {version}, this bench takes {VERSION}"));
    }
    if images == 0 || images > MAX_IMAGES {
        return refused(format!("the bundle names {images} images (1 to {MAX_IMAGES})"));
    }
    if total < HEADER_LEN || total > h.len() {
        return refused(format!("the bundle header says {total} bytes, the slot image holds {} past 0x40000", h.len()));
    }
    if h[12..HEADER_LEN].iter().any(|&b| b != 0xFF) {
        return refused("the bundle header block has bytes past its fields that are not 0xFF");
    }
    Ok((images, total))
}

/// Parse the bundle header at `OFFSET` of a slot image longer than `OFFSET` (no blob: the bundle runs to the end).
fn parse(data: &[u8], slot_size: u32) -> Result<Shape> {
    let h = &data[OFFSET..];
    let (images, total) = header(h)?;
    if total != h.len() {
        return refused(format!("the bundle header says {total} bytes, the slot image holds {} past 0x40000", h.len()));
    }
    if OFFSET as u64 + total as u64 > slot_size as u64 {
        return refused(format!("the bundle ends at {:#x}, past the {slot_size:#x}-byte slot", OFFSET + total));
    }
    Ok(Shape::Bundled { images, total })
}

/// The image's KCOLD descriptor (48 bytes: `LKCH`, the blob's length, two zero words, the blob's SHA-256) if it carries one:
/// searched in the ESP image part, the bytes before the bundle offset. All-zero descriptors have no magic and are not found.
fn descriptor(data: &[u8]) -> Option<(usize, [u8; 32])> {
    let esp = &data[..data.len().min(OFFSET)];
    esp.windows(48).find_map(|w| {
        let word = |o: usize| u32::from_le_bytes([w[o], w[o + 1], w[o + 2], w[o + 3]]);
        let len = word(4) as usize;
        let ok = w[..4] == DESC_MAGIC
            && word(8) == 0
            && word(12) == 0
            && (BLOB_HEADER + 1..=BLOB_HEADER + BLOB_BODY_MAX).contains(&len);
        ok.then(|| (len, <[u8; 32]>::try_from(&w[16..48]).unwrap()))
    })
}

/// A kernel image that names a KCOLD blob must carry exactly that blob at `KCOLD_OFFSET`.
fn check_descriptor(data: &[u8]) -> Result<()> {
    let Some((len, sha)) = descriptor(data) else { return Ok(()) };
    let blob = data.get(KCOLD_OFFSET..).unwrap_or(&[]);
    if blob.is_empty() {
        return refused(
            "the kernel image names a KCOLD blob (its .lichen.kcold descriptor is set) but the file has none: write the \
             kernel's .slot.bin, not its .bin",
        );
    }
    if blob.len() != len || Sha256::digest(blob).as_slice() != sha {
        return refused(
            "the KCOLD blob at 0x1BF000 is not the one the kernel image's descriptor names (a blob of another build?)",
        );
    }
    Ok(())
}

/// What `data` is, checked against the slot's size. A kernel-only image (at most `OFFSET` bytes) is `KernelOnly`.
pub fn shape(data: &[u8], slot_size: u32) -> Result<Shape> {
    check_descriptor(data)?;
    if data.len() <= OFFSET {
        return Ok(Shape::KernelOnly);
    }
    if data.get(KCOLD_OFFSET..KCOLD_OFFSET + 4) == Some(&BLOB_MAGIC[..]) {
        return parse_kcold(data, slot_size);
    }
    parse(data, slot_size)
}

/// The bytes to write for a slot image: a bundled image as it is; a kernel-only one padded with 0xFF through the
/// bundle's header block, which erases the old header (the invalidation above).
pub fn prepare(data: &[u8], slot_size: u32) -> Result<Vec<u8>> {
    match shape(data, slot_size)? {
        Shape::Bundled { .. } | Shape::BundledKcold { .. } | Shape::KernelKcold { .. } => Ok(data.to_vec()),
        Shape::KernelOnly => {
            let mut v = data.to_vec();
            v.resize(OFFSET + HEADER_LEN, 0xFF);
            Ok(v)
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const SLOT: u32 = 0x20_0000;

    /// A slot image: `kernel` bytes, 0xFF to the offset, then a bundle of `images` blocks of 0x1000 bytes.
    pub fn bundled(kernel: usize, images: u16) -> Vec<u8> {
        with_bundle(&vec![0xE9; kernel], images)
    }

    /// `kernel` as it is, then a bundle of `images` blocks.
    pub fn with_bundle(kernel: &[u8], images: u16) -> Vec<u8> {
        sized(kernel, images, 0x1000)
    }

    /// The same with `block` bytes per image.
    pub fn sized(kernel: &[u8], images: u16, block: usize) -> Vec<u8> {
        let mut v = kernel.to_vec();
        v.resize(OFFSET, 0xFF);
        let total = HEADER_LEN + images as usize * block;
        let mut h = vec![0xFF; HEADER_LEN];
        h[..4].copy_from_slice(&MAGIC);
        h[4..6].copy_from_slice(&VERSION.to_le_bytes());
        h[6..8].copy_from_slice(&images.to_le_bytes());
        h[8..12].copy_from_slice(&(total as u32).to_le_bytes());
        v.extend(h);
        v.extend(vec![0x5A; images as usize * block]);
        v
    }

    #[test]
    fn a_kernel_only_image_is_padded_through_the_header_block() {
        let p = prepare(&[0xE9; 100], SLOT).unwrap();
        assert_eq!(p.len(), OFFSET + HEADER_LEN);
        assert_eq!(&p[..100], &[0xE9; 100][..]);
        assert!(p[100..].iter().all(|&b| b == 0xFF), "everything after the kernel is erased bytes");
        // exactly at the offset: still kernel-only
        assert_eq!(shape(&vec![0; OFFSET], SLOT).unwrap(), Shape::KernelOnly);
    }

    #[test]
    fn the_header_is_the_one_tools_sysbundle_py_writes() {
        // tools/test_sysbundle.py holds the same bytes: LSYB, version 1, 2 images, total 0x3000
        let d = bundled(300, 2);
        let total = (HEADER_LEN + 0x2000) as u32;
        assert_eq!(total, 0x3000);
        assert_eq!(&d[OFFSET..OFFSET + 12], &[0x4c, 0x53, 0x59, 0x42, 1, 0, 2, 0, 0x00, 0x30, 0, 0]);
    }

    #[test]
    fn a_bundled_image_is_written_as_it_is() {
        let d = bundled(300, 2);
        assert_eq!(shape(&d, SLOT).unwrap(), Shape::Bundled { images: 2, total: HEADER_LEN + 0x2000 });
        assert_eq!(prepare(&d, SLOT).unwrap(), d);
    }

    #[test]
    fn a_bundle_past_the_slot_is_refused() {
        let d = bundled(300, 2);
        let end = d.len() as u32;
        assert!(shape(&d, end).is_ok(), "ends exactly at the slot's end");
        assert!(shape(&d, end - 1).is_err());
    }

    #[test]
    fn a_damaged_header_is_refused() {
        let ok = bundled(300, 1);
        let mut m = ok.clone();
        m[OFFSET] ^= 1; // magic
        assert!(shape(&m, SLOT).is_err());
        let mut m = ok.clone();
        m[OFFSET + 4] = 2; // version
        assert!(shape(&m, SLOT).is_err());
        let mut m = ok.clone();
        m[OFFSET + 6] = 0; // no images
        assert!(shape(&m, SLOT).is_err());
        let mut m = ok.clone();
        m[OFFSET + 8] ^= 1; // length differs from what the file holds
        assert!(shape(&m, SLOT).is_err());
        let mut m = ok.clone();
        m[OFFSET + 100] = 0; // junk in the block
        assert!(shape(&m, SLOT).is_err());
        let mut m = ok;
        m.truncate(OFFSET + 5); // a header cut short
        assert!(shape(&m, SLOT).is_err());
    }

    #[test]
    fn an_image_past_the_offset_without_a_bundle_is_a_kernel_over_it() {
        assert!(shape(&vec![0xE9; OFFSET + 1], SLOT).is_err());
    }

    /// A KCOLD blob of `body` bytes with one entry at 0, hashed as `tools/kcold_pack.py` does.
    pub fn blob(body: usize) -> Vec<u8> {
        let mut b = vec![0u8; BLOB_HEADER];
        b[..4].copy_from_slice(&BLOB_MAGIC);
        b[4..6].copy_from_slice(&BLOB_VERSION.to_le_bytes());
        b[6..8].copy_from_slice(&1u16.to_le_bytes());
        b[8..12].copy_from_slice(&(body as u32).to_le_bytes());
        b.extend(vec![0x13; body]);
        let mut h = Sha256::new();
        h.update(&b[..BLOB_OFF_SHA]);
        h.update([0u8; 32]);
        h.update(&b[BLOB_OFF_SHA + 32..BLOB_HEADER]);
        h.update(&b[BLOB_HEADER..]);
        let d = h.finalize();
        b[BLOB_OFF_SHA..BLOB_OFF_SHA + 32].copy_from_slice(&d);
        b
    }

    /// kernel, 0xFF up to the blob (what `kcold_pack.py slot` writes), the blob.
    pub fn with_blob(kernel: &[u8], blob: &[u8]) -> Vec<u8> {
        let mut v = kernel.to_vec();
        v.resize(KCOLD_OFFSET, 0xFF);
        v.extend(blob);
        v
    }

    /// kernel, a bundle of `images` 0x1000-byte blocks, 0xFF up to the blob, the blob.
    pub fn bundled_with_blob(kernel: usize, images: u16, blob: &[u8]) -> Vec<u8> {
        with_blob(&bundled(kernel, images), blob)
    }

    #[test]
    fn the_blob_helper_matches_the_python_packers_layout() {
        // tools/kcold_pack.py: 256-byte header (LKCD, version 1, n, body length, sha at 16, table at 48), then the body
        let b = blob(100);
        assert_eq!(b.len(), BLOB_HEADER + 100);
        assert_eq!(&b[..12], &[b'L', b'K', b'C', b'D', 1, 0, 1, 0, 100, 0, 0, 0]);
        assert!(check_blob(&b).is_ok());
        assert_eq!(KCOLD_OFFSET, 0x1BF000, "sysbundle.BUNDLE_END_MAX and kcore kcold::SLOT_OFFSET");
    }

    #[test]
    fn a_kernel_and_a_blob_without_a_bundle_is_accepted() {
        let d = with_blob(&[0xE9; 300], &blob(4096));
        assert_eq!(shape(&d, SLOT).unwrap(), Shape::KernelKcold { blob: BLOB_HEADER + 4096 });
        assert_eq!(prepare(&d, SLOT).unwrap(), d, "written as it is: the sector at 0x40000 is already erased bytes");
        assert!(shape(&d, SLOT).unwrap().past_offset());
        // the blob may end exactly at the slot's end
        assert!(shape(&d, d.len() as u32).is_ok());
    }

    #[test]
    fn a_bundle_and_a_blob_is_accepted_up_to_the_blob_offset() {
        let d = bundled_with_blob(300, 2, &blob(64));
        assert_eq!(
            shape(&d, SLOT).unwrap(),
            Shape::BundledKcold { images: 2, total: HEADER_LEN + 0x2000, blob: BLOB_HEADER + 64 }
        );
        // a bundle that ends exactly at 0x1BF000
        let fill = (KCOLD_OFFSET - OFFSET - HEADER_LEN) / 2;
        let k = vec![0xE9; 300];
        let mut v = k.clone();
        v.resize(OFFSET, 0xFF);
        let total = HEADER_LEN + 2 * fill;
        let mut h = vec![0xFF; HEADER_LEN];
        h[..4].copy_from_slice(&MAGIC);
        h[4..6].copy_from_slice(&VERSION.to_le_bytes());
        h[6..8].copy_from_slice(&2u16.to_le_bytes());
        h[8..12].copy_from_slice(&(total as u32).to_le_bytes());
        v.extend(h);
        v.extend(vec![0x5A; 2 * fill]);
        assert_eq!(v.len(), KCOLD_OFFSET);
        v.extend(blob(64));
        assert!(matches!(shape(&v, SLOT).unwrap(), Shape::BundledKcold { .. }));
    }

    #[test]
    fn a_bundle_growing_past_the_blob_offset_is_refused() {
        // the header says a bundle that runs 0x40 bytes over 0x1BF000, into the blob at 0x1BF000
        let mut d = bundled_with_blob(300, 2, &blob(64));
        let total = (KCOLD_OFFSET - OFFSET + 0x40) as u32;
        d[OFFSET + 8..OFFSET + 12].copy_from_slice(&total.to_le_bytes());
        let e = shape(&d, SLOT).unwrap_err().to_string();
        assert!(e.contains("past 0x1bf000"), "{e}");
    }

    #[test]
    fn a_malformed_blob_region_is_refused() {
        let good = blob(512);
        let ok = |b: &[u8]| shape(&with_blob(&[0xE9; 300], b), SLOT);
        assert!(ok(&good).is_ok());
        assert!(ok(&good[..good.len() - 1]).is_err(), "a byte short of its header's length");
        assert!(ok(&good[..BLOB_HEADER - 1]).is_err(), "a cut header");
        let mut m = good.clone();
        m.push(0);
        assert!(ok(&m).is_err(), "a byte over");
        for (at, what) in
            [(BLOB_OFF_SHA, "hash"), (BLOB_HEADER + 3, "body"), (4, "version"), (12, "reserved"), (200, "table tail")]
        {
            let mut m = good.clone();
            m[at] ^= 1;
            assert!(ok(&m).is_err(), "{what}");
        }
        let mut m = good.clone();
        m[6] = 0; // no entries
        assert!(ok(&m).is_err());
        // an entry outside the body (the hash is recomputed so only the offset is wrong)
        let mut m = blob(512);
        m[BLOB_OFF_TABLE..BLOB_OFF_TABLE + 4].copy_from_slice(&512u32.to_le_bytes());
        assert!(ok(&m).is_err());
        // a blob past the slot
        let d = with_blob(&[0xE9; 300], &good);
        assert!(shape(&d, (d.len() - 1) as u32).is_err());
    }

    #[test]
    fn a_file_cut_inside_the_blob_magic_is_refused_not_a_panic() {
        // 0x1BF001..0x1BF003 bytes: too short to show the magic, so the old (no blob) path judges it: no bundle header there
        for extra in 1..=3 {
            let mut d = with_blob(&[0xE9; 300], &blob(64));
            d.truncate(KCOLD_OFFSET + extra);
            assert!(shape(&d, SLOT).is_err(), "{extra} bytes past 0x1BF000");
        }
    }

    #[test]
    fn stray_bytes_between_the_kernel_and_the_blob_are_refused() {
        let b = blob(64);
        let mut d = with_blob(&[0xE9; 300], &b);
        d[0x100_000] = 0; // no bundle header at 0x40000, junk further up
        assert!(shape(&d, SLOT).is_err());
        let mut d = bundled_with_blob(300, 1, &b);
        d[OFFSET + HEADER_LEN + 0x1000 + 5] = 0x77; // between the bundle's end and the blob
        assert!(shape(&d, SLOT).is_err());
        // a blob after a damaged bundle header is refused too
        let mut d = bundled_with_blob(300, 1, &b);
        d[OFFSET] ^= 1;
        assert!(shape(&d, SLOT).is_err());
    }

    /// A blob written by tools/kcold_pack.py (bench/tests/fixtures/README.md regenerates it).
    const PACKER_BLOB: &[u8] = include_bytes!("../tests/fixtures/kcold-small.blob");

    #[test]
    fn the_real_packers_blob_passes_the_mirror() {
        assert!(check_blob(PACKER_BLOB).is_ok());
        let d = with_blob(&[0xE9; 300], PACKER_BLOB);
        assert_eq!(shape(&d, SLOT).unwrap(), Shape::KernelKcold { blob: PACKER_BLOB.len() });
        let b = bundled_with_blob(300, 2, PACKER_BLOB);
        assert!(matches!(shape(&b, SLOT).unwrap(), Shape::BundledKcold { .. }));
    }

    #[test]
    fn a_flipped_byte_of_the_real_packers_blob_is_refused() {
        // every byte of the header and a spread of the body: the SHA, the header rules or the offsets catch each one
        for at in (0..BLOB_HEADER).chain((BLOB_HEADER..PACKER_BLOB.len()).step_by(37)) {
            let mut m = PACKER_BLOB.to_vec();
            m[at] ^= 1;
            assert!(check_blob(&m).is_err(), "byte {at} flipped");
        }
    }

    /// A kernel image with a patched descriptor for `blob` (what `kcold_pack.py patch` writes), after some code.
    fn kernel_with_desc(blob: &[u8]) -> Vec<u8> {
        let mut k = vec![0xE9; 100];
        k.extend(b"LKCH");
        k.extend((blob.len() as u32).to_le_bytes());
        k.extend([0u8; 8]);
        k.extend(Sha256::digest(blob));
        k.extend(vec![0x13; 40]);
        k
    }

    #[test]
    fn a_kernel_image_that_names_a_kcold_blob_is_refused_without_it() {
        let b = blob(64);
        let k = kernel_with_desc(&b);
        let e = prepare(&k, SLOT).unwrap_err().to_string();
        assert!(e.contains("KCOLD blob") && e.contains(".slot.bin"), "{e}");
        assert_eq!(shape(&with_blob(&k, &b), SLOT).unwrap(), Shape::KernelKcold { blob: b.len() });
    }

    #[test]
    fn a_blob_of_another_build_is_refused() {
        let k = kernel_with_desc(&blob(64));
        assert!(shape(&with_blob(&k, &blob(64)), SLOT).is_ok());
        assert!(shape(&with_blob(&k, &blob(68)), SLOT).is_err(), "another length");
        let mut other = blob(64);
        let last = other.len() - 1;
        other[last] ^= 1;
        assert!(shape(&with_blob(&k, &other), SLOT).is_err(), "the same length, another body");
    }

    #[test]
    fn an_image_without_a_descriptor_is_unaffected() {
        assert_eq!(shape(&[0xE9; 100], SLOT).unwrap(), Shape::KernelOnly);
        let mut zero = vec![0xE9; 100];
        zero.extend([0u8; 48]);
        assert_eq!(shape(&zero, SLOT).unwrap(), Shape::KernelOnly, "an all-zero descriptor names nothing");
    }
}
