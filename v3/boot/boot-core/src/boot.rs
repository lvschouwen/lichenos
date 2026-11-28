//! The boot path (#615 boot contract): read the partition table and bootstate, classify both kernel slots (the header
//! walk gives each slot's claimed digest for the UNKNOWN rule), order them (`select`), and verify candidates in order
//! while staging them, until one verifies, stages without strays and plans. No bootable slot returns the reason.
//! Read-only: flash reads are the only I/O, and the only memory written is the staging buffer the caller hands in.
use crate::bootinfo::{self, BootInfo};
use crate::bootstate::{self, Reason, Record};
use crate::console::Console;
use crate::flash::FlashRead;
use crate::handoff::{self, Layout, Plan, Staging};
use crate::image::{self, ImageError, LoadError, VerifyOpts};
use crate::layout;
use crate::mem::{MemoryMap, SegClass};
use crate::partition::{self, Entry, PartError, Table};
use crate::select::{self, Choice, Eff};

/// The chip- and layout-specific numbers (the C6 stage passes its own).
#[derive(Debug, Clone, Copy)]
pub struct BootConfig {
    pub chip_id: u16,
    /// Flash offset of the partition table.
    pub table_offset: u32,
    /// The LP_STORE backstop value this boot found (`select::backstop_count`).
    pub backstop: u32,
}

/// What the stage jumps with. `info` lacks what only the chip knows (build id, reset reasons, the L2 register,
/// mtime); the caller fills those in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chosen {
    pub choice: Choice,
    pub plan: Plan,
    pub info: BootInfo,
    /// The LP_STORE backstop value to write before the jump.
    pub backstop: u32,
}

/// Why nothing boots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoBoot {
    Table(PartError),
    /// The table has neither kernel slot (app ota_0 / ota_1).
    NoSlots,
    /// Both slots failed; each slot's reason (None = it has no partition).
    AllFailed([Option<Reason>; 2]),
    /// Staging is shorter than the window (a layout bug; `Layout::validate` catches it first).
    Staging,
}

