//! The slot image with a system bundle (#782, ADR-001 section 3): the kernel's ESP image, padded with 0xFF to the bundle
//! offset 0x40000, then the bundle (`tools/sysbundle.py`). The bundle opens with a 4 KiB header block, `LSYB`, a u16
//! version (1), a u16 image count and a u32 total length (the header block and every image), the rest of the block 0xFF.
//! `run`, `recover --image` and `deploy` all write a slot through here.
//!
//! A kernel-only image must not leave an older bundle behind. The kernel starts what its own table names and checks each
//! image's SHA-256, so a stale bundle could only start an identical image; the bench still invalidates it: a kernel-only
//! write is padded with 0xFF through the bundle's header block, so the sector at 0x40000 is erased and the kernel finds
//! no bundle (no services), never a half-old one.

use crate::error::{refused, Result};

/// The bundle's offset inside a kernel slot (ADR-001 Q1).
pub const OFFSET: usize = 0x4_0000;
/// The header block: the first erase-aligned unit of the bundle.
pub const HEADER_LEN: usize = 0x1000;
pub const MAGIC: [u8; 4] = *b"LSYB";
pub const VERSION: u16 = 1;
/// The most images a bundle names (the kernel's table is no longer).
pub const MAX_IMAGES: u16 = 16;

/// What a slot image holds past the kernel.
#[derive(Debug, PartialEq, Eq)]
pub enum Shape {
    KernelOnly,
    Bundled { images: u16, total: usize },
}

/// Parse the bundle header at `OFFSET` of a slot image longer than `OFFSET`.
fn parse(data: &[u8], slot_size: u32) -> Result<Shape> {
    let h = &data[OFFSET..];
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
    if total < HEADER_LEN || total != h.len() {
        return refused(format!("the bundle header says {total} bytes, the slot image holds {} past 0x40000", h.len()));
    }
    if OFFSET as u64 + total as u64 > slot_size as u64 {
        return refused(format!("the bundle ends at {:#x}, past the {slot_size:#x}-byte slot", OFFSET + total));
    }
    if h[12..HEADER_LEN].iter().any(|&b| b != 0xFF) {
        return refused("the bundle header block has bytes past its fields that are not 0xFF");
    }
    Ok(Shape::Bundled { images, total })
}

/// What `data` is, checked against the slot's size. A kernel-only image (at most `OFFSET` bytes) is `KernelOnly`.
pub fn shape(data: &[u8], slot_size: u32) -> Result<Shape> {
    if data.len() <= OFFSET {
        return Ok(Shape::KernelOnly);
    }
    parse(data, slot_size)
}

/// The bytes to write for a slot image: a bundled image as it is; a kernel-only one padded with 0xFF through the
/// bundle's header block, which erases the old header (the invalidation above).
pub fn prepare(data: &[u8], slot_size: u32) -> Result<Vec<u8>> {
    match shape(data, slot_size)? {
        Shape::Bundled { .. } => Ok(data.to_vec()),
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
}
