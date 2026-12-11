//! `lichen-bench c6img pack` (#719): the C6's four flash parts from a `c6/` (or `c6/ref_slave/`) build, packed into
//! the c6img bundle (boot-core's `c6img`, the format the kernel reads back). Host only: nothing here touches the badge;
//! the bundle goes with `write-region` into the bundle area of the c6-dev image's P4 slot (slot + 0x90000, #734).
//!
//! The parts come from the build's `flash_args` (what `idf.py flash` writes) and must be exactly bootloader@0x0,
//! partition-table@0x8000, ota_data_initial@0xd000 and the app@0x10000. The partition table inside the bundle is
//! checked against them: its boot app (factory, else ota_0) starts at the app's offset and holds it, its otadata
//! partition sits at the ota_data offset, and nothing ends past the C6's 8 MB. A bundle the C6 could not boot from is
//! refused before it is written anywhere.
use crate::error::{refused, usage, BenchError, Result};
use boot_core::c6img::{self, PartSpec, C6_FLASH_SIZE};
use boot_core::md5::Md5;
use boot_core::partition::{self, SUBTYPE_FACTORY, SUBTYPE_OTA_0, TYPE_APP, TYPE_DATA};
use sha2::{Digest, Sha256};
use std::path::Path;

pub const BOOTLOADER_AT: u32 = 0x0;
pub const TABLE_AT: u32 = 0x8000;
pub const OTADATA_AT: u32 = 0xD000;
pub const APP_AT: u32 = 0x10000;
/// The four parts in flash order, with the `flash_args` path each one comes from (the app's name varies per project).
const EXPECTED: [(u32, &str); 4] =
    [(BOOTLOADER_AT, "bootloader"), (TABLE_AT, "partition table"), (OTADATA_AT, "ota_data"), (APP_AT, "app")];
/// IDF's otadata partition: type data, subtype ota (0x00).
const SUBTYPE_OTADATA: u8 = 0x00;

pub fn sha256(d: &[u8]) -> [u8; 32] {
    Sha256::digest(d).into()
}

pub fn md5(d: &[u8]) -> [u8; 16] {
    Md5::digest(d)
}

/// `flash_args`: a first line of esptool options, then `<offset> <path>` lines. Returns (offset, path) in file order.
pub fn parse_flash_args(text: &str) -> Result<Vec<(u32, String)>> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("--")) {
        let mut f = line.split_whitespace();
        let (Some(off), Some(path), None) = (f.next(), f.next(), f.next()) else {
            return usage(format!("flash_args: cannot read '{line}'"));
        };
        let off = crate::cli::parse_u32(off).map_err(|e| BenchError::Usage(format!("flash_args: {e}")))?;
        out.push((off, path.to_string()));
    }
    Ok(out)
}

/// The four parts' paths, in flash order; anything else in `flash_args` is refused.
pub fn expected_parts(args: &[(u32, String)]) -> Result<[String; 4]> {
    let offs: Vec<u32> = args.iter().map(|a| a.0).collect();
    let want: Vec<u32> = EXPECTED.iter().map(|e| e.0).collect();
    if offs != want {
        let got: Vec<String> = offs.iter().map(|o| format!("{o:#x}")).collect();
        return refused(format!(
            "flash_args lists [{}]; a C6 bundle is exactly bootloader@0x0, partition table@0x8000, ota_data@0xd000, app@0x10000",
            got.join(", ")
        ));
    }
    Ok(std::array::from_fn(|i| args[i].1.clone()))
}

