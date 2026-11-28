//! The jump path (#615): read the partition table and otadata, then for each slot of the boot order verify it with
//! `require_hash` while staging it, and choose the first one that verifies, staged without strays and plans. A slot
//! that fails falls back to the next; no bootable slot returns the reason (the caller prints it and parks).
//! Read-only: flash reads are the only I/O, and the only memory written is the staging buffer the caller hands in.
use crate::bootinfo::{self, BootInfo};
use crate::console::Console;
use crate::flash::FlashRead;
use crate::handoff::{self, Layout, Plan, Staging};
use crate::image::{self, LoadError, VerifyOpts};
use crate::mem::MemoryMap;
use crate::otadata::{self, Slot};
use crate::partition::PartError;
use crate::proof::{self, ProofConfig};

/// What the stage jumps with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chosen {
    pub slot: Slot,
    pub plan: Plan,
    pub info: BootInfo,
}

/// Why nothing boots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoBoot {
    Table(PartError),
    /// The table names no app slot at all.
    NoSlots,
    /// Every slot of the boot order failed (each one printed its reason).
    AllFailed(u8),
    /// Staging is shorter than the window (a layout bug; `Layout::validate` catches it first).
    Staging,
}

pub fn select<F: FlashRead, C: Console>(
    flash: &mut F,
    con: &mut C,
    map: &MemoryMap,
    layout: &Layout,
    cfg: ProofConfig,
    staging: &mut [u8],
    tick: &mut dyn FnMut(),
) -> Result<Chosen, NoBoot> {
    con.line("step: partition table");
    let table = proof::read_table(flash, cfg.table_offset).map_err(|e| {
        con.puts("FAIL partition table: ");
        con.line(proof::part_err(e));
        NoBoot::Table(e)
    })?;
    proof::print_table(con, &table);
    con.line("step: otadata");
    let sel = proof::read_otadata(flash, &table, con);
    let order = otadata::boot_order(&table, sel.as_ref());
    con.puts("order:");
    for &s in order.slots() {
        con.put(b' ');
        proof::slot_name(con, s);
    }
    con.put(b'\n');
    if order.slots().is_empty() {
        return Err(NoBoot::NoSlots);
    }
    let opts = VerifyOpts { chip_id: cfg.chip_id, require_hash: true };
    let mut failed = 0u8;
    for &slot in order.slots() {
        let Some(p) = otadata::resolve(&table, slot) else { continue };
        con.puts("step: load ");
        proof::slot_name(con, slot);
        con.put(b'\n');
        let mut st = Staging::new(layout.window, map, staging).ok_or(NoBoot::Staging)?;
        let res = image::verify_into(flash, p.offset, p.size, opts, tick, &mut st);
        let stray = st.stray;
        con.puts("load ");
        proof::slot_name(con, slot);
        let v = match res {
            Ok(v) if stray == 0 => v,
            Ok(_) => {
                con.line(": FAIL data outside the window");
                failed += 1;
                continue;
            }
            Err(e) => {
                con.puts(": FAIL ");
                proof::print_image_err(con, e);
                failed += 1;
                continue;
            }
        };
        match handoff::plan(layout, &v, map) {
            Ok(plan) => {
                con.puts(": OK len ");
                con.hex32(v.image_len);
                con.puts(" segs ");
                con.dec(v.segment_count as u32);
                con.puts(" entry ");
                con.hex32(v.entry);
                con.puts(" sha256 ");
                con.hex_bytes(&v.sha256);
                con.put(b'\n');
                let info = BootInfo {
                    slot: match slot {
                        Slot::Factory => bootinfo::SLOT_FACTORY,
                        Slot::Ota(n) => n,
                    },
                    partition_offset: p.offset,
                    partition_size: p.size,
                    image_len: v.image_len,
                    entry: v.entry,
                    flags: 0,
                    sha256: v.sha256,
                };
                return Ok(Chosen { slot, plan, info });
            }
            Err(LoadError::Segment { index, class }) => {
                con.puts(": FAIL ");
                proof::print_image_err(con, image::ImageError::NotLoadable { index, class });
            }
            Err(LoadError::EntryOutsideSegments) => con.line(": FAIL entry outside the segments"),
        }
        failed += 1;
    }
    Err(NoBoot::AllFailed(failed))
}

