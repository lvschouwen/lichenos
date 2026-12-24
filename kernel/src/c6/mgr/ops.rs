//! The manager's actions on the hardware (#734): each begun at once (`begin`) and, when it spans passes, carried one
//! bounded step per pass (`poll`) until its event. The ROM ones run over `link::Link` (UART1, the C6's ROM loader).
use super::{hello_event, ident, Work, ID_REPEAT_US, ID_US};
use crate::c6::link::{Link, BASE_BAUD};
use crate::kprintln;
use crate::platform::hw::{self, flash::SpiFlash, uart::u1};
use boot_core::bootstate_write::FlashWrite;
use boot_core::flash::FlashRead;
use boot_core::{bootstate as bs, c6, c6sel, layout, md5::Md5};
use lichen_kcore::c6mgr::{record, Action, Event};
use lichen_kcore::c6rom::{
    crc32 as crc32_chain, stage_writes, Io, Job, Outcome, Part, PartCheck, Poll, RomError, Streamed, Verified,
};
use lichen_kcore::sysdata;

/// ROM work per serve pass (`c6::jobs` keeps the same): the console answers and the RWDT is fed every pass.
const BUDGET_US: u64 = 8_000;
/// esptool waits this long after CHANGE_BAUDRATE before it talks at the new rate.
const SETTLE_US: u64 = 50_000;
/// Bytes of a part CRC-checked from their source per pass.
const CHECK_PER_PASS: u32 = 0x4000;
/// UART bytes taken per pass: far above what 115200 baud brings between passes.
const CAPTURE_MAX: usize = 512;
/// A selector read: one READ_FLASH_SLOW command's worth from the sector start.
const SEL_READ: u32 = 64;

