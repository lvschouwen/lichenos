//! The packer's logic: find the manifest section in an app's ELF and check the blob against the built image.
//!
//! The manifest stays out of the loaded image (the linker script keeps `.lichen.manifest` non-alloc). This tool is the check
//! that it is one the kernel's decoder accepts, names the ABI the image header names, that the image's header length is
//! right, and that the kernel's own loader takes the file (`app::admit`, #756). `app` makes that file from the ELF of a
//! build, with the table that lets the kernel put the app at any free place.
use lichen_abi::manifest::{effective_caps, effective_limits, heap_block, Manifest, Origin, SD_LIMITS};
use lichen_abi::{image_header_len, place_len_ok, ABI_VERSION, IMAGE_MAGIC, PLACE_LEN_ABI};
use lichen_kcore::image::STACK_RESERVE;
use lichen_kcore::palloc::PAGE;

pub mod app;
mod elf;
pub mod package;
mod reloc;

pub const SECTION: &str = ".lichen.manifest";
/// The data place of an image whose header does not name one (before `PLACE_LEN_ABI`).
const PLACE_V1: u32 = 64 * 1024;
/// The image header: magic, abi, entry, heap_start, image_end, and from `PLACE_LEN_ABI` on the place len (u32 each,
/// #749). `_start` is the first thing in `.text`, which follows the header, so the text region starts the header's
/// length below the entry.
pub const HEADER_LEN: u32 = image_header_len(ABI_VERSION, PLACE_LEN_ABI) as u32;

fn u16le(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}
fn u32le(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// The bytes of section `name` of a 32-bit little-endian ELF; None when there is no such section.
pub fn section<'a>(elf: &'a [u8], name: &str) -> Result<Option<&'a [u8]>, String> {
    let Some((_, off, size)) = find(elf, name)? else { return Ok(None) };
    let bytes = off.checked_add(size).and_then(|end| elf.get(off..end));
    bytes.map(Some).ok_or_else(|| "malformed ELF".to_string())
}

/// (address, file offset, size) of section `name`. One without bytes in the file (`.stack`, `.bss`) has a size too.
fn find(elf: &[u8], name: &str) -> Result<Option<(usize, usize, usize)>, String> {
    let bad = || "malformed ELF".to_string();
    if elf.get(..4) != Some(b"\x7fELF") || elf.get(4) != Some(&1) || elf.get(5) != Some(&1) {
        return Err("not a 32-bit little-endian ELF".into());
    }
    let shoff = u32le(elf, 0x20).ok_or_else(bad)?;
    let shentsize = u16le(elf, 0x2E).ok_or_else(bad)?;
    let shnum = u16le(elf, 0x30).ok_or_else(bad)?;
    let shstrndx = u16le(elf, 0x32).ok_or_else(bad)?;
    if shentsize < 40 || shstrndx >= shnum {
        return Err(bad());
    }
    let sh = |i: usize| -> Option<(usize, usize, usize, usize)> {
        let at = shoff.checked_add(i.checked_mul(shentsize)?)?;
        Some((u32le(elf, at)?, u32le(elf, at + 12)?, u32le(elf, at + 16)?, u32le(elf, at + 20)?))
    };
    let (_, _, stroff, strsize) = sh(shstrndx).ok_or_else(bad)?;
    let strtab = stroff.checked_add(strsize).and_then(|end| elf.get(stroff..end)).ok_or_else(bad)?;
    for i in 0..shnum {
        let (n, addr, off, size) = sh(i).ok_or_else(bad)?;
        let nm = strtab.get(n..).ok_or_else(bad)?;
        let end = nm.iter().position(|&c| c == 0).ok_or_else(bad)?;
        if &nm[..end] == name.as_bytes() {
            return Ok(Some((addr, off, size)));
        }
    }
    Ok(None)
}

#[derive(Debug)]
pub struct Packed {
    /// The manifest blob, as the kernel's decoder takes it.
    pub blob: Vec<u8>,
    pub summary: String,
}