/// The reason line for `NoBoot`, after "no bootable slot: ".
pub fn reason(e: NoBoot) -> &'static str {
    match e {
        NoBoot::Table(_) => "no partition table",
        NoBoot::NoSlots => "the table has no app slot",
        NoBoot::AllFailed(_) => "every slot failed (reasons above)",
        NoBoot::Staging => "staging buffer smaller than the window",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::tests::{LAYOUT, MAP, STAGING};
    use crate::partition::tests::table_bytes;
    use crate::testutil::{build_image, VecFlash};
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    struct Buf(Vec<u8>);
    impl Console for Buf {
        fn put(&mut self, b: u8) {
            self.0.push(b);
        }
    }

    const CFG: ProofConfig = ProofConfig { chip_id: 18, table_offset: 0x8000 };

    fn otadata_sector(seq: u32, state: u32) -> Vec<u8> {
        let mut b = vec![0xFFu8; 32];
        b[0..4].copy_from_slice(&seq.to_le_bytes());
        b[24..28].copy_from_slice(&state.to_le_bytes());
        b[28..32].copy_from_slice(&crate::crc::crc32_le(u32::MAX, &seq.to_le_bytes()).to_le_bytes());
        b
    }

    /// otadata selects ota_0; ota_0 holds `a`, ota_1 holds `b` (flash offsets 0x20000 and 0x420000).
    fn badge(a: &[u8], b: &[u8]) -> VecFlash {
        let t = table_bytes(true);
        let od = otadata_sector(1, 2);
        VecFlash::sparse(0x80_0000, &[(0x8000, &t), (0x11000, &od), (0x20000, a), (0x42_0000, b)])
    }

    fn run(f: &mut VecFlash) -> (Result<Chosen, NoBoot>, String, Vec<u8>) {
        let mut c = Buf(Vec::new());
        let mut buf = vec![0u8; (STAGING.end - STAGING.start) as usize];
        let r = select(f, &mut c, &MAP, &LAYOUT, CFG, &mut buf, &mut || {});
        (r, String::from_utf8(c.0).unwrap(), buf)
    }

    /// A v3 kernel whose data reaches into the stage's ROM window (the #658 size).
    fn big_kernel() -> Vec<u8> {
        build_image(0x4FF1_0000, &[(0x4FF1_0000, vec![3u8; 64]), (0x4FF3_0000, vec![4u8; 256])], true)
    }

    #[test]
    fn an_idf_image_falls_back_to_the_v3_kernel_without_hashing_it() {
        let v2 = build_image(0x4200_0020, &[(0x4200_0020, vec![1u8; 64]), (0x3C00_0020, vec![2u8; 32])], true);
        let k = big_kernel();
        let (r, t, buf) = run(&mut badge(&v2, &k));
        let c = r.unwrap();
        assert_eq!(c.slot, Slot::Ota(1));
        assert!(t.contains("load ota_0: FAIL not loadable by this stage, segment 0 is flash-mapped"), "{t}");
        assert!(t.contains("load ota_1: OK len"), "{t}");
        assert_eq!(c.plan.entry, 0x4FF1_0000);
        assert_eq!(c.plan.boot_info, 0x4FF0_FC00);
        assert_eq!(c.info.slot, 1);
        assert_eq!(c.info.partition_offset, 0x42_0000);
        assert_eq!(c.info.image_len as usize, k.len());
        assert_eq!(&c.info.sha256[..], &k[k.len() - 32..]);
        assert_eq!(&buf[0x2_0000..0x2_0100], &[4u8; 256][..]);
    }

    #[test]
    fn a_corrupt_header_falls_back() {
        let k = big_kernel();
        let mut bad = k.clone();
        bad[5] ^= 0x10; // entry byte: the xor checksum holds, the SHA-256 does not
        let other = build_image(0x4FF1_0000, &[(0x4FF1_0000, vec![7u8; 32])], true);
        let (r, t, buf) = run(&mut badge(&bad, &other));
        assert_eq!(r.unwrap().slot, Slot::Ota(1));
        assert!(t.contains("load ota_0: FAIL sha256 mismatch"), "{t}");
        // the failed slot's bytes are gone: staging was zeroed for ota_1
        assert!(buf[0x2_0000..0x2_0100].iter().all(|&b| b == 0), "stale bytes of ota_0 survived");
        assert_eq!(&buf[..32], &[7u8; 32][..]);
    }

    #[test]
    fn checksum_only_images_are_refused_for_the_jump() {
        let plain = build_image(0x4FF1_0000, &[(0x4FF1_0000, vec![3u8; 64])], false);
        let (r, t, _) = run(&mut badge(&plain, &plain));
        assert_eq!(r, Err(NoBoot::AllFailed(2)));
        assert!(t.contains("load ota_1: FAIL no appended sha256"), "{t}");
    }

    #[test]
    fn a_segment_past_the_window_is_refused() {
        let over = build_image(0x4FF1_0000, &[(0x4FF1_0000, vec![3u8; 8]), (0x4FF3_ABC0, vec![0u8; 32])], true);
        let (r, t, _) = run(&mut badge(&over, &[]));
        assert_eq!(r, Err(NoBoot::AllFailed(2)));
        assert!(t.contains("load ota_0: FAIL not loadable by this stage, segment 1 is forbidden"), "{t}");
        assert!(t.contains("load ota_1: FAIL erased (no image)"), "{t}");
    }

    #[test]
    fn no_table_no_boot() {
        let mut f = VecFlash::sparse(0x10000, &[]);
        let (r, t, _) = run(&mut f);
        assert!(matches!(r, Err(NoBoot::Table(_))), "{r:?}");
        assert!(t.contains("FAIL partition table"), "{t}");
    }
}