/// The action in progress.
pub(super) enum Op {
    Idle,
    Hello {
        until: u64,
    },
    Uart {
        until: u64,
        pulsed: bool,
    },
    Rom {
        step: RomStep,
        baud: u32,
    },
    ReadSel(usize),
    Md5,
    /// `CheckRescue`: the parts (with where their data is) checked in turn.
    Check {
        parts: [Option<(Part, u32)>; 2],
        i: usize,
        pos: u32,
        chk: Option<PartCheck>,
    },
    /// A full image's kernel part streamed from the install's window (`Action::Stream`, `cold`).
    Stream,
    /// A stage rewrite (`Action::WriteStage`): the `c6rom::stage_writes` writes in turn from the stage buffer.
    Stage {
        part: Part,
        i: usize,
    },
    /// A part checked from its source, then sent (`sent`).
    Write {
        part: Part,
        src: Src,
        pos: u32,
        chk: Option<PartCheck>,
        sent: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RomStep {
    Info,
    Baud,
    Settle(u64),
}

/// Where a write's bytes come from: the P4's flash at this offset (c6rec), or the record in `Work::rec`.
#[derive(Clone, Copy)]
pub(super) enum Src {
    Flash(u32),
    Rec,
}

/// Start `a`; Some(event) when it is answered at once.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn begin(w: &mut Work, a: Action, now: u64) -> Option<Event> {
    w.s.op = Op::Idle;
    match a {
        Action::Release => {
            release(w);
            Some(Event::Released)
        }
        Action::Hello => {
            w.s.op = Op::Hello { until: now + super::HELLO_US };
            hello_event(w, now, now + super::HELLO_US).inspect(|_| w.s.op = Op::Idle)
        }
        Action::UartId => uart_id(w, now),
        Action::Rom { reset, baud } => rom(w, reset, baud),
        Action::ReadSelector => {
            // erased until read: a read that delivers nothing leaves no bytes of an earlier session behind
            w.s.sel = [[0xFF; c6sel::LEN]; 2];
            start_job(w, Job::Read { addr: c6sel::RECORD_AT[0], len: SEL_READ }, Op::ReadSel(0))
        }
        Action::Md5(p) => start_job(w, Job::Md5 { addr: p.offset, len: p.len }, Op::Md5),
        Action::CheckRescue { stage, kernel } => {
            let pick =
                |want: bool, i: usize| w.s.mgr.rescue().filter(|_| want).map(|r| (part_of(r, i), w.s.rescue_at[i]));
            let parts = [pick(stage, 0), pick(kernel, 1)];
            w.s.op = Op::Check { parts, i: 0, pos: 0, chk: None };
            None
        }
        Action::WriteRecord { sector, record } => Some(Event::Record(write_record(sector, &record))),
        Action::WritePart(p) => {
            let src = w.s.mgr.rescue().map(|r| if p == r.stage { w.s.rescue_at[0] } else { w.s.rescue_at[1] });
            let Some(at) = src else { return Some(Event::Done(Err("no_rescue"))) };
            w.s.op = Op::Write { part: p, src: Src::Flash(at), pos: 0, chk: None, sent: false };
            None
        }
        Action::WriteSelector { slot, trial } => {
            let state = if trial { c6sel::State::Trial } else { c6sel::State::Good };
            let (at, rec) = c6sel::write_next(sel_reads(w), slot, state, w.s.mgr.slot_fw_id());
            w.s.rec = rec;
            // checked here at once (the record is in RAM), then sent from it
            match checked_write(at, rec.len() as u32, Some(&rec)) {
                Ok(v) => {
                    let part = v.part();
                    start_job(w, Job::Write(v), Op::Write { part, src: Src::Rec, pos: 0, chk: None, sent: true })
                }
                Err(e) => Some(Event::Done(Err(reason(e)))),
            }
        }
        Action::WriteStage { part, rescue } => stage_begin(w, part, rescue),
        Action::Stream(p) => {
            // a repair writes the slot header last (review-938 M1), with the CRCs its pre-read found
            let s = match w.s.inst.read {
                Some(read) => Streamed::head_last(p, read),
                None => Streamed::new(p),
            };
            let s = match s {
                Ok(s) => s,
                Err(e) => return Some(Event::Done(Err(reason(e)))),
            };
            w.s.inst.need = None;
            start_job(w, Job::Stream(s), Op::Stream)
        }
        Action::Hold => {
            hold(w);
            None
        }
        Action::Idle => None,
    }
}

/// One pass of the action in progress; Some(event) when it is done.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn poll(w: &mut Work, now: u64) -> Option<Event> {
    let ev = match w.s.op {
        Op::Idle => return None,
        Op::Hello { until } => hello_event(w, now, until),
        Op::Uart { until, pulsed } => uart_poll(w, now, until, pulsed),
        Op::Rom { step, baud } => rom_poll(w, step, baud, now),
        Op::ReadSel(i) => sel_poll(w, i),
        Op::Md5 => match w.link.pump(&mut RomIo::None, BUDGET_US) {
            Poll::Done(Outcome::Md5(m)) => Some(Event::Md5(Ok(m))),
            p => settled(w, p).map(|e| Event::Md5(Err(e))),
        },
        Op::Check { .. } => check_poll(w),
        Op::Stage { .. } => stage_poll(w),
        Op::Stream => {
            let io = &mut RomIo::Stream { staging: crate::prod::jobs::staging(), inst: &mut w.s.inst };
            match w.link.pump(io, BUDGET_US) {
                Poll::Done(Outcome::Written) => Some(Event::Done(Ok(()))),
                p => settled(w, p).map(|e| Event::Done(Err(e))),
            }
        }
        Op::Write { .. } => write_poll(w),
    };
    if ev.is_some() {
        w.s.op = Op::Idle;
    }
    ev
}

/// A pump result that is not the wanted outcome: None while it runs, the reason once it failed or ended wrong. A
/// failed ROM session is entered again by the next `Rom` action; the C6 stays in its ROM loader until a release.
fn settled(w: &mut Work, p: Poll) -> Option<&'static str> {
    match p {
        Poll::Progress { .. } => None,
        Poll::Failed(e) => {
            w.s.rom_ok = false;
            Some(reason(e))
        }
        Poll::Idle => Some("rom_idle"),
        Poll::Done(_) => Some("rom_unexpected"),
    }
}