pub fn select<F: FlashRead, C: Console>(
    flash: &mut F,
    con: &mut C,
    map: &MemoryMap,
    layout: &Layout,
    cfg: BootConfig,
    staging: &mut [u8],
    tick: &mut dyn FnMut(),
) -> Result<Chosen, NoBoot> {
    con.line("step: partition table");
    let table = read_table(flash, cfg.table_offset).map_err(|e| {
        con.puts("FAIL partition table: ");
        con.line(part_err(e));
        NoBoot::Table(e)
    })?;
    print_table(con, &table);
    let layout_id = if layout::matches(&table) { layout::LAYOUT_ID } else { 0 };
    con.puts("layout id ");
    con.dec(layout_id);
    con.line(if layout_id == 0 { " (not the v3 layout: the kernel must not write bootstate)" } else { "" });
    let slots =
        [table.find(layout::TYPE_APP, layout::SUBTYPE_OTA_0), table.find(layout::TYPE_APP, layout::SUBTYPE_OTA_1)];
    if slots.iter().all(Option::is_none) {
        return Err(NoBoot::NoSlots);
    }
    con.line("step: bootstate");
    let rec = read_bootstate(flash, &table, con);
    let mut claims = [None; 2];
    let mut eff = [Eff::Unknown; 2];
    for i in 0..2 {
        claims[i] = slots[i].and_then(|p| image::claimed_digest(flash, p.offset, p.size));
        eff[i] = select::effective(rec.as_ref(), i, claims[i].map(sha8));
        con.puts("slot ");
        con.dec(i as u32);
        con.put(b' ');
        con.puts(eff_name(eff[i]));
        con.puts(" claim ");
        match claims[i] {
            Some(c) => con.hex_bytes(&c[..8]),
            None => con.puts("none"),
        }
        con.put(b'\n');
    }
    let (preferred, attempts) = rec.map_or((0, 0), |r| (r.preferred, select::attempts_used(&r, cfg.backstop)));
    let order = select::order(eff, preferred, attempts);
    let opts = VerifyOpts { chip_id: cfg.chip_id, require_hash: true };
    let mut last: Option<(Plan, image::Verified)> = None;
    let mut verify = |s: u8| -> Result<(), Reason> {
        tick(); // the watchdog, between slots as well as per chunk
        let p = slots[s as usize].ok_or(Reason::Header)?;
        con.puts("step: load ");
        con.name(&p.name);
        con.put(b'\n');
        let r = load(flash, map, layout, opts, p, staging, tick).and_then(|(plan, v)| {
            if claims[s as usize].map(sha8) == Some(sha8(v.sha256)) {
                Ok((plan, v))
            } else {
                Err(Fail::Reason(Reason::Sha, "verified digest differs from the claimed one"))
            }
        });
        con.puts("load ");
        con.name(&p.name);
        match r {
            Ok((plan, v)) => {
                print_ok(con, &v);
                last = Some((plan, v));
                Ok(())
            }
            Err(f) => {
                con.puts(": FAIL ");
                Err(print_fail(con, f))
            }
        }
    };
    let choice = select::choose(&order, &mut verify).map_err(NoBoot::AllFailed)?;
    let (plan, v) = last.ok_or(NoBoot::Staging)?;
    let p = slots[choice.slot as usize].ok_or(NoBoot::NoSlots)?;
    let seq = rec.map_or(0, |r| r.seq);
    let m = choice.mode;
    let flags = (m.trial as u8 * bootinfo::FLAG_TRIAL)
        | ((choice.slot != preferred) as u8 * bootinfo::FLAG_FALLBACK)
        | (m.safe as u8 * bootinfo::FLAG_SAFE)
        | (m.unknown as u8 * bootinfo::FLAG_UNKNOWN);
    let (skipped_slot, skip_reason) = choice.skipped.map_or((bootinfo::SKIPPED_NONE, 0), |(s, r)| (s, r as u8));
    let info = BootInfo {
        slot: choice.slot,
        flags,
        attempts: attempts.min(0xFF) as u8,
        skipped_slot,
        skip_reason,
        partition_offset: p.offset,
        partition_size: p.size,
        image_len: v.image_len,
        entry: v.entry,
        sha256: v.sha256,
        bootstate_seq: seq,
        layout_id,
        ..BootInfo::default()
    };
    Ok(Chosen {
        choice,
        plan,
        info,
        backstop: select::backstop_next(cfg.backstop, seq, m.trial, order.exhausted.is_some()),
    })
}

