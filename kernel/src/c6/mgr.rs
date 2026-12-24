//! The P4's C6 manager (#734, owner decisions 2026-12-11): the kernel's end of `lichen_kcore::c6mgr`. Each serve pass
//! carries the manager's pending action one bounded step further and feeds the answer back; nothing here waits on the
//! C6 and nothing the boot or GOOD needs waits on it. All of it is cold code (KCOLD) behind one entry; its state is one
//! PSRAM block, so internal SRAM holds only the block's address.
//!
//! - **Who the C6 is:** the link's HELLO (`prodlink::peer`, a HELLO counts only after the C6's last reset), else the ID
//!   line on UART1 (read from every boot of the C6 on, so an answer usually needs no extra reset), else the ROM: the
//!   selector records and the ROM's MD5 of stage and slot.
//! - **Writes** (only at boot, only through the C6's ROM loader): the selector record, and the recovery image from
//!   `c6rec` into the slot paired with the booted P4 slot, never the other slot. Each part is CRC-checked from the P4's
//!   flash right before it is sent and MD5-checked by the ROM after. The install record in sysdata marks a session.
//! - **GOOD:** once the bootstate record says the booted P4 slot is GOOD for this image (read only; `health` writes
//!   it), the selector's GOOD record for a TRIAL C6 slot (`Manager::pair_good`).
//! - **Report-only** (`LICHEN_C6_MGR_REPORT` set at build time, the first bench image): every check runs, the first
//!   action that would write or hold the C6 is printed instead and the C6 is released onto its own flash.
//!
//! - **Full-image install** (`cold`, #734): a C6 bundle from the card or a USB upload into the C6 slot the other P4
//!   slot pairs with (`Manager::install`), started by the `c6up` dev words.
//! - **Repair** (`cold::auto`, #938, #984): at rest on c6rec, the working pair's bundle from the booted P4 slot's tail,
//!   `/sys/c6/<fw_id>.c6img` or `/update/c6.bundle`, each once per boot; the GOOD gate waits for it.
//!
//! Hold keeps the C6 in its ROM loader, not in reset: EN low would hold the keyboard controller (same net) in reset too.
pub(super) mod cold;
mod ops;

use super::link::Link;
use super::prodlink;
use crate::kprintln;
use crate::timebase::now_us;
use boot_core::{bootinfo, bootstate as bs, c6, c6img, c6man, c6sel, layout};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use lichen_abi::svc::system::LinkState;
use lichen_kcore::c6gate::{self, Gate};
use lichen_kcore::c6mgr::{self, record, Action, Event, Ident, Manager, Rescue, Target};
use lichen_kcore::c6rom::Part;
use lichen_kcore::palloc::{Error, Kind, Life, Purpose, CACHED_BASE};
use ops::Op;

/// A HELLO after a reset this manager caused comes within the link's backoff (at most 11 s, `wire`) plus the C6's boot.
const HELLO_US: u64 = 15_000_000;
/// The C6 prints its ID line about 1 s after a reset.
const ID_US: u64 = 3_000_000;
/// It repeats the line every second while it runs: this long for a repeat before a reset is used to get one.
const ID_REPEAT_US: u64 = 2_000_000;
/// How often the bootstate record is read while the selector's GOOD record is due.
const GOOD_POLL_US: u64 = 1_000_000;
/// Actions carried out in one pass when each answers at once.
const CHAIN: usize = 8;
const REPORT_ONLY: bool = option_env!("LICHEN_C6_MGR_REPORT").is_some();

// The manager's C6 layout is the stage's: one definition each in boot-core, a copy in kcore (it has no boot-core).
const _: () = assert!(c6mgr::SLOT_AT[0] == c6sel::SLOT_AT[0] && c6mgr::SLOT_AT[1] == c6sel::SLOT_AT[1]);
const _: () = assert!(c6mgr::SLOT_LEN == c6sel::SLOT_LEN && c6mgr::STAGE_LEN == c6::STAGE_SLOT);

/// The manager's state, in one kernel PSRAM block (`start`): the ROM link (1.4 KB, built in place) and the rest.
pub(super) struct Work {
    link: Link,
    s: State,
}