fn start_job(w: &mut Work, job: Job, op: Op) -> Option<Event> {
    match w.link.start(job) {
        Ok(()) => {
            w.s.op = op;
            None
        }
        Err(e) => {
            w.s.rom_ok = false;
            Some(failed_event(&op, reason(e)))
        }
    }
}

fn failed_event(op: &Op, why: &'static str) -> Event {
    match op {
        Op::ReadSel(_) => Event::Selector(Err(why)),
        Op::Md5 => Event::Md5(Err(why)),
        Op::Rom { .. } => Event::Rom(Err(why)),
        Op::Check { .. } => Event::Parts(Err(why)),
        _ => Event::Done(Err(why)),
    }
}

/// Let the C6 run its own flash. A C6 this manager reset or put in its ROM loader gets the EN pulse (strap high);
/// one that runs from the boot's own release is left alone. Its boot log is read from here on.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn release(w: &mut Work) {
    if w.s.in_rom {
        hw::c6::reset_pulse();
        after_reset(w);
    }
}

/// The C6 was reset by this manager: a HELLO or ID line from before no longer counts.
fn after_reset(w: &mut Work) {
    (w.s.in_rom, w.s.rom_ok) = (false, false);
    w.s.ups_floor = super::prodlink::peer().0;
    w.s.was_up = false;
    (w.s.id, w.s.scan) = (None, c6::IdScan::new());
    w.s.log.reset();
    let _ = Link::uart(BASE_BAUD);
}

/// The ID line: the one the C6 printed since its last reset, else the next repeat, else reset it and read the next.
fn uart_id(w: &mut Work, now: u64) -> Option<Event> {
    if let Some(i) = w.s.id {
        return Some(Event::UartId(Some(i)));
    }
    w.s.op = Op::Uart { until: now + ID_REPEAT_US, pulsed: false };
    None
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn uart_poll(w: &mut Work, now: u64, until: u64, pulsed: bool) -> Option<Event> {
    if let Some(i) = w.s.id {
        return Some(Event::UartId(Some(i)));
    }
    if now < until {
        return None;
    }
    if pulsed {
        return Some(Event::UartId(None));
    }
    hw::c6::reset_pulse();
    after_reset(w);
    w.s.op = Op::Uart { until: now + ID_US, pulsed: true };
    None
}

/// Keep the C6 dark: in its ROM loader (no radio, no TX), not in reset, which would hold the keyboard too.
fn hold(w: &mut Work) {
    if !w.s.in_rom {
        (w.s.in_rom, w.s.was_up) = (true, false);
        w.s.log.reset();
        let _ = w.link.enter();
    }
    kprintln!("c6mgr: the C6 is held in its ROM loader for this boot");
}

/// The C6's UART from its last reset on, into the ID line scan and onto the console as `c6log` lines (#770), at most
/// `CAPTURE_MAX` bytes a pass; never while the ROM loader owns the UART (the caller checks `in_rom`). It runs every pass
/// of the manager, the boot check's and the runtime's alike.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn capture(w: &mut Work) {
    for _ in 0..CAPTURE_MAX {
        let Some(b) = u1::get_byte() else { return };
        if let Some(l) = w.s.scan.feed(b) {
            w.s.id = Some(ident(&l));
        }
        if w.s.log.feed(b) {
            show_log(&mut w.s.log);
        }
    }
}

/// One `c6log` line, or a drop when the console ring has no room for it (the count goes out with the next that fits).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn show_log(l: &mut lichen_kcore::c6log::LogLines) {
    // the line, its prefix and a drop note
    if crate::platform::console_free() < l.line().len() + 48 {
        l.drop_line();
        return;
    }
    let d = l.take_drop_note();
    if d > 0 {
        kprintln!("c6log ({d} lines dropped)");
    }
    kprintln!("c6log {}", l.line());
}

