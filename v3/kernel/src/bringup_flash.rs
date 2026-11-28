//! CHECK rows for the flash driver and the bootstate writer (#665), on core 0 before the C6, PSRAM or core 1.
//!
//! Always (read only): the JEDEC id, the SPI1 setup the ROM left, the partition table magic at 0x8000 and what the
//! reader picks from bootstate A/B. Only in an image built with `LICHEN_FLASH_BENCH=write` (never the default, so the
//! load-ram runs of other rows never write flash): a record cycle on bootstate A/B and nothing else (owner-authorised
//! range 0x9000..0xAFFF): TRIAL written to the older sector, an attempt burned, BAD of the other slot with the
//! attempt carried, a torn record (no CRC) that the reader must refuse, GOOD over the torn sector. The neighbouring
//! sectors (the table at 0x8000, reserved-boot at 0xB000) are checksummed before and after: they must not change.
//!
//! The records it leaves bind the slots to `BENCH_SHA`, which no real image has, so a stage reads both slots as
//! UNKNOWN (bootable, no trial).
use crate::bringup::{begin, record};
use crate::platform::hw::flash::{self, SpiFlash};
use boot_core::bootstate::{Reason, Record, State, CRC_END, RECORD_LEN};
use boot_core::bootstate_write::{self as bw, Change, Current, FlashWrite};
use boot_core::crc::crc32_le;
use boot_core::flash::FlashRead;
use lichen_kcore::check::Tally;

const BENCH_SHA: [u8; 8] = *b"LBENCH65";

fn write_enabled() -> bool {
    option_env!("LICHEN_FLASH_BENCH") == Some("write")
}

fn describe(c: &Current) -> (u32, u8, u32, u8) {
    c.rec.map_or((0, 0xFF, 0, 0xFF), |r| (r.seq, c.sector, r.attempts, r.preferred))
}

/// CRC of a whole 4 KB sector, read in 256-byte pieces.
fn sector_crc(f: &mut SpiFlash, offset: u32) -> Option<u32> {
    let mut buf = [0u8; 256];
    let mut c = u32::MAX;
    for i in 0..(flash::SECTOR / 256) {
        f.read(offset + i * 256, &mut buf).ok()?;
        c = crc32_le(c, &buf);
    }
    Some(c)
}

pub fn run(t: &mut Tally) {
    begin("flash");
    let Some(mut f) = SpiFlash::take() else {
        record(t, "flash.id", Some(false), format_args!("the flash handle is taken"));
        return;
    };
    let id = f.jedec_id();
    let ok = matches!(id, Ok(v) if v & 0xFF == 0x18 && v >> 16 != 0 && v >> 16 != 0xFF);
    record(t, "flash.id", Some(ok), format_args!("jedec {id:x?} (capacity 0x18 = 16 MB) last {:?}", f.last));
    let r = f.regs();
    let mhz = flash::core_clock_mhz(r.clk_ctrl00);
    record(
        t,
        "flash.regs",
        None,
        format_args!(
            "clk_ctrl00 {:#x} (core {mhz} MHz, ours {:#x}) clock {:#x} ctrl {:#x} user {:#x} misc {:#x} sus {:#x} sr {:x?}",
            r.clk_ctrl00,
            flash::clock_reg(mhz),
            r.clock,
            r.ctrl,
            r.user,
            r.misc,
            r.sus_ctrl,
            f.status()
        ),
    );
    if !ok {
        return;
    }
    let mut magic = [0u8; 2];
    let rd = f.read(0x8000, &mut magic);
    record(t, "flash.table", Some(rd.is_ok() && magic == [0xAA, 0x50]), format_args!("0x8000: {magic:02x?} {rd:?}"));
    let cur = bw::read_current(&mut f);
    record(
        t,
        "bs.read",
        Some(cur.is_ok()),
        format_args!("seq/sector/attempts/preferred {:?}", cur.map(|c| describe(&c))),
    );
    if write_enabled() {
        write_cycle(t, &mut f);
    }
}