pub(super) struct State {
    mgr: Manager,
    op: Op,
    /// The C6 sits in its ROM loader: this manager put it there and has not released it (a release pulses EN).
    in_rom: bool,
    /// The ROM session is synced (`Info` passed) and no job of it failed since.
    rom_ok: bool,
    /// `prodlink::peer`'s up count at the C6's last reset: a HELLO counts only above it.
    ups_floor: u32,
    was_up: bool,
    scan: c6::IdScan,
    /// The C6's UART output as `c6log` lines on the console (#770), from the same bytes the scan reads.
    log: lichen_kcore::c6log::LogLines,
    /// The ID line the C6 printed since its last reset.
    id: Option<Ident>,
    /// This ROM session's selector reads, and the record a write sends.
    sel: [[u8; c6sel::LEN]; 2],
    rec: [u8; c6sel::LEN],
    /// Where c6rec's stage and kernel data are in the P4's flash.
    rescue_at: [u32; 2],
    /// The stage a rewrite sends (`Action::WriteStage`): `c6::STAGE_SLOT` bytes of the manager's PSRAM block, filled
    /// from c6rec or from the install's image (`ops::stage`).
    stage_buf: usize,
    good_next: u64,
    shown: Option<c6mgr::Diag>,
    stopped: bool,
    /// The boot check's first action, begun on the pass after `start`.
    first: Option<Action>,
    /// The full-image install's source and stream (`cold`).
    inst: cold::Inst,
}

/// The block's cached address once started; `FAILED` when it could not be.
static WORK: AtomicUsize = AtomicUsize::new(0);
const FAILED: usize = usize::MAX;

/// One serve pass (through `c6::mgr_poll`, the resident entry: this module is cold as a whole).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn step() {
    // for the status LED (#949); before `w` exists, since `running` borrows the same Work
    super::WRITING.store(cold::running(), Relaxed);
    let w = match WORK.load(Relaxed) {
        // the first pass only sets up: the boot check's first action starts on the next, so `start`'s frame (the
        // Work is built there) is never under a ROM job's
        0 => {
            match start() {
                Ok(w) => WORK.store(w as *mut Work as usize, Relaxed),
                Err(Later) => {}
                Err(Never) => {
                    WORK.store(FAILED, Relaxed);
                    publish(Gate::Closed(c6gate::Closed::NoManager));
                }
            }
            return;
        }
        FAILED => return,
        // SAFETY: the address of the live kernel PSRAM block `start` wrote a `Work` into; only core 0's serve loop
        // (this function's one caller) touches it, one pass at a time, and no other reference to it is live.
        a => unsafe { &mut *(a as *mut Work) },
    };
    let now = now_us();
    if let Some(a) = w.s.first.take() {
        begin(w, a, now);
    }
    if !w.s.in_rom {
        ops::capture(w);
    }
    // the install's window before the ROM write reads from it
    cold::poll(w, now);
    if let Some(ev) = ops::poll(w, now) {
        let a = w.s.mgr.next(ev);
        begin(w, a, now);
    }
    if matches!(w.s.op, Op::Idle) && !w.s.stopped {
        runtime(w, now);
    }
    show(w);
    super::RECOVERY.store(w.s.mgr.on_recovery().map_or(0, |repairing| 1 + u8::from(!repairing)), Relaxed);
    if super::GATE.load(Relaxed) == Gate::Wait.code() {
        publish(w.s.mgr.gate());
    }
}

/// The GOOD gate's verdict, once: the first verdict at rest stands for the boot (the GOOD step after it moves the
/// manager again).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn publish(g: Gate) {
    match g {
        Gate::Wait => {}
        Gate::Open => kprintln!("c6mgr: good gate open"),
        Gate::Closed(c) => kprintln!("c6mgr: good gate closed: {}", c.name()),
    }
    super::GATE.store(g.code(), Relaxed);
}

/// Why `start` has no Work yet: try again next pass (PSRAM not ready, or the block still waits for its scrub), or
/// never this boot.
enum NoWork {
    Later,
    Never,
}
use NoWork::{Later, Never};