/// Into the ROM loader with `Info` passed, at `baud`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn rom(w: &mut Work, reset: bool, baud: u32) -> Option<Event> {
    if reset || !w.s.rom_ok {
        // the reset takes the link down: a HELLO from before no longer counts, and the drop is no runtime reset
        (w.s.in_rom, w.s.rom_ok, w.s.was_up, w.s.ups_floor) = (true, false, false, super::prodlink::peer().0);
        // the ROM loader owns the UART now: a partial C6 line is void
        w.s.log.reset();
        if let Err(e) = w.link.enter() {
            return Some(Event::Rom(Err(reason(e))));
        }
        w.s.op = Op::Rom { step: RomStep::Info, baud };
        return None;
    }
    change_baud(w, baud)
}

fn change_baud(w: &mut Work, baud: u32) -> Option<Event> {
    if baud == w.link.baud() {
        return Some(Event::Rom(Ok(())));
    }
    start_job(w, Job::ChangeBaud(baud), Op::Rom { step: RomStep::Baud, baud })
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn rom_poll(w: &mut Work, step: RomStep, baud: u32, now: u64) -> Option<Event> {
    if let RomStep::Settle(until) = step {
        return (now >= until).then_some(Event::Rom(Ok(())));
    }
    match (step, w.link.pump(&mut RomIo::None, BUDGET_US)) {
        (RomStep::Info, Poll::Done(Outcome::Info(_))) => {
            w.s.rom_ok = true;
            change_baud(w, baud)
        }
        (RomStep::Baud, Poll::Done(Outcome::Baud(b))) => {
            if !Link::uart(b) {
                w.s.rom_ok = false;
                return Some(Event::Rom(Err("uart")));
            }
            w.s.op = Op::Rom { step: RomStep::Settle(now + SETTLE_US), baud };
            None
        }
        // a failed CHANGE_BAUDRATE leaves the ROM at either rate: the next ROM action enters again at 115200
        (_, p) => settled(w, p).map(|e| Event::Rom(Err(e))),
    }
}

/// Both selector sectors, one 64-byte read each; the reads stay for this session's `WriteSelector`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn sel_poll(w: &mut Work, i: usize) -> Option<Event> {
    let at = c6sel::RECORD_AT[i];
    match w.link.pump(&mut RomIo::Read { buf: &mut w.s.sel[i], at }, BUDGET_US) {
        Poll::Done(Outcome::Read { .. }) if i == 0 => {
            start_job(w, Job::Read { addr: c6sel::RECORD_AT[1], len: SEL_READ }, Op::ReadSel(1))
        }
        Poll::Done(Outcome::Read { .. }) => Some(Event::Selector(Ok(c6sel::selection(sel_reads(w))))),
        p => settled(w, p).map(|e| Event::Selector(Err(e))),
    }
}

fn sel_reads(w: &Work) -> [c6sel::Read; 2] {
    [c6sel::Record::decode(&w.s.sel[0]), c6sel::Record::decode(&w.s.sel[1])]
}

/// The stage buffer (`State::stage_buf`).
pub(super) fn stage(w: &mut Work) -> &'static mut [u8] {
    // SAFETY: `stage_buf` is `c6::STAGE_SLOT` bytes of the manager's own live PSRAM block, past the Work and the
    // header; core 0 only, and the slice is used within one pass of the manager (or the console dispatch that fills it,
    // never inside a pass) while no other reference to those bytes is live.
    unsafe { core::slice::from_raw_parts_mut(w.s.stage_buf as *mut u8, c6::STAGE_SLOT as usize) }
}

/// A stage rewrite (#734): the stage in the buffer (copied from c6rec for `rescue`; the install put its image's there)
/// checked against `part`'s CRC before anything is erased, then the header-last writes.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn stage_begin(w: &mut Work, part: Part, rescue: bool) -> Option<Event> {
    let len = part.len as usize;
    let buf = stage(w);
    if part.offset != 0 || len > buf.len() {
        return Some(Event::Done(Err("stage_len")));
    }
    if rescue {
        let Some(mut f) = SpiFlash::take() else { return Some(Event::Done(Err("flash_busy"))) };
        if f.read(w.s.rescue_at[0], &mut buf[..len]).is_err() {
            return Some(Event::Done(Err("flash_read")));
        }
    }
    let mut c = PartCheck::new(part);
    c.update(&buf[..len]);
    if let Err(e) = c.finish() {
        return Some(Event::Done(Err(rescue_reason(e))));
    }
    w.s.op = Op::Stage { part, i: 0 };
    stage_next(w, part, 0)
}