/// A load failure: the reason the bootstate and BootInfo get, and what the console says.
enum Fail {
    Image(ImageError),
    Load(LoadError),
    Reason(Reason, &'static str),
}

fn load<F: FlashRead>(
    flash: &mut F,
    map: &MemoryMap,
    layout: &Layout,
    opts: VerifyOpts,
    p: &Entry,
    staging: &mut [u8],
    tick: &mut dyn FnMut(),
) -> Result<(Plan, image::Verified), Fail> {
    let Some(mut st) = Staging::new(layout.window, map, staging) else {
        return Err(Fail::Reason(Reason::Segment, "staging smaller than the window"));
    };
    let v = image::verify_into(flash, p.offset, p.size, opts, tick, &mut st).map_err(Fail::Image)?;
    if st.stray != 0 {
        return Err(Fail::Reason(Reason::Segment, "data outside the window"));
    }
    let plan = handoff::plan(layout, &v, map).map_err(Fail::Load)?;
    Ok((plan, v))
}

fn sha8(d: [u8; 32]) -> [u8; 8] {
    let mut s = [0u8; 8];
    s.copy_from_slice(&d[..8]);
    s
}

/// The skip reason for an image error (#615: SHA, HEADER, SEGMENT, ERASED).
pub fn reason_of(e: ImageError) -> Reason {
    match e {
        ImageError::BadMagic(0xFF) => Reason::Erased,
        ImageError::BadChecksum | ImageError::BadHash => Reason::Sha,
        ImageError::NotLoadable { .. } => Reason::Segment,
        _ => Reason::Header,
    }
}

fn read_bootstate<F: FlashRead, C: Console>(flash: &mut F, table: &Table, con: &mut C) -> Option<Record> {
    let Some(p) = table.find(layout::TYPE_DATA, layout::SUBTYPE_BOOTSTATE) else {
        con.line("bootstate: no partition, both slots UNKNOWN");
        return None;
    };
    let mut raw = [[0u8; bootstate::RECORD_LEN]; 2];
    let ok = p.size >= 2 * bootstate::SECTOR
        && (0..2).all(|i| flash.read(p.offset + i as u32 * bootstate::SECTOR, &mut raw[i]).is_ok());
    let picked = if ok { bootstate::pick(&raw[0], &raw[1]) } else { None };
    let Some((r, sector)) = picked else {
        con.line("bootstate: no valid record, both slots UNKNOWN");
        return None;
    };
    con.puts("bootstate: seq ");
    con.dec(r.seq);
    con.puts(if sector == 0 { " (A)" } else { " (B)" });
    con.puts(" preferred ");
    con.dec(r.preferred as u32);
    con.puts(" attempts ");
    con.dec(r.attempts);
    con.put(b'\n');
    Some(r)
}

fn read_table<F: FlashRead>(flash: &mut F, offset: u32) -> Result<Table, PartError> {
    let mut buf = [0u8; partition::TABLE_LEN];
    flash.read(offset, &mut buf).map_err(|_| PartError::Empty)?;
    partition::parse(&buf)
}

fn print_table<C: Console>(con: &mut C, t: &Table) {
    for e in t.entries() {
        con.puts("part ");
        con.name(&e.name);
        con.puts(" type ");
        con.hex_bytes(&[e.ptype, e.subtype]);
        con.puts(" off ");
        con.hex32(e.offset);
        con.puts(" size ");
        con.hex32(e.size);
        con.put(b'\n');
    }
    con.line(if t.md5_checked { "table md5 ok" } else { "table has no md5 entry" });
}

fn print_ok<C: Console>(con: &mut C, v: &image::Verified) {
    con.puts(": OK len ");
    con.hex32(v.image_len);
    con.puts(" segs ");
    con.dec(v.segment_count as u32);
    con.puts(" entry ");
    con.hex32(v.entry);
    con.puts(" sha256 ");
    con.hex_bytes(&v.sha256);
    con.put(b'\n');
}

/// Print the reason line; return the skip reason.
fn print_fail<C: Console>(con: &mut C, f: Fail) -> Reason {
    match f {
        Fail::Image(ImageError::NotLoadable { index, class }) | Fail::Load(LoadError::Segment { index, class }) => {
            con.puts("not loadable by this stage, segment ");
            con.dec(index as u32);
            con.puts(" is ");
            con.line(class_name(class));
            Reason::Segment
        }
        Fail::Image(e) => {
            con.line(image_err(e));
            reason_of(e)
        }
        Fail::Load(LoadError::EntryOutsideSegments) => {
            con.line("entry outside the segments");
            Reason::Segment
        }
        Fail::Reason(r, why) => {
            con.line(why);
            r
        }
    }
}

fn eff_name(e: Eff) -> &'static str {
    match e {
        Eff::Unknown => "UNKNOWN",
        Eff::Empty => "EMPTY",
        Eff::Trial => "TRIAL",
        Eff::Good => "GOOD",
        Eff::Bad => "BAD",
    }
}

fn class_name(c: SegClass) -> &'static str {
    match c {
        SegClass::Ram => "ram",
        SegClass::Mapped => "flash-mapped",
        SegClass::Forbidden => "forbidden (handoff page or ROM memory)",
        SegClass::Overflow => "overflow",
        SegClass::Unaligned => "unaligned load address",
        SegClass::Outside => "outside the map",
    }
}

fn part_err(e: PartError) -> &'static str {
    match e {
        PartError::BadMagic(_) => "bad entry magic",
        PartError::TooMany => "too many entries",
        PartError::BadMd5 => "md5 mismatch",
        PartError::BadRange(_) => "bad offset or size",
        PartError::Empty => "empty table or flash read failed",
    }
}