/// The block and the boot check's inputs; the first action waits in `Work::first` for the next pass.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn start() -> Result<&'static mut Work, NoWork> {
    // the Work, then c6rec's bundle header (read once here; PSRAM, not the core 0 stack)
    let hdr_at = core::mem::size_of::<Work>().next_multiple_of(16);
    // then the stage a rewrite sends (#734), the most a stage is
    let stage_at = hdr_at + c6img::HEADER_LEN;
    let req = stage_at + c6::STAGE_SLOT as usize;
    let b = match crate::psram::alloc_kernel(Kind::Data, req, Purpose::KernelData, Life::Service) {
        Ok((_, b)) => b,
        Err(Error::Dirty | Error::NotReady) => return Err(Later),
        Err(_) => {
            kprintln!("c6mgr: no PSRAM block, the C6 runs unmanaged");
            return Err(Never);
        }
    };
    let p = (CACHED_BASE + b.off) as *mut Work;
    // SAFETY: the header's bytes are the block's tail past the Work (`req` bytes in all), zeroed by the allocator;
    // nothing else refers to them, and the slice ends before `start` returns.
    let hdr = unsafe { core::slice::from_raw_parts_mut((CACHED_BASE + b.off + hdr_at) as *mut u8, c6img::HEADER_LEN) };
    let mut rescue_at = [0; 2];
    let rescue = rescue(hdr, &mut rescue_at);
    let target = target();
    let trial = crate::bootstate::booted().is_some_and(|i| i.flags & bootinfo::FLAG_TRIAL != 0);
    let state = State {
        mgr: Manager::new(install_record()),
        op: Op::Idle,
        in_rom: false,
        rom_ok: false,
        ups_floor: 0,
        was_up: false,
        scan: c6::IdScan::new(),
        log: lichen_kcore::c6log::LogLines::new(c6::ID_PREFIX.as_bytes()),
        id: None,
        sel: [[0xFF; c6sel::LEN]; 2],
        rec: [0xFF; c6sel::LEN],
        rescue_at,
        stage_buf: CACHED_BASE + b.off + stage_at,
        good_next: 0,
        shown: None,
        stopped: false,
        first: None,
        inst: cold::Inst::new(),
    };
    // SAFETY: `p` is the start of a fresh, page-aligned kernel block of at least `req` bytes, mapped while PSRAM is
    // up; nothing else holds it. Both fields are written, field by field so the link is never built on the core 0
    // stack, before the reference is made; `write` does not read the old contents.
    let w = unsafe {
        core::ptr::addr_of_mut!((*p).link).write(Link::new());
        core::ptr::addr_of_mut!((*p).s).write(state);
        &mut *p
    };
    let _ = Link::uart(super::link::BASE_BAUD); // the C6's boot log from here on, for its ID line
    let why = target.err();
    // the slot's tail or the card can repair a C6 on c6rec (#938, #984): every image with the manager has the jobs
    w.s.mgr.arm_auto();
    w.s.first = Some(w.s.mgr.start(target, rescue, trial));
    report_inputs(w, why, trial);
    Ok(w)
}

/// What the boot check starts from (the c6rec line after `Manager::start`, which refuses a rescue that claims the
/// target's identity).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn report_inputs(w: &Work, why: Option<&'static str>, trial: bool) {
    match (w.s.mgr.target(), why) {
        (Some(t), _) => kprintln!("c6mgr: target fw={:08x} link={} slot={}", t.fw_id, t.link_major, slot_name(t.slot)),
        (None, why) => kprintln!("c6mgr: no target ({}): the C6 is released unchecked", why.unwrap_or("-")),
    }
    let report = if REPORT_ONLY { " report-only" } else { "" };
    match w.s.mgr.rescue() {
        Some(r) => kprintln!("c6mgr: c6rec fw={:08x} p4_trial={}{report}", r.fw_id, trial as u8),
        None => kprintln!("c6mgr: c6rec none p4_trial={}{report}", trial as u8),
    }
}

/// This slot's C6 target from the manifest the kernel image carries (`crate::c6::MANIFEST`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn target() -> Result<Target, &'static str> {
    // only an empty one is "no manifest": anything else that gives no target closes a trial's GOOD gate
    if super::MANIFEST.is_empty() {
        return Err(c6mgr::NO_MANIFEST);
    }
    let m = c6man::Manifest::decode(super::MANIFEST).map_err(|_| "bad_manifest")?;
    let slot = crate::bootstate::booted_slot().ok_or("no_slot")?;
    let part = |offset, i: &c6man::Image| Part { offset, len: i.len, crc32: i.crc32, md5: i.md5 };
    let (stage, kernel) = (part(c6::STAGE_AT, &m.stage), part(c6sel::SLOT_AT[usize::from(slot & 1)], &m.kernel));
    Target::new(slot & 1, m.fw_id, m.link_major, stage, kernel).map_err(|e| e.name())
}

/// The recovery image in `c6rec`, its kernel placed at the booted slot; `at` gets where each part's data is.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn rescue(hdr: &mut [u8], at: &mut [u32; 2]) -> Option<Rescue> {
    let slot = crate::bootstate::booted_slot()? & 1;
    ops::read_header(hdr)?;
    let b = c6img::parse(hdr, layout::C6REC.size).ok()?;
    let (fw_id, s, k) = b.lichen()?;
    let part = |offset, p: &c6img::Part| Part { offset, len: p.len, crc32: p.crc32, md5: p.md5 };
    let r = Rescue::new(slot, fw_id, part(c6::STAGE_AT, &s), part(c6sel::SLOT_AT[usize::from(slot)], &k)).ok()?;
    *at = [layout::C6REC.offset + s.data_offset, layout::C6REC.offset + k.data_offset];
    Some(r)
}