/// Start write `i` of the stage's order (an empty one is skipped); Done once all went out.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn stage_next(w: &mut Work, part: Part, mut i: usize) -> Option<Event> {
    let writes = stage_writes(part.len);
    while writes.get(i).is_some_and(|&(_, len, _)| len == 0) {
        i += 1;
    }
    let Some(&(off, len, blank)) = writes.get(i) else { return Some(Event::Done(Ok(()))) };
    let buf = stage(w);
    let v = match checked_write(off, len, (!blank).then(|| &buf[off as usize..(off + len) as usize])) {
        Ok(v) => v,
        Err(e) => return Some(Event::Done(Err(reason(e)))),
    };
    w.s.op = Op::Stage { part, i };
    start_job(w, Job::Write(v), Op::Stage { part, i })
}

/// A `Job::Write` of `len` bytes at C6 flash `off`: `data`, or 0xFF (None: the range blanked), hashed for the ROM's MD5
/// and passed through `PartCheck`. One copy for the stage's writes and a repair's blanked head sector.
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn checked_write(off: u32, len: u32, data: Option<&[u8]>) -> Result<Verified, RomError> {
    let ff = [0xFFu8; 256];
    let (d, n) = match data {
        Some(d) => (d, 1),
        None => (&ff[..], len / 256),
    };
    let (mut c, mut md5) = (0u32, Md5::new());
    for _ in 0..n {
        c = crc32_chain(c, d);
        md5.update(d);
    }
    let mut pc = PartCheck::new(Part { offset: off, len, crc32: c, md5: md5.finalize() });
    for _ in 0..n {
        pc.update(d);
    }
    pc.finish()
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn stage_poll(w: &mut Work) -> Option<Event> {
    let Op::Stage { part, i } = w.s.op else { return None };
    let (off, len, blank) = stage_writes(part.len)[i];
    let buf = stage(w);
    let p = if blank {
        w.link.pump(&mut RomIo::Fill, BUDGET_US)
    } else {
        w.link.pump(&mut RomIo::Ram(&buf[off as usize..(off + len) as usize]), BUDGET_US)
    };
    match p {
        Poll::Done(Outcome::Written) => stage_next(w, part, i + 1),
        p => settled(w, p).map(|e| Event::Done(Err(e))),
    }
}

/// The recovery parts' bytes from c6rec through `PartCheck`, a piece per pass, before anything is erased.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn check_poll(w: &mut Work) -> Option<Event> {
    let Op::Check { parts, i, pos, chk } = &mut w.s.op else { return None };
    let Some(slot) = parts.get(*i) else { return Some(Event::Parts(Ok(()))) };
    let Some((part, at)) = *slot else {
        (*i, *pos) = (*i + 1, 0);
        return None;
    };
    let c = chk.get_or_insert_with(|| PartCheck::new(part));
    match feed(at, &part, pos, c) {
        Err(e) => Some(Event::Parts(Err(e))),
        Ok(false) => None,
        Ok(true) => match chk.take().map(PartCheck::finish) {
            Some(Ok(_)) => {
                (*i, *pos) = (*i + 1, 0);
                None
            }
            Some(Err(e)) => Some(Event::Parts(Err(rescue_reason(e)))),
            None => Some(Event::Parts(Err("bad_job"))),
        },
    }
}