fn write_cycle(t: &mut Tally, f: &mut SpiFlash) {
    begin("bs.write");
    let before = (sector_crc(f, 0x8000), sector_crc(f, 0xB000));
    // Slot 0 gets the bench binding first, so the BAD below never lands on a real image's binding (review-665 M2).
    let prep = bw::update(f, Change::Trial { slot: 0, sha8: BENCH_SHA });
    record(t, "bs.prep", Some(prep.is_ok()), format_args!("slot 0 TRIAL of the bench sha: {prep:?}"));
    let cur = bw::read_current(f);
    let (Ok(start), Ok(_)) = (cur, prep) else { return };

    let r = bw::update(f, Change::Trial { slot: 1, sha8: BENCH_SHA });
    let after = bw::read_current(f).ok();
    let trial = match (r, after) {
        (Ok(Some(n)), Some(a)) if a.rec == Some(n) && n.slots[1].state == State::Trial => Some(a),
        _ => None,
    };
    let older = if start.rec.is_some() { start.sector ^ 1 } else { 0 };
    let ok = trial.is_some_and(|a| a.sector == older);
    record(t, "bs.trial", Some(ok), format_args!("{r:?} into sector {older} last {:?}", f.last));
    let Some(trial) = trial.filter(|_| ok) else { return };
    let seq = trial.rec.map_or(0, |r| r.seq);

    let b = bw::burn_attempt(f, seq);
    record(t, "bs.burn", Some(b == Ok(1)), format_args!("{b:?} (want Ok(1)) last {:?}", f.last));

    // A reason the record does not hold yet, so every run writes (a repeat would be a no-op, `Ok(None)`).
    let held = trial.rec.map(|r| r.slots[0].bad_reason);
    let reason = if held == Some(Reason::Sha) { Reason::Header } else { Reason::Sha };
    let r = bw::update(f, Change::Bad { slot: 0, reason, sha8: None, min_attempts: 0 });
    let ok = matches!(r, Ok(Some(n)) if n.attempts == 1 && n.slots[0].state == State::Bad && n.seq != seq);
    let bad = bw::read_current(f).ok();
    let ok = ok && bad.is_some_and(|c| c.sector == trial.sector ^ 1);
    record(t, "bs.bad", Some(ok), format_args!("{r:?} (attempt carried, other sector) last {:?}", f.last));
    let Some((bad, rec)) = bad.filter(|_| ok).and_then(|c| c.rec.map(|r| (c, r))) else { return };

    torn_row(t, f, bad.sector, rec);

    let r = bw::update(f, Change::Good { slot: 1, sha8: BENCH_SHA });
    let now = bw::read_current(f).ok();
    let ok = matches!(r, Ok(Some(n)) if n.attempts == 0 && n.preferred == 1 && n.slots[1].state == State::Good)
        && now.is_some_and(|c| c.sector == bad.sector ^ 1);
    record(t, "bs.good", Some(ok), format_args!("{r:?} over the torn sector last {:?}", f.last));

    let after = (sector_crc(f, 0x8000), sector_crc(f, 0xB000));
    let ok = before.0.is_some() && before.1.is_some() && before == after;
    record(t, "bs.neighbours", Some(ok), format_args!("crc 0x8000/0xB000 before {before:x?} after {after:x?}"));
}

/// A torn write as the power cut leaves it: the older sector erased and the fields programmed, the CRC never.
fn torn_row(t: &mut Tally, f: &mut SpiFlash, sector: u8, cur: Record) {
    let mut next = cur;
    next.slots[0].state = State::Good;
    let (_, bytes) = bw::record_bytes(&next, cur.seq);
    let off = bw::sector_offset(sector ^ 1);
    let wrote = f.erase_sector(off).and_then(|_| f.program(off, &bytes[..CRC_END]));
    let mut raw = [0u8; RECORD_LEN];
    let _ = f.read(off, &mut raw);
    let crc_erased = raw[CRC_END..CRC_END + 4] == [0xFF; 4] && raw[..CRC_END] == bytes[..CRC_END];
    let seen = bw::read_current(f).ok();
    let ok = wrote.is_ok() && crc_erased && seen.is_some_and(|s| s.rec == Some(cur) && s.sector == sector);
    record(
        t,
        "bs.torn",
        Some(ok),
        format_args!("fields without CRC in sector {} refused, still {:?}", sector ^ 1, seen.map(|s| describe(&s))),
    );
}