/// The install record in force (sysdata `C6_INSTALL`, two sectors).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn install_record() -> Option<(u8, record::Record)> {
    let read = |s: u8| ops::read_record(s).and_then(|b| record::Record::parse(&b));
    record::current(read(0), read(1))
}

/// Carry out `a`, and whatever follows at once.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn begin(w: &mut Work, mut a: Action, now: u64) {
    for _ in 0..CHAIN {
        if REPORT_ONLY && a.mutates() {
            kprintln!("c6mgr: report-only, stop before {}", name(&a));
            ops::release(w);
            (w.s.stopped, w.s.op) = (true, Op::Idle);
            return;
        }
        if !matches!(a, Action::Idle) {
            kprintln!("c6mgr: > {}", name(&a));
        }
        match ops::begin(w, a, now) {
            Some(ev) => a = w.s.mgr.next(ev),
            None => return,
        }
    }
}

/// At rest: a C6 that went away (re-handshake), a held-back re-handshake, the GOOD record once the P4 pair is GOOD.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn runtime(w: &mut Work, now: u64) {
    let up = prodlink::state() == LinkState::Up;
    let now_ms = now / 1000;
    let mut next = None;
    if w.s.was_up && !up {
        w.s.ups_floor = prodlink::peer().0;
        next = w.s.mgr.c6_reset(now_ms);
    }
    w.s.was_up = up;
    next = next.or_else(|| w.s.mgr.tick(now_ms));
    if next.is_none() && w.s.mgr.diag().good_due && now >= w.s.good_next {
        w.s.good_next = now + GOOD_POLL_US;
        if p4_pair_good() {
            next = w.s.mgr.pair_good();
        }
    }
    match next {
        Some(a) => begin(w, a, now),
        // at rest on c6rec: the repair, each source once (#938)
        None => cold::auto(w, now),
    }
}

/// The bootstate record in force says the booted slot is GOOD for this very image.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn p4_pair_good() -> bool {
    let Some(i) = crate::bootstate::booted() else { return false };
    let mut sha8 = [0u8; 8];
    sha8.copy_from_slice(&i.sha256[..8]);
    match (ops::read_bootstate(0), ops::read_bootstate(1)) {
        (Some(a), Some(b)) => bs::slot_good(&a, &b, i.slot, &sha8),
        _ => false,
    }
}

/// The diag line when the manager comes to rest with something new to say.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn show(w: &mut Work) {
    let d = w.s.mgr.diag();
    if !matches!(w.s.op, Op::Idle) || w.s.shown == Some(d) {
        return;
    }
    kprintln!("{d}");
    let was_rescue = w.s.shown.is_some_and(|s| s.rescue && s.state == c6mgr::State::Running);
    if d.rescue && d.state == c6mgr::State::Running && !was_rescue {
        kprintln!("c6: on c6rec, the recovery image (no radio)");
    }
    w.s.shown = Some(d);
}

/// The action's token in the `c6mgr: > ...` trace (short: these strings are resident .rodata).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn name(a: &Action) -> &'static str {
    match a {
        Action::Release => "release",
        Action::Hello => "hello",
        Action::UartId => "uart-id",
        Action::Rom { reset: true, .. } => "rom",
        Action::Rom { reset: false, .. } => "baud",
        Action::ReadSelector => "sel-read",
        Action::Md5(_) => "md5",
        Action::CheckRescue { .. } => "c6rec-check",
        Action::WriteRecord { .. } => "record",
        Action::WritePart(_) => "c6rec-write",
        Action::WriteStage { .. } => "stage-write",
        Action::WriteSelector { .. } => "sel-write",
        Action::Stream(_) => "stream",
        Action::Hold => "hold",
        Action::Idle => "idle",
    }
}

fn slot_name(s: u8) -> &'static str {
    if s == 0 {
        "a"
    } else {
        "b"
    }
}

/// The event a HELLO wait ends with: the link came up after the C6's last reset (the major is the link's own: a
/// frame of another major is refused before HELLO), or nothing in time.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn hello(w: &Work) -> Option<(u32, u8)> {
    let (ups, peer) = prodlink::peer();
    (ups > w.s.ups_floor && prodlink::state() == LinkState::Up).then_some((peer, lichen_link::VERSION_MAJOR))
}

/// What the ID line says, as the manager reads it.
fn ident(l: &c6::IdLine) -> Ident {
    Ident { fw_id: l.fw_id, link_major: Some(l.link_major), watchdog: l.watchdog(), slot: l.slot, trial: l.trial }
}

/// The answer to a HELLO wait, now or at its end.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn hello_event(w: &Work, now: u64, until: u64) -> Option<Event> {
    match hello(w) {
        Some(h) => Some(Event::Hello(Some(h))),
        None if now >= until => Some(Event::Hello(None)),
        None => None,
    }
}