/// A write: its bytes through `PartCheck` from their source, then `Job::Write` (erase, write, the ROM's MD5).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn write_poll(w: &mut Work) -> Option<Event> {
    let Op::Write { part, src, pos, chk, sent } = &mut w.s.op else { return None };
    let (part, src) = (*part, *src);
    if *sent {
        let p = match src {
            Src::Flash(at) => w.link.pump(&mut RomIo::Flash(at), BUDGET_US),
            Src::Rec => w.link.pump(&mut RomIo::Ram(&w.s.rec), BUDGET_US),
        };
        return match p {
            Poll::Done(Outcome::Written) => Some(Event::Done(Ok(()))),
            p => settled(w, p).map(|e| Event::Done(Err(e))),
        };
    }
    let Src::Flash(at) = src else { return Some(Event::Done(Err("bad_job"))) };
    let c = chk.get_or_insert_with(|| PartCheck::new(part));
    match feed(at, &part, pos, c) {
        Err(e) => Some(Event::Done(Err(e))),
        Ok(false) => None,
        Ok(true) => {
            let v = match chk.take().map(PartCheck::finish) {
                Some(Ok(v)) => v,
                Some(Err(e)) => return Some(Event::Done(Err(reason(e)))),
                None => return Some(Event::Done(Err("bad_job"))),
            };
            *sent = true;
            w.link.start(Job::Write(v)).err().map(|e| {
                w.s.rom_ok = false;
                Event::Done(Err(reason(e)))
            })
        }
    }
}

/// Up to `CHECK_PER_PASS` more of `part`'s bytes from the P4's flash at `at` into `c`; Ok(true) once all of them went in.
fn feed(at: u32, part: &Part, pos: &mut u32, c: &mut PartCheck) -> Result<bool, &'static str> {
    let end = (*pos + CHECK_PER_PASS).min(part.len);
    let mut f = SpiFlash::take().ok_or("flash_busy")?;
    let mut buf = [0u8; 256]; // a small frame: this runs at the deepest point of the manager's pass
    let mut x = *pos;
    while x < end {
        let n = (end - x).min(buf.len() as u32) as usize;
        f.read(at + x, &mut buf[..n]).map_err(|_| "flash_read")?;
        c.update(&buf[..n]);
        x += n as u32;
    }
    *pos = end;
    Ok(end == part.len)
}

/// Erase and program one install record sector in sysdata, then read it back.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn write_record(sector: u8, r: &record::Record) -> bool {
    let Some(at) = record_at(sector) else { return false };
    let bytes = r.encode();
    let mut back = [0u8; record::LEN];
    let Some(mut f) = SpiFlash::take() else { return false };
    f.erase_sector(at).is_ok() && f.program(at, &bytes).is_ok() && f.read(at, &mut back).is_ok() && back == bytes
}

fn record_at(sector: u8) -> Option<u32> {
    let p = sysdata::C6_INSTALL;
    (u32::from(sector) < p.count).then(|| layout::SYSDATA.offset + p.offset() + u32::from(sector) * sysdata::SECTOR)
}

/// One install record sector's bytes (None: unreadable).
pub(super) fn read_record(sector: u8) -> Option<[u8; record::LEN]> {
    let mut b = [0u8; record::LEN];
    SpiFlash::take()?.read(record_at(sector)?, &mut b).ok()?;
    Some(b)
}

/// One bootstate sector's record bytes.
pub(super) fn read_bootstate(sector: u32) -> Option<[u8; bs::RECORD_LEN]> {
    let mut b = [0u8; bs::RECORD_LEN];
    SpiFlash::take()?.read(layout::BOOTSTATE.offset + sector * bs::SECTOR, &mut b).ok()?;
    Some(b)
}

/// c6rec's bundle header into `h` (`c6img::HEADER_LEN` bytes).
pub(super) fn read_header(h: &mut [u8]) -> Option<()> {
    SpiFlash::take()?.read(layout::C6REC.offset, h).ok()
}

fn part_of(r: &lichen_kcore::c6mgr::Rescue, i: usize) -> Part {
    if i == 0 {
        r.stage
    } else {
        r.kernel
    }
}

fn rescue_reason(e: RomError) -> &'static str {
    match e {
        RomError::PartCrc | RomError::PartLength => "rescue_crc",
        e => reason(e),
    }
}

