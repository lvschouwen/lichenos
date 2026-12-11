//! The boot path (#615 boot contract): read the partition table and bootstate, classify both kernel slots (the header
//! walk gives each slot's claimed digest for the UNKNOWN rule), order them (`select`), and verify candidates in order
//! while staging them, until one verifies, stages without strays and plans. No bootable slot returns the reason.
//! Read-only: flash reads are the only I/O, and the only memory written is the staging buffer the caller hands in.
use crate::bootinfo::{self, BootInfo};
use crate::bootstate::{self, Reason, Record, State};
use crate::console::Console;
use crate::crashloop;
use crate::flash::FlashRead;
use crate::handoff::{self, Layout, Plan, Staging};
use crate::image::{self, ClaimError, ImageError, LoadError, VerifyOpts};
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
    /// The LP_STORE backstop value this boot found (`select::Backstop`).
    pub backstop: u32,
    /// The kernel's crash record words as this boot found them, [LP_STORE12, LP_STORE14] (#681 `crashloop`).
    pub crash: [u32; 2],
    /// Core 0's raw reset reason.
    pub reset_reason: u32,
    /// The flash chip's JEDEC id (manufacturer << 16 | type << 8 | capacity), None when it could not be read.
    pub jedec: Option<u32>,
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
    /// Clear the kernel's crash record (LP_STORE12/14) before the jump: this boot starts a new run (`crashloop`).
    pub clear_crash: bool,
    /// Else the words to write there (#696, `crashloop::store_next`): an RWDT reset counted, or a this-boot mark cleared.
    pub crash_write: Option<[u32; 2]>,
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
    /// The table ends past the flash chip's JEDEC capacity (#662): its partitions would alias.
    Capacity,
}

/// The diagnostic prints beyond the production lines (#784): the `verbose` feature, compiled out otherwise (its strings
/// and code are dead and removed).
const VERBOSE: bool = cfg!(feature = "verbose");