/// Whether a heap of `heap_max` bytes that stays in the data place (up to `SD_LIMITS.heap_max`) fits there, above the
/// stack and the static data (#978), in the whole pages the heap grows by. Without this the app would build, and run out of memory long before the number its
/// own manifest names.
fn check_heap(elf: &[u8], heap_max: u32, heap_start: u32, place: u32) -> Result<(), String> {
    if heap_max == 0 || heap_block(heap_max).is_some() {
        return Ok(());
    }
    let (base, _, stack) = find(elf, ".stack")?
        .ok_or("the ELF has no .stack section: build it with this SDK's linker script and `lichen_sdk::entry!`")?;
    let data = (heap_start as usize).checked_sub(base + stack).ok_or("the heap starts inside the stack")?;
    let left = (place as usize).saturating_sub(stack + data + STACK_RESERVE) / PAGE * PAGE;
    if heap_max as usize <= left {
        return Ok(());
    }
    Err(format!(
        "the heap does not fit: the manifest asks for heap_max = {heap_max} bytes, the stack takes {stack} and the static \
         data {data}, and the kernel keeps {STACK_RESERVE}: of the {place} bytes of the data place {left} are left, \
         in whole pages.\n\
         Either ask for a heap of at most {left} bytes, or for a smaller stack: `entry!(main, stack = ...)`; \
         `tools/image_stack.py app <elf>` computes what the app needs.\n\
         Or ask for a heap of more than {} bytes: that one gets a block of its own.",
        SD_LIMITS.heap_max
    ))
}

/// Checks `elf` against `bin` (the flat image `objcopy -O binary` made of it): its manifest, and that the badge's loader
/// takes it and makes that same image.
pub fn pack(elf: &[u8], bin: &[u8]) -> Result<Packed, String> {
    let packed = check(elf, bin)?;
    let (_, image, _) = app::admit(elf)?;
    if image != bin {
        return Err("the flat image is not the one of this ELF".into());
    }
    Ok(packed)
}