/// The reason token of a ROM error (`c6::jobs` has the dev image's copy).
fn reason(e: RomError) -> &'static str {
    match e {
        RomError::BadArg => "rom_bad_arg",
        RomError::Busy => "rom_busy",
        RomError::NotVerified => "rom_not_verified",
        RomError::Timeout(_) => "rom_timeout",
        RomError::Status { .. } => "rom_status",
        RomError::Short(_) => "rom_short",
        RomError::Rejected(_) => "rom_rejected",
        RomError::Stray => "rom_stray",
        RomError::BadReply(_) => "rom_bad_reply",
        RomError::WrongChip(_) => "wrong_chip",
        RomError::SecureBoot => "secure_boot",
        RomError::FlashEncryption => "flash_encryption",
        RomError::SecureDownload => "secure_download",
        RomError::Md5Mismatch => "md5",
        RomError::PartLength => "part_length",
        RomError::PartCrc => "part_crc",
        RomError::PartChanged => "part_changed",
        RomError::Source => "source",
        RomError::Sink => "sink",
    }
}

/// The data ends of a ROM job: one type, so `Session`'s `dyn Io` calls are devirtualised in this cold code. Were a
/// vtable left, it would sit in resident .rodata naming cold code, which tools/check_image.py refuses (the gate);
/// every method is this type's own, none a kcore default.
enum RomIo<'a> {
    /// A job that moves no data (`Info`, `ChangeBaud`, `Md5`).
    None,
    /// A read whose first bytes from `at` land in `buf`; an erased block reads 0xFF.
    Read { buf: &'a mut [u8], at: u32 },
    /// A write's bytes from the P4's flash at this offset (c6rec).
    Flash(u32),
    /// A write's bytes from RAM (a selector record, a stage piece).
    Ram(&'a [u8]),
    /// A write of erased flash: every byte 0xFF (the blanked first stage sector).
    Fill,
    /// A streamed write's bytes from the install's window in the staging memory (#734); a block it does not hold
    /// names the window to fetch (`Inst::need`) and waits.
    Stream { staging: &'a [u8], inst: &'a mut super::cold::Inst },
}

impl Io for RomIo<'_> {
    fn part(&mut self, offset: u32, buf: &mut [u8]) -> bool {
        match self {
            RomIo::Flash(at) => SpiFlash::take().is_some_and(|mut f| f.read(*at + offset, buf).is_ok()),
            RomIo::Ram(src) => match src.get(offset as usize..offset as usize + buf.len()) {
                Some(b) => {
                    buf.copy_from_slice(b);
                    true
                }
                None => false,
            },
            RomIo::Fill => {
                buf.fill(0xFF);
                true
            }
            RomIo::Stream { staging, inst } => match inst.feed.range(offset, buf.len() as u32) {
                Ok(r) => match staging.get(r) {
                    Some(b) if b.len() == buf.len() => {
                        // a signed install's hash was fed and checked by its pre-read (`cold::check`)
                        buf.copy_from_slice(b);
                        true
                    }
                    _ => false,
                },
                Err(_) => false,
            },
            _ => false,
        }
    }

    fn ready(&mut self, offset: u32, len: u32) -> bool {
        match self {
            RomIo::Stream { inst, .. } => match inst.feed.range(offset, len) {
                Ok(_) => {
                    inst.sent = inst.sent.max(offset + len);
                    true
                }
                Err(at) => {
                    inst.need = Some(at);
                    false
                }
            },
            _ => true,
        }
    }

    fn data(&mut self, addr: u32, bytes: &[u8]) -> bool {
        match self {
            RomIo::Read { buf, at } => {
                if addr == *at {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                }
                true
            }
            _ => false,
        }
    }

    fn erased(&mut self, _addr: u32, _len: u32) -> bool {
        match self {
            RomIo::Read { buf, .. } => {
                buf.fill(0xFF);
                true
            }
            _ => false,
        }
    }
}