pub fn select<F: FlashRead, C: Console>(
    flash: &mut F,
    con: &mut C,
    map: &MemoryMap,
    layout: &Layout,
    cfg: BootConfig,
    staging: &mut [u8],
    tick: &mut dyn FnMut(),
) -> Result<Chosen, NoBoot> {
    if VERBOSE {
        con.line("step: partition table");
    }
    let mut table = Table::empty();
    read_table(flash, cfg.table_offset, &mut table).map_err(|e| {
        con.puts("FAIL partition table: ");
        con.line(part_err(e));
        NoBoot::Table(e)
    })?;
    if VERBOSE {
        print_table(con, &table);
    }
    check_capacity(con, &table, cfg.jedec)?;
    let layout_id = if layout::matches(&table) { layout::LAYOUT_ID } else { 0 };
    con.puts("layout id ");
    con.dec(layout_id);
    con.line(if layout_id == 0 { " (not the v3 layout: the kernel must not write bootstate)" } else { "" });
    let slots =
        [table.find(layout::TYPE_APP, layout::SUBTYPE_OTA_0), table.find(layout::TYPE_APP, layout::SUBTYPE_OTA_1)];
    if slots.iter().all(Option::is_none) {
        return Err(NoBoot::NoSlots);
    }
    if VERBOSE {
        con.line("step: bootstate");
    }
    let rec = read_bootstate(flash, &table, con);
    let mut claims = [Err(ClaimError::Invalid); 2];
    let mut eff = [Eff::Unknown; 2];
    for i in 0..2 {
        if let Some(p) = slots[i] {
            claims[i] = claim(flash, p);
        }
        eff[i] = select::effective(rec.as_ref(), i, claims[i].ok().map(sha8));
        con.puts("slot ");
        con.dec(i as u32);
        con.put(b' ');
        con.puts(eff_name(eff[i]));
        // the recorded corruption mark the stage re-verifies (#697), so the boot log still shows it
        if rec.as_ref().is_some_and(|r| r.slots[i].state == State::Bad && r.slots[i].bad_reason.corrupt()) {
            con.puts(" (BAD corrupt, re-verify)");
        }
        con.puts(" claim ");
        match claims[i] {
            Ok(c) => con.hex_bytes(&c[..8]),
            Err(ClaimError::Flash) => con.puts("flash read failed"),
            Err(ClaimError::Invalid) => con.puts("none"),
        }
        con.put(b'\n');
    }
    let present = slots.map(|s| s.is_some());
    let seen = crashloop::Seen::read(eff, present, rec.as_ref(), cfg.backstop, cfg.crash, cfg.reset_reason);
    let back = seen.back;
    con.puts("backstop: trial ");
    con.dec(back.trial);
    con.puts(" jumps ");
    con.dec(back.jumps[0]);
    con.put(b' ');
    con.dec(back.jumps[1]);
    con.put(b'\n');
    let normal = seen.normal();
    let opts = VerifyOpts { chip_id: cfg.chip_id, require_hash: true };
    let mut last: Option<(Plan, image::Verified)> = None;
    let mut verify = |s: u8| -> Result<(), Reason> {
        // the watchdog, between slots as well as per chunk
        tick();
        // never: `Seen::normal` drops a slot without a partition and `crashloop` never tries one (review-681 L2)
        let Some(p) = slots[s as usize] else { return Err(Reason::None) };
        if VERBOSE {
            con.puts("step: load ");
            con.name(&p.name);
            con.put(b'\n');
        }
        let r = load(flash, map, layout, opts, p, staging, tick).and_then(|(plan, v)| match claims[s as usize] {
            Ok(c) if sha8(c) == sha8(v.sha256) => Ok((plan, v)),
            // the state was chosen without the claim: a read error, not a corrupt image (review-615b M2)
            Err(ClaimError::Flash) => Err(Fail::Reason(Reason::Flash, "the claim walk hit a flash read error")),
            _ => Err(Fail::Reason(Reason::Sha, "verified digest differs from the claimed one")),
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
    let n = select::choose(&normal, &mut verify).map_err(NoBoot::AllFailed)?;
    // The crash-loop policy on top of the normal choice (#681): it may stage the other slot, then the normal one again.
    let fin = crashloop::finish(n, &seen, &mut verify).map_err(|e| {
        let mut r = [None; 2];
        r[n.slot as usize & 1] = Some(e);
        NoBoot::AllFailed(r)
    })?;
    print_crash(con, &cfg, &fin.plan);
    let (plan, v) = last.ok_or(NoBoot::Staging)?;
    let choice = fin.choice;
    let p = slots[choice.slot as usize].ok_or(NoBoot::NoSlots)?;
    if crashloop::hint(fin.plan.count, choice.mode.safe) {
        con.line("LBOOT: crash loop, booting SAFE. Recover over USB: hold BOOT and press RESET for ROM download mode");
    }
    let (skipped_slot, skip_reason) = choice.skipped.map_or((bootinfo::SKIPPED_NONE, 0), |(s, r)| (s, r as u8));
    // The image the skip is about, so the kernel's BAD binds it (#665); zero without a skip or a claim.
    let skipped_sha8 = choice.skipped.and_then(|(s, _)| claims[s as usize & 1].ok()).map_or([0; 8], sha8);
    let info = BootInfo {
        slot: choice.slot,
        flags: fin.flags,
        attempts: seen.attempts.min(0xFF) as u8,
        skipped_slot,
        skip_reason,
        partition_offset: p.offset,
        partition_size: p.size,
        image_len: v.image_len,
        entry: v.entry,
        sha256: v.sha256,
        bootstate_seq: seen.seq,
        layout_id,
        skipped_sha8,
        ..BootInfo::default()
    };
    Ok(Chosen {
        choice,
        plan,
        info,
        backstop: fin.backstop,
        clear_crash: fin.clear_crash,
        crash_write: fin.crash_write,
    })
}

/// The crash line (#681): what the store and the reset reason said, and the count the policy used.
fn print_crash<C: Console>(con: &mut C, cfg: &BootConfig, p: &crashloop::Plan) {
    con.puts("crash: store ");
    con.hex32(cfg.crash[0]);
    con.put(b' ');
    con.hex32(cfg.crash[1]);
    con.puts(" count ");
    con.dec(p.crashes.stored);
    con.puts(" rst ");
    con.dec(cfg.reset_reason);
    con.puts(" -> ");
    con.dec(p.count);
    // #696: which RWDT case this was (review-696 L2): counted as a hang here, or the recorded crash's own tail
    con.line(if p.crashes.fresh {
        " (new run: the store is cleared)"
    } else if p.crashes.rwdt {
        " (RWDT reset: a hang, +1)"
    } else if crashloop::RWDT_RESETS.contains(&cfg.reset_reason) {
        " (RWDT reset: the recorded crash's tail, +0)"
    } else {
        ""
    });
}

/// The flash capacity a JEDEC id names (2^capacity code bytes), None for an unreadable or implausible id: then the
/// stage boots without the check (#662).
pub fn jedec_capacity(id: u32) -> Option<u32> {
    let code = id & 0xFF;
    if id == 0 || id == 0xFF_FFFF || !(0x10..=0x1F).contains(&code) {
        return None;
    }
    Some(1 << code)
}

/// RDID reads before the id counts (review-681 M1).
pub const JEDEC_READS: usize = 3;

/// The JEDEC id from `JEDEC_READS` reads of `read` (one RDID transaction each, None when it did not finish), None
/// unless every read finished, all agree and `jedec_capacity` accepts the id. One noisy read must never refuse the
/// table: a refusal sends the badge to download mode, so anything doubtful boots without the capacity check. Stops at
/// the first unfinished read (a transaction may still be in flight; no second one is started).
pub fn jedec_agreed(read: &mut dyn FnMut() -> Option<u32>) -> Option<u32> {
    let first = read()?;
    for _ in 1..JEDEC_READS {
        if read()? != first {
            return None;
        }
    }
    jedec_capacity(first).map(|_| first)
}

/// #662: refuse a table whose last partition ends past the chip (its partitions would alias onto lower ones).
fn check_capacity<C: Console>(con: &mut C, table: &Table, jedec: Option<u32>) -> Result<(), NoBoot> {
    let end = table.entries().iter().map(|e| e.offset.saturating_add(e.size)).max().unwrap_or(0);
    con.puts("flash: jedec ");
    let Some(cap) = jedec.and_then(jedec_capacity) else {
        con.line("unknown, capacity not checked");
        return Ok(());
    };
    con.hex32(jedec.unwrap_or(0));
    con.puts(" capacity ");
    con.hex32(cap);
    con.puts(" table end ");
    con.hex32(end);
    if end > cap {
        con.line(": FAIL the table ends past the chip");
        return Err(NoBoot::Capacity);
    }
    // the line ends here in production; " ok" is a diagnostic
    con.line(if VERBOSE { " ok" } else { "" });
    Ok(())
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

/// Header walks per slot before a read error counts (review-615b M2: the walk is a few small reads).
const CLAIM_TRIES: u32 = 3;

/// The slot's claimed digest; a read error is retried.
fn claim<F: FlashRead>(flash: &mut F, p: &Entry) -> Result<[u8; 32], ClaimError> {
    let mut r = Err(ClaimError::Flash);
    for _ in 0..CLAIM_TRIES {
        r = image::claimed_digest(flash, p.offset, p.size);
        if r != Err(ClaimError::Flash) {
            break;
        }
    }
    r
}

/// The skip reason for an image error (#615: SHA, HEADER, SEGMENT, ERASED; FLASH for a read error, review-615b M2).
pub fn reason_of(e: ImageError) -> Reason {
    match e {
        ImageError::Flash => Reason::Flash,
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
    // Each sector on its own (review-615b M2): a failed read is an erased sector, so it cannot drop the other record.
    let mut raw = [[0xFFu8; bootstate::RECORD_LEN]; 2];
    if p.size >= 2 * bootstate::SECTOR {
        for (i, r) in raw.iter_mut().enumerate() {
            if flash.read(p.offset + i as u32 * bootstate::SECTOR, r).is_err() {
                r.fill(0xFF);
                con.puts("bootstate: sector read failed, as erased: ");
                con.line(if i == 0 { "A" } else { "B" });
            }
        }
    }
    let picked = bootstate::pick(&raw[0], &raw[1]);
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

#[inline(never)]
fn read_table<F: FlashRead>(flash: &mut F, offset: u32, table: &mut Table) -> Result<(), PartError> {
    let mut buf = [0u8; partition::TABLE_LEN];
    if flash.read(offset, &mut buf).is_err() {
        table.clear();
        return Err(PartError::Empty);
    }
    partition::parse_into(&buf, table)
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
    if VERBOSE {
        con.puts(" sha256 ");
        con.hex_bytes(&v.sha256);
    }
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
        NoBoot::Capacity => "the partition table ends past the flash chip (JEDEC capacity)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstate::{SlotRecord, State};
    use crate::handoff::tests::{LAYOUT, MAP, STAGING};
    use crate::mem::Range;
    use crate::partition::tests::{entry_bytes, table_bytes};
    use crate::select::Backstop;
    use crate::testutil::{build_image, FlakyFlash, VecFlash};
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    struct Buf(Vec<u8>);
    impl Console for Buf {
        fn put(&mut self, b: u8) {
            self.0.push(b);
        }
    }

    const CFG: BootConfig = BootConfig {
        chip_id: 18,
        table_offset: 0x8000,
        backstop: 0,
        crash: [0, 0],
        reset_reason: 1,
        jedec: Some(0xEF_4018),
    };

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
        VecFlash::sparse(0x63_0000, &[(0x8000, &t), (0x9000, &bs), (0x1_0000, a), (0x61_0000, b)])
    }

    fn run<F: FlashRead>(f: &mut F, backstop: u32) -> (Result<Chosen, NoBoot>, String) {
        run_cfg(f, BootConfig { backstop, ..CFG })
    }

    fn run_cfg<F: FlashRead>(f: &mut F, cfg: BootConfig) -> (Result<Chosen, NoBoot>, String) {
        let mut c = Buf(Vec::new());
        let mut buf = vec![0u8; (STAGING.end - STAGING.start) as usize];
        let r = select(f, &mut c, &MAP, &LAYOUT, cfg, &mut buf, &mut || {});
        (r, String::from_utf8(c.0).unwrap())
    }

    /// The kernel's crash record words with `count` (kcore `Record::encode`; tests/crash_loop.rs pins the format).
    fn crash_words(count: u32) -> [u32; 2] {
        let high = 0xC7 << 24 | count << 20 | 1 << 18 | 2 << 4;
        let x = high ^ 0x5A5A;
        [high | ((x ^ (x >> 4) ^ (x >> 8) ^ (x >> 12)) & 0xF), 0]
    }

    #[test]
    fn the_crash_count_makes_the_boot_safe_then_the_other_slot() {
        // #681 through the whole boot path: both GOOD, slot 0 preferred
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(0, [(State::Good, sha8_of(&a)), (State::Good, sha8_of(&b))], 0);
        let at = |n: u32, rst: u32| {
            run_cfg(&mut v3(&a, &b, Some(r)), BootConfig { crash: crash_words(n), reset_reason: rst, ..CFG })
        };
        assert_eq!(crashloop::stored_count(crash_words(4)), 4);
        let (c, t) = at(2, 3);
        let c = c.unwrap();
        assert_eq!((c.info.slot, c.info.flags, c.clear_crash), (0, 0, false));
        assert!(t.contains("crash: store "), "{t}");
        assert!(t.contains(" count 2 rst 3 -> 2\n"), "{t}");
        // 2 stored + this boot follows an RWDT reset = 3: SAFE, and the stage writes that count (#696)
        let (c, t) = at(2, 9);
        let c = c.unwrap();
        assert_eq!(c.crash_write.map(crashloop::stored_count), Some(3));
        assert_eq!(at(2, 3).0.unwrap().crash_write, None, "no RWDT reset, no mark: nothing to write");
        assert_eq!((c.info.slot, c.info.flags), (0, bootinfo::FLAG_SAFE | bootinfo::FLAG_CRASH));
        assert!(t.contains("-> 3 (RWDT reset: a hang, +1)\n"), "{t}");
        // the boot before recorded its crash (the mark): the RWDT reset is its tail, only the mark is cleared
        let marked = [crash_words(2)[0], 1];
        let (c, t) = run_cfg(&mut v3(&a, &b, Some(r)), BootConfig { crash: marked, reset_reason: 9, ..CFG });
        let c = c.unwrap();
        assert_eq!((c.info.flags, c.crash_write), (0, Some(crash_words(2))));
        assert!(t.contains("-> 2 (RWDT reset: the recorded crash's tail, +0)\n"), "{t}");
        let c = at(6, 3).0.unwrap();
        assert_eq!((c.info.slot, c.info.flags), (1, bootinfo::FLAG_FALLBACK | bootinfo::FLAG_CRASH));
        assert_eq!((c.info.skipped_slot, c.info.skip_reason), (0, Reason::CrashLoop as u8));
        // nowhere better to go: SAFE with the hint
        let r = rec(0, [(State::Good, sha8_of(&a)), (State::Bad, sha8_of(&b))], 0);
        let (c, t) = run_cfg(&mut v3(&a, &b, Some(r)), BootConfig { crash: crash_words(7), ..CFG });
        assert_eq!(c.unwrap().info.flags, bootinfo::FLAG_SAFE | bootinfo::FLAG_CRASH);
        assert!(t.contains("LBOOT: crash loop, booting SAFE"), "{t}");
    }

    /// #784: the production boot log keeps slot selection, the load result, the crash and layout-id lines and the claim
    /// digest, and drops the progress lines, the partition table dump and the full image digest; the verbose build has
    /// both (it is the only place the dropped lines exist).
    #[test]
    fn production_and_verbose_logs() {
        let a = kernel(1);
        let b = kernel(2);
        let (r, t) = run(&mut v3(&a, &b, None), 0);
        assert!(r.is_ok(), "{t}");
        for kept in [
            "slot 0 ",
            " claim ",
            "layout id ",
            "backstop: trial ",
            "crash: store ",
            "load kernel_a: OK len ",
            " entry ",
        ] {
            assert!(t.contains(kept), "production keeps {kept:?}: {t}");
        }
        for dropped in [
            "step: partition table",
            "step: bootstate",
            "step: load ",
            "part kernel_a type",
            "table md5 ok",
            " sha256 ",
        ] {
            assert_eq!(t.contains(dropped), VERBOSE, "{dropped:?} is a verbose line: {t}");
        }
    }

    /// #784 L4 (accepted): a table without its MD5 entry still boots (old tables); production says nothing about it, the
    /// verbose bench build reports it.
    #[test]
    fn a_table_without_an_md5_entry_boots_silently_and_verbose_reports_it() {
        let a = kernel(1);
        let b = kernel(2);
        let mut t = layout::table_bytes();
        let at = t.windows(2).position(|w| w == [0xEB, 0xEB]).unwrap();
        t[at..at + 32].fill(0xFF);
        let f = VecFlash::sparse(0x63_0000, &[(0x8000, &t), (0x9000, &[0xFF; 72]), (0x1_0000, &a), (0x61_0000, &b)]);
        let (r, log) = run(&mut { f }, 0);
        assert!(r.is_ok(), "{log}");
        assert_eq!(log.contains("table has no md5 entry"), VERBOSE, "{log}");
        assert!(!log.contains("table md5 ok"), "{log}");
        // with its entry: no "no md5" line in any build, and "table md5 ok" only in the verbose one
        let (_r, log) = run(&mut v3(&a, &b, None), 0);
        assert!(!log.contains("table has no md5 entry"), "{log}");
        assert_eq!(log.contains("table md5 ok"), VERBOSE, "{log}");
    }

    #[test]
    fn a_trials_first_jump_clears_the_crash_store() {
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(1, [(State::Good, sha8_of(&a)), (State::Trial, sha8_of(&b))], 0);
        let (c, t) = run_cfg(&mut v3(&a, &b, Some(r)), BootConfig { crash: crash_words(5), ..CFG });
        let c = c.unwrap();
        assert_eq!((c.info.slot, c.info.flags, c.clear_crash, c.crash_write), (1, bootinfo::FLAG_TRIAL, true, None));
        assert!(t.contains("(new run: the store is cleared)"), "{t}");
    }

    #[test]
    fn a_table_past_the_jedec_capacity_is_refused() {
        // #662: the table ends past 8 MB; an 8 MB chip (capacity code 0x17) would alias it
        let a = kernel(1);
        let b = kernel(2);
        let (r, t) = run_cfg(&mut v3(&a, &b, None), BootConfig { jedec: Some(0xEF_4017), ..CFG });
        assert_eq!(r.err(), Some(NoBoot::Capacity));
        assert!(t.contains("flash: jedec 0x00ef4017 capacity 0x00800000 table end 0x00d50000: FAIL"), "{t}");
        // the badge's 16 MB chip is fine, and an id that names nothing is not checked
        let (r, t) = run_cfg(&mut v3(&a, &b, None), CFG);
        assert!(r.is_ok() && t.contains("capacity 0x01000000 table end 0x00d50000"), "{t}");
        assert_eq!(t.contains("table end 0x00d50000 ok"), VERBOSE, "the ok suffix is a verbose line: {t}");
        for id in [None, Some(0), Some(0xFF_FFFF), Some(0xEF_40FF), Some(0xEF_400F)] {
            let (r, t) = run_cfg(&mut v3(&a, &b, None), BootConfig { jedec: id, ..CFG });
            assert!(r.is_ok() && t.contains("flash: jedec unknown"), "{id:x?} {t}");
        }
        assert_eq!((jedec_capacity(0xEF_4018), jedec_capacity(0xC8_4019)), (Some(16 << 20), Some(32 << 20)));
    }

    #[test]
    fn the_jedec_id_counts_only_when_three_reads_agree() {
        // review-681 M1: a single read whose low byte lands in the plausible range must not refuse the table
        let reads = |seq: Vec<Option<u32>>| {
            let mut it = seq.into_iter();
            let mut n = 0;
            let id = jedec_agreed(&mut || {
                n += 1;
                it.next().flatten()
            });
            (id, n)
        };
        let ok = Some(0xEF_4018);
        assert_eq!(reads(vec![ok, ok, ok]), (ok, 3));
        assert_eq!(reads(vec![ok, Some(0xEF_4017), ok]), (None, 2), "a mismatch");
        assert_eq!(reads(vec![Some(0x12_3417), Some(0x55_0017), ok]), (None, 2));
        assert_eq!(reads(vec![ok, None, ok]), (None, 2), "a timeout ends the reads");
        assert_eq!(reads(vec![None, ok, ok]), (None, 1));
        assert_eq!(reads(vec![Some(0xFF_FFFF); 3]), (None, 3), "agreeing but implausible");
        assert_eq!(reads(vec![Some(0xEF_40FF); 3]), (None, 3));
    }

    // ---- #740: the window moved down; the stage boots kernels from either side of the move ----

    /// A kernel linked for the #740 window (0x4FF01000).
    fn new_kernel(fill: u8) -> Vec<u8> {
        build_image(0x4FF0_1000, &[(0x4FF0_1000, vec![fill; 64]), (0x4FF3_0000, vec![4u8; 256])], true)
    }

    /// `select` with its staging buffer, then the jump on a model of L2MEM, in the order hw.rs `jump` and the
    /// trampoline (boot.S) use: staging is in place, the trampoline and the BootInfo go to the plan's page, the
    /// trampoline's ROM call uses the stack below the BootInfo, then the copy runs (its stack use is after the copy
    /// on the badge; before it here, so a copy over the BootInfo or the stack would show). Returns the chosen boot
    /// and the memory.
    fn boot_on_model(f: &mut VecFlash, layout: &Layout, map: &MemoryMap) -> (Result<Chosen, NoBoot>, Vec<u8>) {
        const BASE: u32 = 0x4FF0_0000;
        let mut c = Buf(Vec::new());
        let mut buf = vec![0u8; (layout.staging.end - layout.staging.start) as usize];
        let r = select(f, &mut c, map, layout, CFG, &mut buf, &mut || {});
        let mut mem = vec![0xEEu8; 0xC_0000];
        let at = |a: u32| (a - BASE) as usize;
        let s = at(layout.staging.start);
        mem[s..s + buf.len()].copy_from_slice(&buf);
        if let Ok(ch) = &r {
            let p = ch.plan;
            mem[at(p.handoff)..at(p.handoff) + 0x300].fill(0x77);
            let bi = at(p.boot_info);
            mem[bi..bi + bootinfo::SIZE].copy_from_slice(&ch.info.to_bytes());
            mem[bi - handoff::TRAMP_STACK as usize..bi].fill(0x55);
            mem.copy_within(at(p.src)..at(p.src) + p.len as usize, at(p.dst));
        }
        (r, mem)
    }

    /// What a kernel's kmain finds: `recognise` at the address it accepts, on the model.
    fn kernel_reads(mem: &[u8], a1: u32, accepts: u32) -> Option<Result<BootInfo, bootinfo::BootInfoError>> {
        (a1 == accepts).then(|| {
            let o = (a1 - 0x4FF0_0000) as usize;
            BootInfo::from_bytes(mem[o..o + bootinfo::SIZE].try_into().unwrap())
        })
    }

    #[test]
    fn a_new_kernel_gets_the_new_bootinfo_and_its_whole_image() {
        let (a, b) = (new_kernel(1), new_kernel(2));
        let r = rec(1, [(State::Good, sha8_of(&a)), (State::Trial, sha8_of(&b))], 0);
        let (c, mem) = boot_on_model(&mut v3(&a, &b, Some(r)), &LAYOUT, &MAP);
        let c = c.unwrap();
        assert_eq!((c.plan.handoff, c.plan.boot_info), (0x4FF0_0000, bootinfo::ADDR_ESP32P4));
        let got = kernel_reads(&mem, c.plan.boot_info, bootinfo::ADDR_ESP32P4).unwrap().unwrap();
        assert_eq!((got.slot, got.flags), (1, bootinfo::FLAG_TRIAL));
        assert_eq!(&mem[0x1000..0x1040], &[2u8; 64][..], "the image at 0x4FF01000");
        assert_eq!(&mem[0x3_0000..0x3_0100], &[4u8; 256][..]);
        assert_eq!(mem[0x300], 0xEE, "the trampoline page past its code is untouched");
    }

    #[test]
    fn rollback_across_the_move_gives_the_old_kernel_its_old_bootinfo() {
        // migration step c: the new stage, kernel_b new and its trial out of attempts, kernel_a from before #740
        let (a, b) = (kernel(1), new_kernel(2));
        let r = rec(1, [(State::Good, sha8_of(&a)), (State::Trial, sha8_of(&b))], 0b111);
        let (c, mem) = boot_on_model(&mut v3(&a, &b, Some(r)), &LAYOUT, &MAP);
        let c = c.unwrap();
        assert_eq!((c.info.slot, c.info.skip_reason), (0, Reason::Attempts as u8));
        assert_eq!((c.plan.handoff, c.plan.dst, c.plan.boot_info), (0x4FF0_F000, 0x4FF1_0000, 0x4FF0_FC00));
        // the old kernel reads exactly 0x4FF0FC00 (its ADDR_ESP32P4): the BootInfo is there, not under the copy
        let got = kernel_reads(&mem, c.plan.boot_info, bootinfo::ADDR_ESP32P4_LEGACY).unwrap().unwrap();
        assert_eq!((got.slot, got.flags), (0, bootinfo::FLAG_FALLBACK));
        assert_eq!(kernel_reads(&mem, c.plan.boot_info, bootinfo::ADDR_ESP32P4), None, "a new kernel would not");
        assert_eq!(&mem[0x1_0000..0x1_0040], &[1u8; 64][..], "the image at 0x4FF10000");
        assert_eq!(mem[0x1000], 0xEE, "nothing copied below the old window");
    }

    #[test]
    fn the_new_stage_boots_old_kernels_in_both_slots_as_before() {
        // migration step a: the stage first, both slots still pre-#740, a trial on kernel_b
        let (a, b) = (kernel(1), kernel(2));
        let r = rec(1, [(State::Good, sha8_of(&a)), (State::Trial, sha8_of(&b))], 0);
        let (c, mem) = boot_on_model(&mut v3(&a, &b, Some(r)), &LAYOUT, &MAP);
        let c = c.unwrap();
        let got = kernel_reads(&mem, c.plan.boot_info, bootinfo::ADDR_ESP32P4_LEGACY).unwrap().unwrap();
        assert_eq!((got.slot, got.flags), (1, bootinfo::FLAG_TRIAL));
        assert_eq!(&mem[0x1_0000..0x1_0040], &[2u8; 64][..]);
    }

    #[test]
    fn an_old_stage_refuses_a_new_kernel_and_boots_the_other_slot() {
        // the badge's stage before #740 with kernel_b already new (the wrong order): kernel_b is refused at its
        // first segment and kernel_a (old) boots with its own BootInfo; with both slots new, nothing boots
        use crate::handoff::tests::OLD_MAP;
        let old_reserved = [Range::new(0x4FF3_ABD0, 0x4FF4_0000), Range::new(0x4FF8_0000, 0x4FFC_0000)];
        let old = Layout {
            window: Range::new(0x4FF1_0000, 0x4FF3_ABD0),
            staging: Range::new(0x4FF4_0000, 0x4FF6_ABD0),
            handoff: Range::new(0x4FF0_F000, 0x4FF1_0000),
            stage: Range::new(0x4FF2_8ED0, 0x4FF3_ABD0),
            reserved: &old_reserved,
            legacy: None,
        };
        let (a, b) = (kernel(1), new_kernel(2));
        let r = rec(1, [(State::Good, sha8_of(&a)), (State::Trial, sha8_of(&b))], 0);
        let (c, mem) = boot_on_model(&mut v3(&a, &b, Some(r)), &old, &OLD_MAP);
        let c = c.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (0, 1, Reason::Segment as u8));
        let got = kernel_reads(&mem, c.plan.boot_info, bootinfo::ADDR_ESP32P4_LEGACY).unwrap().unwrap();
        assert_eq!(got.flags, bootinfo::FLAG_FALLBACK);
        let (c, _) = boot_on_model(&mut v3(&new_kernel(1), &b, Some(r)), &old, &OLD_MAP);
        assert_eq!(c.err(), Some(NoBoot::AllFailed([Some(Reason::Segment), Some(Reason::Segment)])));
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
        assert_eq!(c.info.skipped_sha8, [0; 8], "nothing skipped");
        assert_eq!(c.info.layout_id, layout::LAYOUT_ID);
        assert_eq!(c.info.partition_offset, 0x1_0000);
        assert_eq!(Backstop::decode(c.backstop, 0), Backstop { trial: 0, jumps: [1, 0] }, "an UNKNOWN jump counts");
        assert!(t.contains("layout id 3\n"), "{t}");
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
        // the claim of the image that failed (its appended digest), for the kernel's BAD binding (#665)
        assert_eq!(c.info.skipped_sha8, sha8_of(&a));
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
        assert_eq!(Backstop::decode(c.backstop, 9).trial, 1);
        // two jumps whose bits never burned: the backstop says 3, the trial is over, kernel_a boots
        let store = select::backstop_next(select::backstop_next(c.backstop, 9, 1, true), 9, 1, true);
        let (res, t) = run(&mut v3(&a, &b, Some(r)), store);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (0, 1, Reason::Attempts as u8));
        assert_eq!(c.info.skipped_sha8, sha8_of(&b));
        assert_eq!(c.info.flags, bootinfo::FLAG_FALLBACK);
        assert!(t.contains("backstop: trial 3 jumps 0 0\n"), "{t}");
        // the trial count survives the fallback boot: the next boot still sees the trial exhausted (review-615 M1)
        assert_eq!(Backstop::decode(c.backstop, 9), Backstop { trial: 3, jumps: [1, 0] });
        let (res, _) = run(&mut v3(&a, &b, Some(r)), c.backstop);
        assert_eq!(res.unwrap().info.slot, 0);
    }

    #[test]
    fn three_unconfirmed_jumps_fall_to_the_other_slot() {
        // review-615b C3: no kernel confirms the boot, so every warm reset counts
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(0, [(State::Good, sha8_of(&a)), (State::Good, sha8_of(&b))], 0);
        let mut store = 0;
        let mut slots = Vec::new();
        for _ in 0..8 {
            let c = run(&mut v3(&a, &b, Some(r)), store).0.unwrap();
            slots.push((c.info.slot, c.info.flags, c.info.skipped_slot, c.info.skip_reason));
            store = c.backstop;
        }
        let (fb, un, safe) = (bootinfo::FLAG_FALLBACK, Reason::Unconfirmed as u8, bootinfo::FLAG_SAFE);
        let normal = (0, 0, bootinfo::SKIPPED_NONE, 0);
        let fell = (1, fb, 0, un);
        let both = (0, safe | bootinfo::FLAG_CRASH, bootinfo::SKIPPED_NONE, 0); // the jumps are a crash count too (#681)
        assert_eq!(slots, [normal, normal, normal, fell, fell, fell, both, both]);
        // the kernel's confirm gives the slots their jumps back
        let c = run(&mut v3(&a, &b, Some(r)), select::BACKSTOP_CONFIRMED).0.unwrap();
        assert_eq!((c.info.slot, c.info.flags), (0, 0));
        // a dev write (no bootstate) loops the same way: UNKNOWN jumps count too
        let mut store = 0;
        for _ in 0..3 {
            store = run(&mut v3(&a, &b, None), store).0.unwrap().backstop;
        }
        let c = run(&mut v3(&a, &b, None), store).0.unwrap();
        assert_eq!((c.info.slot, c.info.flags), (1, fb | bootinfo::FLAG_UNKNOWN));
    }

    #[test]
    fn a_flash_read_error_is_never_reported_as_corruption() {
        // review-615b M2. A transient error in the claim walk is retried: kernel_a boots.
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(0, [(State::Good, sha8_of(&a)), (State::Good, sha8_of(&b))], 0);
        let mut f = FlakyFlash { inner: v3(&a, &b, Some(r)), bad: (0x1_0000, 0x1_0018), fails: 2 };
        let c = run(&mut f, 0).0.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot), (0, bootinfo::SKIPPED_NONE));
        // a read error in the image body: FLASH, not HEADER (the kernel does not mark FLASH BAD)
        let mut f = FlakyFlash { inner: v3(&a, &b, Some(r)), bad: (0x1_0028, 0x1_002C), fails: 100 };
        let (res, t) = run(&mut f, 0);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (1, 0, Reason::Flash as u8));
        assert!(t.contains("load kernel_a: FAIL flash read"), "{t}");
        // a claim walk that keeps failing, then a good verify: FLASH, not SHA
        let mut f = FlakyFlash { inner: v3(&a, &b, Some(r)), bad: (0x1_0000, 0x1_0018), fails: 3 };
        let (res, t) = run(&mut f, 0);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (1, 0, Reason::Flash as u8));
        assert!(t.contains("slot 0 GOOD claim flash read failed"), "{t}");
    }

    #[test]
    fn a_failed_bootstate_sector_read_keeps_the_other_record() {
        // review-615b M2: the record is in sector B; reading sector A fails once
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(1, [(State::Good, sha8_of(&a)), (State::Good, sha8_of(&b))], 0);
        let t = layout::table_bytes();
        let bs = r.to_bytes();
        let inner = VecFlash::sparse(0x63_0000, &[(0x8000, &t), (0xA000, &bs), (0x1_0000, &a), (0x61_0000, &b)]);
        let mut f = FlakyFlash { inner, bad: (0x9000, 0x9048), fails: 1 };
        let (res, txt) = run(&mut f, 0);
        let c = res.unwrap();
        assert_eq!((c.info.slot, c.info.bootstate_seq, c.info.flags), (1, 9, 0), "{txt}");
        assert!(txt.contains("bootstate: sector read failed, as erased: A"), "{txt}");
        assert!(txt.contains("bootstate: seq 9 (B)"), "{txt}");
    }

    #[test]
    fn a_table_with_one_slot_boots_it_and_reports_nothing_about_the_other() {
        // review-615b L1: no ota_1 partition, but the record still calls slot 1 a TRIAL that ran out
        let a = kernel(1);
        let mut t = Vec::new();
        t.extend(entry_bytes(0, 0x10, 0x1_0000, 0x20_0000, "kernel_a"));
        t.resize(partition::TABLE_LEN, 0xFF);
        let mut f = VecFlash::sparse(0x30_0000, &[(0x8000, &t), (0x1_0000, &a)]);
        let c = run(&mut f, 0).0.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (0, bootinfo::SKIPPED_NONE, 0));
        // review-681 L2: the crash rows that try the other slot never try a missing one, nor report it skipped
        for n in [6, 9] {
            let (c, t) = run_cfg(&mut f, BootConfig { crash: crash_words(n), ..CFG });
            let c = c.unwrap();
            assert_eq!((c.info.slot, c.info.skipped_slot), (0, bootinfo::SKIPPED_NONE), "{n} {t}");
            assert_eq!(c.info.flags & bootinfo::FLAG_SAFE, bootinfo::FLAG_SAFE, "{n}");
            let loads = t.lines().filter(|l| l.starts_with("load ")).count();
            assert_eq!(loads, 1, "{n}: loaded once {t}");
        }
        let bad = build_image(0x4200_0020, &[(0x4200_0020, vec![1u8; 64])], true);
        let mut f = VecFlash::sparse(0x30_0000, &[(0x8000, &t), (0x1_0000, &bad)]);
        assert_eq!(run(&mut f, 0).0.err(), Some(NoBoot::AllFailed([Some(Reason::Segment), None])));
    }

    #[test]
    fn a_rewritten_bad_slot_is_unknown_again() {
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(0, [(State::Bad, [0x55; 8]), (State::Good, sha8_of(&b))], 0);
        let (res, t) = run(&mut v3(&a, &b, Some(r)), 0);
        assert_eq!(res.unwrap().info.slot, 0);
        assert!(t.contains("slot 0 UNKNOWN claim "), "{t}");
    }

    /// #697 end to end, through the kernel's own BAD decision (`bootstate_write::skipped_bad`): the corrupt slot 0 is
    /// skipped and marked BAD; the same good image written back boots again, not SAFE; left corrupt, it is skipped again
    /// and the kernel's mark needs no write; and the rewrite boots also once slot 1 (made GOOD and preferred by the
    /// fallback boot) fails.
    #[cfg(feature = "writer")]
    fn a_good_rewrite_heals_a_corruption_mark(corrupt: &[u8]) {
        use crate::bootstate_write::{apply, skipped_bad, Change};
        let a = kernel(1);
        let b = kernel(2);
        let r = rec(0, [(State::Good, sha8_of(&a)), (State::Good, sha8_of(&b))], 0);
        let c = run(&mut v3(corrupt, &b, Some(r)), 0).0.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (1, 0, Reason::Sha as u8));
        assert_eq!(c.info.skipped_sha8, sha8_of(corrupt), "bound to the claim");
        let marked = apply(Some(&r), skipped_bad(&c.info).unwrap()).unwrap();
        assert_eq!((marked.slots[0].state, marked.slots[0].bad_reason), (State::Bad, Reason::Sha));
        // the same good image written back: slot 0 boots, UNKNOWN, not SAFE
        let (c, t) = run(&mut v3(&a, &b, Some(marked)), 0);
        let c = c.unwrap();
        assert_eq!((c.info.slot, c.info.flags), (0, bootinfo::FLAG_UNKNOWN), "{t}");
        assert!(t.contains("slot 0 UNKNOWN (BAD corrupt, re-verify) claim "), "{t}");
        // not rewritten, still corrupt: skipped again, and the kernel's mark is already there (no flash write)
        let (c, t) = run(&mut v3(corrupt, &b, Some(marked)), 0);
        let c = c.unwrap();
        assert_eq!((c.info.slot, c.info.skipped_slot, c.info.skip_reason), (1, 0, Reason::Sha as u8));
        assert!(
            t.contains("slot 0 UNKNOWN (BAD corrupt, re-verify) claim ") && t.contains("load kernel_a: FAIL"),
            "{t}"
        );
        assert_eq!(apply(Some(&marked), skipped_bad(&c.info).unwrap()), None);
        // the fallback boot made slot 1 GOOD and preferred; when slot 1 fails later, the healed slot 0 still boots
        let confirmed = apply(Some(&marked), Change::Good { slot: 1, sha8: sha8_of(&b) }).unwrap();
        let mut b_bad = b.clone();
        b_bad[40] ^= 1;
        let c = run(&mut v3(&a, &b_bad, Some(confirmed)), 0).0.unwrap();
        assert_eq!((c.info.slot, c.info.flags & bootinfo::FLAG_SAFE), (0, 0));
    }

    #[cfg(feature = "writer")]
    #[test]
    fn a_body_corrupt_slot_rewritten_with_the_same_image_boots_again() {
        let mut bad = kernel(1);
        bad[40] ^= 0x10; // a byte of segment 0's data: the claim (the appended digest) is unchanged
        assert_eq!(sha8_of(&bad), sha8_of(&kernel(1)));
        a_good_rewrite_heals_a_corruption_mark(&bad);
    }

    #[cfg(feature = "writer")]
    #[test]
    fn a_digest_tail_corrupt_slot_rewritten_with_the_same_image_boots_again() {
        // the #616 hardware case: one byte of the appended SHA-256 past its first 8, the body intact
        let mut bad = kernel(1);
        let n = bad.len();
        bad[n - 5] ^= 0x01;
        assert_eq!(sha8_of(&bad), sha8_of(&kernel(1)));
        a_good_rewrite_heals_a_corruption_mark(&bad);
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