fn check(elf: &[u8], bin: &[u8]) -> Result<Packed, String> {
    let blob = section(elf, SECTION)?.ok_or("the ELF has no .lichen.manifest section (use lichen_sdk::manifest!)")?;
    let m = Manifest::decode(blob).map_err(|e| format!("the manifest does not decode: {e:?}"))?;
    let word = |i: usize| u32le(bin, i * 4).map(|v| v as u32).ok_or("the image is shorter than its header");
    if word(0)? != IMAGE_MAGIC {
        return Err("the image does not start with the app magic".into());
    }
    let (abi, entry, end) = (word(1)?, word(2)?, word(4)?);
    m.check_abi(abi).map_err(|_| {
        format!("manifest abi {} does not match the image header's {abi} (kernel ABI {ABI_VERSION})", m.abi)
    })?;
    let header = image_header_len(abi, PLACE_LEN_ABI) as u32;
    let origin = entry.checked_sub(header).ok_or("the entry lies inside the header")?;
    let mut place = PLACE_V1;
    if header > 20 {
        place = word(5)?;
        // The kernel takes 64 KiB << k, k = 0..3 (rev-749 L2: anything else is refused at start, so refuse it here).
        if !place_len_ok(place) || (place as usize) < bin.len() {
            return Err(format!("the header's place len {place:#x} is not 64 KiB << 0..3, or the image does not fit"));
        }
    }
    if origin.checked_add(bin.len() as u32) != Some(end) {
        return Err(format!(
            "the header's image end {end:#x} is not the text start {origin:#x} plus the image length {}",
            bin.len()
        ));
    }
    let sd = effective_limits(&m, Origin::Sd);
    check_heap(elf, sd.heap_max, word(3)?, place)?;
    // the heap block the grant takes (#750), the size the user is shown: all of it is the app's
    let heap = match heap_block(sd.heap_max) {
        Some(b) => format!("{} (block {b})", sd.heap_max),
        None => format!("{} (in place)", sd.heap_max),
    };
    let summary = format!(
        "{} {}: abi {}, image {} bytes at {origin:#x}, manifest {} bytes\n  caps asked {:#x}, an SD app gets {:#x}\n  services {:#x}\n  limits as SD: heap {heap} shm {} handles {} cpu {}\u{2030}",
        m.name,
        m.version,
        m.abi,
        bin.len(),
        blob.len(),
        m.caps,
        effective_caps(m.caps, Origin::Sd),
        m.services,
        sd.shm_max,
        sd.handles,
        sd.cpu_permille,
    );
    Ok(Packed { blob: blob.to_vec(), summary })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lichen_abi::manifest::cap;

    const BLOB: &[u8] = &[1, 2, 3];

    const DATA: u32 = 0x8070_0000;
    const STACK: u32 = 16 * 1024;

    /// A minimal ELF32 with a shstrtab, one data section and a `.stack` of `STACK` bytes at `DATA`.
    fn elf(section_name: &str, data: &[u8]) -> Vec<u8> {
        let strtab = [b"\0".as_slice(), b".shstrtab\0", section_name.as_bytes(), b"\0.stack\0"].concat();
        let name_off = 1 + ".shstrtab\0".len();
        let mut e = vec![0u8; 0x34];
        e[..4].copy_from_slice(b"\x7fELF");
        e[4] = 1;
        e[5] = 1;
        let data_off = e.len();
        e.extend_from_slice(data);
        let str_off = e.len();
        e.extend_from_slice(&strtab);
        while !e.len().is_multiple_of(4) {
            e.push(0);
        }
        let shoff = e.len();
        let sh = |name: usize, off: usize, size: usize| {
            let mut s = vec![0u8; 40];
            s[0..4].copy_from_slice(&(name as u32).to_le_bytes());
            s[16..20].copy_from_slice(&(off as u32).to_le_bytes());
            s[20..24].copy_from_slice(&(size as u32).to_le_bytes());
            s
        };
        e.extend(vec![0u8; 40]); // the null section
        e.extend(sh(name_off, data_off, data.len()));
        let mut stack = sh(strtab.len() - 7, 0, STACK as usize); // no bytes in the file, whatever its size
        stack[12..16].copy_from_slice(&DATA.to_le_bytes());
        e.extend(stack);
        e.extend(sh(1, str_off, strtab.len()));
        e[0x20..0x24].copy_from_slice(&(shoff as u32).to_le_bytes());
        e[0x2E..0x30].copy_from_slice(&40u16.to_le_bytes());
        e[0x30..0x32].copy_from_slice(&4u16.to_le_bytes());
        e[0x32..0x34].copy_from_slice(&3u16.to_le_bytes());
        e
    }

    #[test]
    fn finds_a_section_by_name() {
        let e = elf(SECTION, BLOB);
        assert_eq!(section(&e, SECTION), Ok(Some(BLOB)));
        assert_eq!(section(&e, ".nope"), Ok(None));
    }

    #[test]
    fn refuses_a_malformed_elf_without_panicking() {
        let e = elf(SECTION, BLOB);
        assert!(section(b"MZ", SECTION).is_err());
        for cut in [0x10, 0x30, 0x34, e.len() - 30] {
            assert!(section(&e[..cut], SECTION).is_err(), "cut at {cut}");
        }
        let mut huge = e.clone();
        huge[0x20..0x24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(section(&huge, SECTION).is_err());
    }

    fn bin(abi: u32, origin: u32, len: usize) -> Vec<u8> {
        let mut b = vec![0u8; len];
        for (i, w) in [IMAGE_MAGIC, abi, origin + HEADER_LEN, DATA + STACK + 256, origin + len as u32, 0x1_0000]
            .iter()
            .enumerate()
        {
            b[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        b
    }

    fn blob(abi: u32) -> Vec<u8> {
        blob_with(abi, 32 * 1024)
    }

    fn blob_with(abi: u32, heap_max: u32) -> Vec<u8> {
        let m = Manifest {
            abi,
            caps: cap::SPAWN | cap::POWER,
            services: 1 << lichen_abi::svc::id::SYSTEM,
            heap_max,
            shm_max: 0,
            handles: 8,
            cpu_permille: 100,
            name: "t",
            version: "1",
        };
        let mut out = [0u8; lichen_abi::manifest::MAX_LEN];
        let n = m.encode(&mut out).unwrap();
        out[..n].to_vec()
    }

    #[test]
    fn packs_a_consistent_build_and_reports_the_sd_cut() {
        let elf = elf(SECTION, &blob(ABI_VERSION));
        let p = check(&elf, &bin(ABI_VERSION, 0x8040_0000, 100)).unwrap();
        let want = format!("t 1: abi {ABI_VERSION}, image 100 bytes at 0x80400000");
        assert!(p.summary.contains(&want), "{}", p.summary);
        // POWER is asked for but an SD app never gets it
        assert!(p.summary.contains(&format!("an SD app gets {:#x}", cap::SPAWN)), "{}", p.summary);
        assert!(p.summary.contains("heap 32768 (in place)"), "{}", p.summary);
    }

    /// #978: what the manifest asks for is what the app gets, or the build says why not.
    #[test]
    fn a_heap_that_its_data_place_cannot_give_is_refused_with_both_ways_out() {
        let ask = |heap| check(&elf(SECTION, &blob_with(ABI_VERSION, heap)), &bin(ABI_VERSION, 0x8040_0000, 100));
        // what is left is no whole number of pages: the heap never gets the last part
        let bytes = 0x1_0000 - STACK - 256 - STACK_RESERVE as u32;
        let left = bytes / PAGE as u32 * PAGE as u32;
        assert!(left + 1 < bytes);
        assert!(ask(0).is_ok());
        assert!(ask(left).is_ok());
        for heap in [left + 1, bytes, 128 << 10, 1 << 20] {
            let e = ask(heap).unwrap_err();
            for part in [
                format!("heap_max = {heap} bytes"),
                format!("the stack takes {STACK} and the static data 256"),
                format!("at most {left} bytes"),
                "entry!(main, stack = ...)".into(),
                "tools/image_stack.py app".into(),
                "more than 1048576 bytes".into(),
            ] {
                assert!(e.contains(&part), "{part:?} is not in: {e}");
            }
        }
        // above 1 MiB the heap has a block of its own, whatever the place holds
        assert!(ask((1 << 20) + 1).is_ok());
    }

    #[test]
    fn an_in_place_heap_needs_the_sdks_stack_section_and_place() {
        let good = elf(SECTION, &blob(ABI_VERSION));
        let mut old = good.clone();
        let at = old.windows(7).position(|w| w == b".stack\0").unwrap();
        old[at + 1] = b'x';
        assert!(check(&old, &bin(ABI_VERSION, 0x8040_0000, 100)).unwrap_err().contains("no .stack section"));
        let mut inside = bin(ABI_VERSION, 0x8040_0000, 100);
        inside[12..16].copy_from_slice(&(DATA + STACK - 1).to_le_bytes());
        assert!(check(&good, &inside).unwrap_err().contains("inside the stack"));
        // a group of places has that much more room
        let big = elf(SECTION, &blob_with(ABI_VERSION, 128 << 10));
        let mut wide = bin(ABI_VERSION, 0x8040_0000, 100);
        wide[20..24].copy_from_slice(&0x4_0000u32.to_le_bytes());
        assert!(check(&big, &wide).is_ok());
    }

    #[test]
    fn refuses_inconsistent_builds() {
        let good = elf(SECTION, &blob(ABI_VERSION));
        assert!(check(&good, &bin(ABI_VERSION + 1, 0x8040_0000, 100)).unwrap_err().contains("does not match"));
        let mut short = bin(ABI_VERSION, 0x8040_0000, 100);
        short.pop();
        assert!(check(&good, &short).unwrap_err().contains("image end"));
        assert!(check(&elf(".other", BLOB), &bin(ABI_VERSION, 0, 100)).unwrap_err().contains("no .lichen.manifest"));
        assert!(check(&elf(SECTION, BLOB), &bin(ABI_VERSION, 0, 100)).unwrap_err().contains("does not decode"));
        let mut magic = bin(ABI_VERSION, 0x8040_0000, 100);
        magic[0] ^= 1;
        assert!(check(&good, &magic).unwrap_err().contains("magic"));
        // #749: the place len word
        for place in [0u32, 0x1_8000, 64, 0x8000, 0x10_0000] {
            let mut b = bin(ABI_VERSION, 0x8040_0000, 100);
            b[20..24].copy_from_slice(&place.to_le_bytes());
            assert!(check(&good, &b).unwrap_err().contains("place len"), "{place:#x}");
        }
    }

    #[test]
    fn a_package_verifies_with_the_kernels_check_and_only_for_its_publisher() {
        use crate::package::{package, publisher, Options};
        use lichen_kcore::apppkg::{verify_signature as verify, PkgManifest, TrustStore};
        // a real app: the package's check includes the badge's loader
        let elf = include_bytes!("../../../kcore/src/elf/stack-place8.elf");
        let bin = include_bytes!("../../../kcore/src/elf/stack-place8.bin");
        let o = Options { seed: [3; 32], title: "Tee", icon: &[1, 2, 3], min_abi: None };
        let pkg = package(elf, bin, &o).unwrap();
        let mut mine = TrustStore::new();
        mine.add(publisher([3; 32]).0).unwrap();
        let v = verify(&pkg, &mine, ABI_VERSION).unwrap();
        assert_eq!((v.manifest().name, v.manifest().title, v.manifest().min_abi), ("data", "Tee", ABI_VERSION));
        assert_eq!(v.elf(), &elf[..]);
        // the packer applies the loader-side checks: an inconsistent build makes no package
        assert!(package(elf, &bin[..99], &o).is_err());
        // another publisher's store does not trust it; the manifest decodes as a package manifest
        let mut other = TrustStore::new();
        other.add(publisher([4; 32]).0).unwrap();
        assert!(verify(&pkg, &other, ABI_VERSION).is_err());
        assert!(PkgManifest::decode(&pkg).is_ok());
    }
}

#[cfg(test)]
mod app_tests;