fn image_err(e: ImageError) -> &'static str {
    match e {
        ImageError::NotLoadable { .. } => "not loadable by this stage",
        ImageError::Flash => "flash read",
        ImageError::BadMagic(0xFF) => "erased (no image)",
        ImageError::BadMagic(_) => "bad magic",
        ImageError::BadSegmentCount(_) => "bad segment count",
        ImageError::WrongChip(_) => "wrong chip id",
        ImageError::SegmentUnaligned => "segment length not a multiple of 4",
        ImageError::TooLong => "runs past the partition",
        ImageError::BadChecksum => "checksum",
        ImageError::BadHashFlag(_) => "bad hash flag",
        ImageError::BadHash => "sha256 mismatch",
        ImageError::NoHash => "no appended sha256",
    }
}

/// The reason line for `NoBoot`, after "no bootable slot: ".
pub fn reason(e: NoBoot) -> &'static str {
    match e {
        NoBoot::Table(_) => "no partition table",
        NoBoot::NoSlots => "the table has no kernel slot",
        NoBoot::AllFailed(_) => "every slot failed (reasons above)",
        NoBoot::Staging => "staging buffer smaller than the window",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstate::{SlotRecord, State};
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

    const CFG: BootConfig = BootConfig { chip_id: 18, table_offset: 0x8000, backstop: 0 };

    fn kernel(fill: u8) -> Vec<u8> {
        build_image(0x4FF1_0000, &[(0x4FF1_0000, vec![fill; 64]), (0x4FF3_0000, vec![4u8; 256])], true)
    }

    fn sha8_of(img: &[u8]) -> [u8; 8] {
        img[img.len() - 32..img.len() - 24].try_into().unwrap()
    }

    /// The v3 layout: table, optional bootstate sector A, kernel_a, kernel_b.
    fn v3(a: &[u8], b: &[u8], rec: Option<Record>) -> VecFlash {
        let t = layout::table_bytes();
        let bs = rec.map_or_else(
            || vec![0xFF; 72],
            |r| {
                let mut b = r.to_bytes();
                for _ in 0..r.attempts {
                    let (i, v) = bootstate::next_attempt(&b).unwrap();
                    b[i] = v;
                }
                b.to_vec()
            },
        );
        VecFlash::sparse(0x43_0000, &[(0x8000, &t), (0x9000, &bs), (0x1_0000, a), (0x21_0000, b)])
    }

    fn run(f: &mut VecFlash, backstop: u32) -> (Result<Chosen, NoBoot>, String) {
        let mut c = Buf(Vec::new());
        let mut buf = vec![0u8; (STAGING.end - STAGING.start) as usize];
        let r = select(f, &mut c, &MAP, &LAYOUT, BootConfig { backstop, ..CFG }, &mut buf, &mut || {});
        (r, String::from_utf8(c.0).unwrap())
    }

    fn rec(pref: u8, s: [(State, [u8; 8]); 2], attempts_bits: u32) -> Record {
        let slot = |(state, sha8)| SlotRecord { state, bad_reason: Reason::None, sha8 };
        Record { seq: 9, preferred: pref, slots: [slot(s[0]), slot(s[1])], attempts: attempts_bits }
    }

    #[test]
    fn a_dev_write_without_bootstate_boots_kernel_a_unknown() {
        let (r, t) = run(&mut v3(&kernel(1), &kernel(2), None), 0);
        let c = r.unwrap();
        assert_eq!(c.info.slot, 0);
        assert_eq!(c.info.flags, bootinfo::FLAG_UNKNOWN);
        assert_eq!(c.info.layout_id, 1);
        assert_eq!(c.info.partition_offset, 0x1_0000);
        assert_eq!(c.backstop, 0);
        assert!(t.contains("layout id 1\n"), "{t}");
        assert!(t.contains("bootstate: no valid record"), "{t}");
    }

    #[test]
    fn a_corrupt_preferred_slot_falls_back_and_reports_sha() {
        let a = kernel(1);
        let b = kernel(2);
        let mut bad = a.clone();
        bad[5] ^= 0x10; // header entry byte: checksum holds, SHA-256 does not
        let r = rec(0, [(State::Good, sha8_of(&a)), (State::Good, sha8_of(&b))], 0);
        let (res, t) = run(&mut v3(&bad, &b, Some(r)), 0);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (1, 0, Reason::Sha as u8));
        assert_eq!(c.info.flags, bootinfo::FLAG_FALLBACK);
        assert!(t.contains("load kernel_a: FAIL sha256 mismatch"), "{t}");
        assert!(t.contains("load kernel_b: OK"), "{t}");
    }

    #[test]
    fn a_trial_counts_attempts_and_the_backstop() {
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(1, [(State::Good, sha8_of(&a)), (State::Trial, sha8_of(&b))], 1);
        let (res, _) = run(&mut v3(&a, &b, Some(r)), 0);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.flags, c.info.attempts), (1, bootinfo::FLAG_TRIAL, 1));
        assert_eq!(select::backstop_count(c.backstop, 9), 1);
        // two jumps whose bits never burned: the backstop says 3, the trial is over, kernel_a boots
        let store = select::backstop_next(select::backstop_next(c.backstop, 9, true, false), 9, true, false);
        let (res, _) = run(&mut v3(&a, &b, Some(r)), store);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (0, 1, Reason::Attempts as u8));
        assert_eq!(c.info.flags, bootinfo::FLAG_FALLBACK);
        // the count survives the fallback boot: the next boot still sees the trial exhausted (review-615 M1)
        assert_eq!(c.backstop, store);
        let (res, _) = run(&mut v3(&a, &b, Some(r)), c.backstop);
        assert_eq!(res.unwrap().info.slot, 0);
    }

    #[test]
    fn a_rewritten_bad_slot_is_unknown_again() {
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(0, [(State::Bad, [0x55; 8]), (State::Good, sha8_of(&b))], 0);
        let (res, t) = run(&mut v3(&a, &b, Some(r)), 0);
        assert_eq!(res.unwrap().info.slot, 0);
        assert!(t.contains("slot 0 UNKNOWN"), "{t}");
    }

    #[test]
    fn only_bad_slots_boot_safe_and_nothing_verifying_is_no_boot() {
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(0, [(State::Bad, sha8_of(&a)), (State::Bad, sha8_of(&b))], 0);
        let c = run(&mut v3(&a, &b, Some(r)), 0).0.unwrap();
        assert_eq!((c.info.slot, c.info.flags), (0, bootinfo::FLAG_SAFE));
        let v2 = build_image(0x4200_0020, &[(0x4200_0020, vec![1u8; 64])], true);
        let (res, t) = run(&mut v3(&v2, &[], None), 0);
        assert_eq!(res.err(), Some(NoBoot::AllFailed([Some(Reason::Segment), Some(Reason::Erased)])));
        assert!(t.contains("segment 0 is flash-mapped"), "{t}");
    }

    #[test]
    fn todays_v2_table_still_boots_with_layout_id_0() {
        // ota_0 at 0x20000 is an IDF image, ota_1 at 0x420000 a v3 kernel: no bootstate partition
        let v2 = build_image(0x4200_0020, &[(0x4200_0020, vec![1u8; 64])], true);
        let k = kernel(3);
        let t = table_bytes(true);
        let mut f = VecFlash::sparse(0x80_0000, &[(0x8000, &t), (0x2_0000, &v2), (0x42_0000, &k)]);
        let (res, txt) = run(&mut f, 0);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.layout_id, c.info.skipped_slot), (1, 0, 0));
        assert_eq!(c.info.skip_reason, Reason::Segment as u8);
        assert!(txt.contains("bootstate: no partition"), "{txt}");
        assert!(txt.contains("layout id 0 (not the v3 layout"), "{txt}");
    }

    #[test]
    fn no_table_no_boot() {
        let (r, t) = run(&mut VecFlash::sparse(0x10000, &[]), 0);
        assert!(matches!(r, Err(NoBoot::Table(_))), "{r:?}");
        assert!(t.contains("FAIL partition table"), "{t}");
    }
}