/// The label: `project_version` from `project_description.json` (the `c6/` build's commit), unless given.
pub fn label_from_description(text: &str) -> Option<String> {
    let rest = &text[text.find("\"project_version\"")? + "\"project_version\"".len()..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

/// The bundle's partition table against the parts: refuses what the C6 could not boot.
pub fn check_table(table: &[u8], ota_len: u32, app_len: u32) -> Result<()> {
    let t = partition::parse(table).map_err(|e| BenchError::Refused(format!("C6 partition table: {e:?}")))?;
    if !t.md5_checked {
        return refused("C6 partition table has no MD5 entry");
    }
    let boot = t.find(TYPE_APP, SUBTYPE_FACTORY).or_else(|| t.find(TYPE_APP, SUBTYPE_OTA_0));
    let Some(boot) = boot else { return refused("C6 partition table has no factory or ota_0 app partition") };
    if boot.offset != APP_AT {
        return refused(format!(
            "C6 partition table boots the app at {:#x}, the bundle's app is at {APP_AT:#x}",
            boot.offset
        ));
    }
    if app_len > boot.size {
        return refused(format!("C6 app is {app_len} B, its partition holds {} B", boot.size));
    }
    match t.find(TYPE_DATA, SUBTYPE_OTADATA) {
        Some(o) if o.offset == OTADATA_AT && ota_len <= o.size => {}
        _ => {
            return refused(format!(
                "C6 partition table has no otadata partition at {OTADATA_AT:#x} holding {ota_len} B"
            ))
        }
    }
    if let Some(e) = t.entries().iter().find(|e| e.offset.saturating_add(e.size) > C6_FLASH_SIZE) {
        return refused(format!("C6 partition at {:#x} ends past the C6's 8 MB", e.offset));
    }
    Ok(())
}

/// Pack the parts (in flash order) into a bundle: header, then each part at its data offset, gaps 0xFF.
pub fn pack(parts: &[(u32, Vec<u8>)], label: &str) -> Result<Vec<u8>> {
    let specs: Vec<PartSpec> = parts.iter().map(|(o, d)| PartSpec::of(*o, d, md5(d), sha256(d))).collect();
    let h =
        c6img::encode(&specs, label.as_bytes(), &sha256).map_err(|e| BenchError::Refused(format!("c6img: {e:?}")))?;
    let b = c6img::parse(&h, c6img::BUNDLE_MAX).map_err(|e| BenchError::Refused(format!("{e:?}")))?;
    let mut out = h.to_vec();
    for (p, (_, d)) in b.parts().iter().zip(parts) {
        out.resize(p.data_offset as usize, 0xFF);
        out.extend_from_slice(d);
    }
    // the packer and the reader must agree on every byte (the kernel reads it with the same parser)
    c6img::verify(&out, &sha256, &md5).map_err(|e| BenchError::Refused(format!("c6img verify: {e:?}")))?;
    Ok(out)
}

/// ESP image header: magic 0xE9 at byte 0, the extended header's chip id (u16) at bytes 12..14.
const IMAGE_MAGIC: u8 = 0xE9;
/// The ESP32-C6's image chip id (ESP-IDF `esp_chip_id_t`).
pub const CHIP_ID_C6: u16 = 13;

/// The bootloader and the app must be ESP32-C6 images (review-719 L3): another chip's build with the same offsets
/// would leave the C6 unbootable after a restore.
pub fn check_chip(what: &str, path: &str, data: &[u8]) -> Result<()> {
    if data.len() < 24 || data[0] != IMAGE_MAGIC {
        return refused(format!("{what} ({path}) is not an ESP image (no 0xE9 header)"));
    }
    let id = u16::from_le_bytes([data[12], data[13]]);
    if id != CHIP_ID_C6 {
        return refused(format!("{what} ({path}) is for chip id {id}, not the ESP32-C6 ({CHIP_ID_C6})"));
    }
    Ok(())
}

/// `c6img pack <build dir> -o <file> [--label L]`: returns the bundle and prints its size against the partition.
pub fn pack_build(dir: &Path, label: Option<&str>) -> Result<Vec<u8>> {
    let args = parse_flash_args(&std::fs::read_to_string(dir.join("flash_args")).map_err(|e| {
        BenchError::Usage(format!("{}: {e} (a c6/ build directory?)", dir.join("flash_args").display()))
    })?)?;
    let paths = expected_parts(&args)?;
    let label = match label {
        Some(l) => l.to_string(),
        None => std::fs::read_to_string(dir.join("project_description.json"))
            .ok()
            .and_then(|t| label_from_description(&t))
            .ok_or_else(|| BenchError::Usage("no project_version in project_description.json: pass --label".into()))?,
    };
    let mut parts = Vec::new();
    for ((off, what), p) in EXPECTED.iter().zip(&paths) {
        let data = crate::cli::read_file(&dir.join(p))?;
        if data.is_empty() {
            return refused(format!("{what} ({p}) is empty"));
        }
        // the C6 ROM path writes and MD5s whole words (kcore c6rom refuses other lengths)
        if data.len() % 4 != 0 {
            return refused(format!("{what} ({p}) is {} B, not a multiple of 4", data.len()));
        }
        if matches!(*off, BOOTLOADER_AT | APP_AT) {
            check_chip(what, p, &data)?;
        }
        parts.push((*off, data));
    }
    check_table(&parts[1].1, parts[2].1.len() as u32, parts[3].1.len() as u32)?;
    let out = pack(&parts, &label)?;
    println!(
        "c6img: {} B of {} B ({:.1} %), label {label}, parts {}",
        out.len(),
        c6img::BUNDLE_MAX,
        out.len() as f64 * 100.0 / f64::from(c6img::BUNDLE_MAX),
        EXPECTED
            .iter()
            .zip(&parts)
            .map(|((o, w), (_, d))| format!("{w}@{o:#x}:{}", d.len()))
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(out)
}

/// `c6img pack-lichen <stage.bin> <kernel.bin> -o <file> --label L [--slot a|b]` (#735, A/B since #734): the Lichen C6
/// layout: the stage at `boot_core::c6::STAGE_AT`, the two slot selector records (`c6sel`, record 0 naming `slot` GOOD
/// with seq 1 and the label's fw_id, record 1 erased) and the kernel at the slot's start. Writing the bundle selects the slot
/// it carries. Both images must be ESP32-C6 images that fit their slots, verify with their SHA-256 appended, and load
/// where their reader puts them: every stage segment inside `c6::STAGE_RAM` (where the ROM loads it), the kernel
/// loadable and mappable by the stage from that slot (`c6xip::check_kernel`: SRAM-window and XIP segments, the entry
/// in SRAM). So a swapped pair, or a kernel the stage would refuse, is never packed (rev-735 L4).
pub fn pack_lichen(stage: &[u8], kernel: &[u8], label: &str, slot: u8) -> Result<Vec<u8>> {
    use boot_core::c6::{slot_range, STAGE_AT, STAGE_RAM, STAGE_SLOT};
    use boot_core::c6sel::{self, Record, SLOT_LEN};
    use boot_core::mem::MemoryMap;
    if slot > 1 {
        return refused(format!("slot {slot}: the C6 has slots a and b"));
    }
    let stage_ram = [STAGE_RAM];
    let stage_map = MemoryMap { ram: &stage_ram, forbidden: &[], mapped: &[] };
    for (what, data, room) in [("stage", stage, STAGE_SLOT), ("kernel", kernel, SLOT_LEN)] {
        check_chip(what, what, data)?;
        if data.len() % 4 != 0 {
            return refused(format!("{what} is {} B, not a multiple of 4", data.len()));
        }
        if data.len() as u64 > u64::from(room) {
            return refused(format!("{what} is {} B, its C6 slot holds {room} B", data.len()));
        }
        let v = verify_image(data).map_err(|e| BenchError::Refused(format!("{what}: {e:?}")))?;
        let loads = if what == "stage" {
            boot_core::image::check_loadable(&v, &stage_map).map_err(|e| format!("{e:?}"))
        } else {
            let mut table = [0u32; boot_core::c6xip::ENTRIES];
            boot_core::c6xip::check_kernel(&v, slot, &mut table).map(|_| ()).map_err(|e| format!("{e:?}"))
        };
        if let Err(e) = loads {
            return refused(format!("{what} does not load where it must (swapped stage and kernel?): {e}"));
        }
    }
    let fw_id = (label.len() == 8).then(|| u32::from_str_radix(label, 16).ok()).flatten().unwrap_or(0);
    let mut rec0 = vec![0xFFu8; c6sel::SECTOR as usize];
    rec0[..c6sel::LEN].copy_from_slice(&Record { slot, state: c6sel::State::Good, seq: 1, fw_id }.encode());
    let rec1 = vec![0xFFu8; c6sel::SECTOR as usize];
    pack(
        &[
            (STAGE_AT, stage.to_vec()),
            (c6sel::RECORD_AT[0], rec0),
            (c6sel::RECORD_AT[1], rec1),
            (slot_range(slot).start, kernel.to_vec()),
        ],
        label,
    )
}

/// `c6img manifest <stage.bin> <kernel.bin> --label L --link-major N -o <file>` (#734): the 64-byte C6 manifest a P4
/// kernel slot embeds (`boot_core::c6man`): the fw_id from the label, the link major, and each image's length, CRC-32
/// and MD5 as the C6 ROM reports them for its flash range. The images are checked as `pack_lichen` checks them (from
/// slot a; one image runs from either slot), so a manifest never names an image the stage would refuse.
pub fn manifest(stage: &[u8], kernel: &[u8], label: &str, link_major: u8) -> Result<[u8; boot_core::c6man::LEN]> {
    use boot_core::c6man::{Image, Manifest};
    pack_lichen(stage, kernel, label, 0)?;
    let Some(fw_id) = (label.len() == 8).then(|| u32::from_str_radix(label, 16).ok()).flatten() else {
        return refused(format!("label {label:?}: the manifest needs the fw_id as 8 hex digits"));
    };
    let image = |d: &[u8]| Image { len: d.len() as u32, crc32: boot_core::crc::crc32_le(0, d), md5: md5(d) };
    let m = Manifest { fw_id, link_major, stage: image(stage), kernel: image(kernel) };
    let bytes = m.encode();
    Manifest::decode(&bytes).map_err(|e| BenchError::Refused(format!("manifest: {e:?}")))?;
    Ok(bytes)
}

/// boot-core's image check with the SHA-256 required, as the ROM and the stage read it.
fn verify_image(data: &[u8]) -> std::result::Result<boot_core::image::Verified, boot_core::image::ImageError> {
    struct Bytes<'a>(&'a [u8]);
    impl boot_core::flash::FlashRead for Bytes<'_> {
        fn read(&mut self, offset: u32, buf: &mut [u8]) -> std::result::Result<(), boot_core::flash::FlashError> {
            let o = offset as usize;
            buf.copy_from_slice(self.0.get(o..o + buf.len()).ok_or(boot_core::flash::FlashError)?);
            Ok(())
        }
    }
    let opts = boot_core::image::VerifyOpts { chip_id: boot_core::c6::CHIP_ID, require_hash: true };
    boot_core::image::verify(&mut Bytes(data), 0, data.len() as u32, opts, &mut || {})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real ESP image (as boot-core's test builder): header, segments, checksum, SHA-256 when `hash`.
    fn esp_image(entry: u32, segs: &[(u32, Vec<u8>)], hash: bool) -> Vec<u8> {
        let mut b = vec![0u8; 24];
        b[0] = 0xE9;
        b[1] = segs.len() as u8;
        b[4..8].copy_from_slice(&entry.to_le_bytes());
        b[12..14].copy_from_slice(&CHIP_ID_C6.to_le_bytes());
        b[23] = hash as u8;
        let mut xor = 0xEFu8;
        for (addr, data) in segs {
            b.extend(addr.to_le_bytes());
            b.extend((data.len() as u32).to_le_bytes());
            b.extend(data);
            xor = data.iter().fold(xor, |x, d| x ^ d);
        }
        while b.len() % 16 != 15 {
            b.push(0);
        }
        b.push(xor);
        if hash {
            let d = sha256(&b);
            b.extend(d);
        }
        b
    }

    fn stage_img() -> Vec<u8> {
        esp_image(0x4086_E700, &[(0x4086_E610, vec![0x11; 10_000])], true)
    }
    fn kernel_img() -> Vec<u8> {
        esp_image(0x4080_0000, &[(0x4080_0000, vec![0x22; 4_800])], true)
    }

    #[test]
    fn the_lichen_layout_is_stage_selector_and_kernel_in_its_slot() {
        use boot_core::c6sel::{self, Read, Record};
        let (s, k) = (stage_img(), kernel_img());
        for (slot, at) in [(0u8, 0x10000u32), (1, 0x400000)] {
            let out = pack_lichen(&s, &k, "bb5a5465", slot).unwrap();
            let b = c6img::parse(&out, c6img::BUNDLE_MAX).unwrap();
            let offs: Vec<u32> = b.parts().iter().map(|p| p.flash_offset).collect();
            assert_eq!(offs, [0x0, 0x8000, 0x9000, at]);
            let p = b.parts()[3];
            assert_eq!(&out[p.data_offset as usize..][..k.len()], &k[..]);
            // record 0 selects the slot, record 1 is erased: the stage boots this slot
            let r0 = &out[b.parts()[1].data_offset as usize..][..c6sel::LEN];
            let r1 = &out[b.parts()[2].data_offset as usize..][..c6sel::LEN];
            assert_eq!(
                Record::decode(r0),
                Read::Valid(Record { slot, state: c6sel::State::Good, seq: 1, fw_id: 0xbb5a_5465 })
            );
            assert_eq!(Record::decode(r1), Read::Absent);
            assert_eq!(
                c6sel::choose([Record::decode(r0), Record::decode(r1)]),
                c6sel::Choice::Boot { slot, from: Some(0), state: c6sel::State::Good }
            );
        }
        // refused: another chip's image, a stage over its 32 KB, a length the ROM path cannot write, no slot c
        assert!(pack_lichen(&image(64, 1, 18), &k, "x", 0).is_err());
        assert!(pack_lichen(&image(0x8004, 1, CHIP_ID_C6), &k, "x", 0).is_err());
        assert!(pack_lichen(&s, &image(4_898, 1, CHIP_ID_C6), "x", 0).is_err());
        assert!(pack_lichen(&s, &[0u8; 16], "x", 0).is_err());
        assert!(pack_lichen(&s, &k, "x", 2).is_err());
    }

    #[test]
    fn the_manifest_names_both_images_as_the_rom_hashes_them() {
        use boot_core::c6man::Manifest;
        let (s, k) = (stage_img(), kernel_img());
        let m = Manifest::decode(&manifest(&s, &k, "9a6a9865", 1).unwrap()).unwrap();
        assert_eq!((m.fw_id, m.link_major), (0x9a6a_9865, 1));
        assert_eq!((m.stage.len as usize, m.stage.md5), (s.len(), md5(&s)));
        assert_eq!((m.kernel.len as usize, m.kernel.crc32), (k.len(), boot_core::crc::crc32_le(0, &k)));
        assert!(manifest(&s, &k, "not-hex!", 1).is_err(), "the fw_id comes from the label");
        assert!(manifest(&k, &s, "9a6a9865", 1).is_err(), "swapped images are refused as by pack-lichen");
    }

    #[test]
    fn pack_lichen_refuses_swapped_unhashed_or_misplaced_images() {
        let (s, k) = (stage_img(), kernel_img());
        assert!(pack_lichen(&k, &s, "x", 0).is_err(), "swapped: the kernel fits the stage slot, but not its RAM");
        let unhashed = esp_image(0x4080_0000, &[(0x4080_0000, vec![0x22; 4_800])], false);
        assert!(pack_lichen(&s, &unhashed, "x", 0).is_err(), "no SHA-256");
        let mut bad = kernel_img();
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(pack_lichen(&s, &bad, "x", 0).is_err(), "SHA-256 mismatch");
        let xip = esp_image(0x4200_0000, &[(0x4200_0000, vec![0x22; 64])], true);
        assert!(pack_lichen(&s, &xip, "x", 0).is_err(), "entry in flash: _start must run from SRAM");
        // XIP (#735): a RAM segment then a flash-window one whose data offset in the image (24 + 8 + 4800 + 8 =
        // 0x12E8) matches its address within a 64 KB page packs; the same segment one page-offset off does not
        let ram = (0x4080_0000, vec![0x22; 4_800]);
        let aligned = esp_image(0x4080_0000, &[ram.clone(), (0x4200_12E8, vec![0x33; 64])], true);
        assert!(pack_lichen(&s, &aligned, "x", 0).is_ok(), "an XIP kernel the stage maps");
        let skewed = esp_image(0x4080_0000, &[ram, (0x4200_1300, vec![0x33; 64])], true);
        assert!(pack_lichen(&s, &skewed, "x", 0).is_err(), "XIP data off its page offset");
        let over_stage = esp_image(0x4086_E700, &[(0x4086_0000, vec![0x22; 64])], true);
        assert!(pack_lichen(&s, &over_stage, "x", 0).is_err(), "outside the kernel window");
    }

    fn entry(ptype: u8, subtype: u8, offset: u32, size: u32, name: &str) -> [u8; 32] {
        let mut e = [0u8; 32];
        e[..2].copy_from_slice(&[0xAA, 0x50]);
        e[2] = ptype;
        e[3] = subtype;
        e[4..8].copy_from_slice(&offset.to_le_bytes());
        e[8..12].copy_from_slice(&size.to_le_bytes());
        e[12..12 + name.len()].copy_from_slice(name.as_bytes());
        e
    }

    fn table(app_at: u32, ota_at: u32) -> Vec<u8> {
        // nvs, otadata, phy_init, ota_0, ota_1: the c6/ table
        let mut t = Vec::new();
        for e in [
            entry(TYPE_DATA, 0x02, 0x9000, 0x4000, "nvs"),
            entry(TYPE_DATA, SUBTYPE_OTADATA, ota_at, 0x2000, "otadata"),
            entry(TYPE_DATA, 0x01, 0xF000, 0x1000, "phy_init"),
            entry(TYPE_APP, SUBTYPE_OTA_0, app_at, 0x30_0000, "ota_0"),
            entry(TYPE_APP, SUBTYPE_OTA_0 + 1, 0x31_0000, 0x30_0000, "ota_1"),
        ] {
            t.extend_from_slice(&e);
        }
        let mut m = [0xFFu8; 32];
        m[0] = 0xEB;
        m[1] = 0xEB;
        m[16..].copy_from_slice(&md5(&t));
        t.extend_from_slice(&m);
        t.resize(3072, 0xFF);
        t
    }

    /// `len` bytes of `fill` with an ESP image header for chip `id` (0xE9, chip id at 12..14).
    fn image(len: usize, fill: u8, id: u16) -> Vec<u8> {
        let mut v = vec![fill; len];
        if len >= 24 {
            v[0] = 0xE9;
            v[12..14].copy_from_slice(&id.to_le_bytes());
        }
        v
    }

    fn write_build(dir: &Path, table: &[u8], app: &[u8]) {
        std::fs::create_dir_all(dir.join("bootloader")).unwrap();
        std::fs::create_dir_all(dir.join("partition_table")).unwrap();
        std::fs::write(
            dir.join("flash_args"),
            "--flash-mode dio --flash-freq 80m --flash-size 8MB\n0x0 bootloader/bootloader.bin\n0x8000 partition_table/partition-table.bin\n0xd000 ota_data_initial.bin\n0x10000 network_adapter.bin\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("project_description.json"),
            "{\n    \"project_version\":    \"c6-ab48eac605a2\",\n}\n",
        )
        .unwrap();
        std::fs::write(dir.join("bootloader/bootloader.bin"), image(21472, 0x11, CHIP_ID_C6)).unwrap();
        std::fs::write(dir.join("partition_table/partition-table.bin"), table).unwrap();
        std::fs::write(dir.join("ota_data_initial.bin"), vec![0xFF; 8192]).unwrap();
        std::fs::write(dir.join("network_adapter.bin"), app).unwrap();
    }

    fn tmp(name: &str) -> crate::lock::tests::TmpDir {
        crate::lock::tests::tmpdir(&format!("c6img-{name}"))
    }

    #[test]
    fn a_c6_build_packs_and_verifies() {
        let d = tmp("ok");
        write_build(&d, &table(APP_AT, OTADATA_AT), &image(100_000, 0x5A, CHIP_ID_C6));
        let out = pack_build(&d, None).unwrap();
        let b = c6img::verify(&out, &sha256, &md5).unwrap();
        assert_eq!(b.label(), b"c6-ab48eac605a2");
        let offs: Vec<u32> = b.parts().iter().map(|p| p.flash_offset).collect();
        assert_eq!(offs, [0x0, 0x8000, 0xD000, 0x10000]);
        assert_eq!(&out[b.parts()[3].data_offset as usize..][..2], &[0xE9, 0x5A]);
        assert_eq!(
            pack_build(&d, Some("fw-1")).map(|o| c6img::verify(&o, &sha256, &md5).unwrap().label().to_vec()),
            Ok(b"fw-1".to_vec())
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn refusal(r: Result<Vec<u8>>) -> String {
        match r {
            Err(BenchError::Refused(m)) => m,
            other => panic!("expected a refusal, got {:?}", other.map(|v| v.len())),
        }
    }

    #[test]
    fn a_table_that_does_not_boot_the_bundled_app_is_refused() {
        let d = tmp("table");
        write_build(&d, &table(0x20000, OTADATA_AT), &image(64, 1, CHIP_ID_C6));
        assert!(refusal(pack_build(&d, None)).contains("boots the app at 0x20000"));
        write_build(&d, &table(APP_AT, 0xE000), &image(64, 1, CHIP_ID_C6));
        assert!(refusal(pack_build(&d, None)).contains("otadata"));
        // an app larger than its partition
        let mut t = table(APP_AT, OTADATA_AT);
        t[3 * 32 + 8..3 * 32 + 12].copy_from_slice(&0x100u32.to_le_bytes());
        let n = 5 * 32;
        let m = md5(&t[..n]);
        t[n + 16..n + 32].copy_from_slice(&m);
        write_build(&d, &t, &image(0x200, 1, CHIP_ID_C6));
        assert!(refusal(pack_build(&d, None)).contains("its partition holds 256 B"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_app_over_its_c6_partition_is_refused() {
        let d = tmp("big");
        // over the C6's own app partition; the bundle's room (a P4 slot's) is larger than anything that fits there
        write_build(&d, &table(APP_AT, OTADATA_AT), &image(0x30_0004, 1, CHIP_ID_C6));
        let why = refusal(pack_build(&d, None));
        assert!(why.contains("its partition holds"), "{why}");
        write_build(&d, &table(APP_AT, OTADATA_AT), &[1; 65]);
        assert!(refusal(pack_build(&d, None)).contains("not a multiple of 4"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn another_chips_images_are_refused() {
        let d = tmp("chip");
        // an ESP32-C3 app (chip id 5) with the C6's offsets
        write_build(&d, &table(APP_AT, OTADATA_AT), &image(0x200, 1, 5));
        assert!(refusal(pack_build(&d, None)).contains("chip id 5, not the ESP32-C6"));
        write_build(&d, &table(APP_AT, OTADATA_AT), &[1; 0x200]);
        assert!(refusal(pack_build(&d, None)).contains("not an ESP image"));
        // the bootloader is checked too
        write_build(&d, &table(APP_AT, OTADATA_AT), &image(0x200, 1, CHIP_ID_C6));
        std::fs::write(d.join("bootloader/bootloader.bin"), image(21472, 0, 18)).unwrap();
        assert!(refusal(pack_build(&d, None)).contains("bootloader"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn flash_args_must_be_the_four_parts() {
        let a = |s: &str| parse_flash_args(s).unwrap();
        assert!(expected_parts(&a("0x0 b.bin\n0x8000 t.bin\n0xd000 o.bin\n0x10000 app.bin\n")).is_ok());
        assert!(expected_parts(&a("0x0 b.bin\n0x8000 t.bin\n0x10000 app.bin\n")).is_err());
        assert!(expected_parts(&a("0x0 b.bin\n0x8000 t.bin\n0xd000 o.bin\n0x20000 app.bin\n")).is_err());
        assert!(expected_parts(&a("0x0 b.bin\n0x8000 t.bin\n0xd000 o.bin\n0x10000 a.bin\n0x110000 s.bin\n")).is_err());
        assert!(parse_flash_args("0x0 a b\n").is_err());
        assert!(parse_flash_args("zz a\n").is_err());
    }

    #[test]
    fn the_label_comes_from_the_project_description() {
        assert_eq!(label_from_description("{ \"project_version\":  \"c6-1\", }").as_deref(), Some("c6-1"));
        assert_eq!(label_from_description("{}"), None);
    }
}
