//! The full-image install's kernel side (#734, #640): a C6 bundle from the card or a USB upload, streamed window by
//! window into the C6 slot the other P4 slot pairs with, through `Manager::install`. Below the console words
//! (`c6upcmd`, a `sys-dev` image's), which only start, abort and report it: the updater (#640) can start the same
//! install from its own source.
//!
//! 1. **The paired manifest.** The other P4 slot's image carries the C6 manifest its pair must match; nothing else
//!    says where, so its kernel image is verified (its SHA-256) and the whole verified image scanned for it
//!    (`c6man::find_verified`): exactly one manifest in verified bytes, or no install. When the C6 runs c6rec and no
//!    update asks (the manager's own repair, a `c6up` word), the target is this slot's own pair instead, and the
//!    manager repairs the working slot (`Manager::install_slot`).
//! 2. **The header.** The bundle's first window: its 4 KiB header must parse (CRC, canonical layout) and name exactly
//!    that manifest's image (`c6mgr::matches`) before the C6 is touched.
//! 3. **The stream.** The manager writes the kernel part in one pass (`Action::Stream`); a block that is not in the
//!    window held makes the stream wait and the next window is asked for: from the card a `Job::Window` (fs reads it),
//!    from a slot's tail the kernel reads it itself (`SLOT_WINDOW`), over USB a window upload the host is asked for
//!    with `c6up want off=<n> len=<m>` and sends as `fs data` lines and `fs commit <sha256>` (the storage words'
//!    upload, held for the kernel instead of written to the card).
//!
//! One window in the staging memory at a time (no image in RAM, no staging partition). The result line is
//! `c6up ok fw=<id> slot=<s>` or `c6up err reason=<r>`; the selector moves to the slot only when the paired P4 slot
//! trial-boots (the boot check, which MD5s the slot again).
//!
//! Cold code (the module's name, and `c6::mgr`'s path): reached from the manager's pass, the console's cold dispatch
//! and the storage jobs' cold report only. Core 0 only.
use super::{begin, slot_name, Work, WORK};
use crate::platform::hw::flash::SpiFlash;
use crate::prod::jobs::{queue, slot, stage_ready, staging, STAGE_LEN};
use crate::{kprintln, kreplyln};
use boot_core::{c6, c6img, c6man, c6sel, flash::FlashRead, layout, md5::Md5};
use core::sync::atomic::Ordering::Relaxed;
use lichen_abi::svc::blk::{JOB_PATH_MAX, JOB_WINDOW};
use lichen_kcore::c6mgr::{self, feed::Feed, RepairSource, Target, Up};
use lichen_kcore::c6rom::{Checked, Part, PreRead};
#[cfg(feature = "dev-c6up")]
use lichen_kcore::c6upcmd::{self, C6Up};
use lichen_kcore::ingress::Refusal;
use lichen_kcore::updsig::{Image, StreamCheck};

/// A USB upload that brings no byte for this long ends the install (the C6 sits in its ROM loader, dark, meanwhile).
const UPLOAD_IDLE_US: u64 = 30_000_000;
/// A card window fs has not delivered in this long ends the install too (an fs that stopped answering).
const SD_IDLE_US: u64 = 60_000_000;
/// How long after boot the card repair (#938) waits for the fs service before it ends with `nofs` for the boot. Not a
/// bound that keeps the repair inside the GOOD gate's `c6gate::GATE_MS` (90 s from boot): a repair that starts here
/// and meets a window that stalls up to `SD_IDLE_US`, then about 12 s of writing, ends after it (about 102 s); the
/// trial then gets no GOOD this boot (`Closed::Timeout`, fail closed), and the repair goes on (review-938 L2).
const AUTO_FS_US: u64 = 30_000_000;
/// How often an asked window may go away without arriving before the install ends.
const WINDOW_TRIES: u8 = 3;
/// A window from the P4's own flash (#984), read within one pass; the first one holds the header and the whole stage.
const SLOT_WINDOW: u32 = 64 * 1024;
const _: () = assert!(c6img::HEADER_LEN as u32 + c6::STAGE_SLOT <= SLOT_WINDOW);

#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "dev-c6up"), allow(dead_code))]
enum Source {
    Sd {
        path: [u8; JOB_PATH_MAX],
        len: u8,
    },
    Usb {
        total: u32,
    },
    /// The tail of a P4 slot, at this flash offset: the booted one's for the repair (#984), the other one's for the
    /// install of an update (#989).
    Slot {
        at: u32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    Scan,
    Header,
    /// A repair's read of the whole kernel part before the first erase (`PreRead`, review-938 HIGH-1 a).
    Check,
    Stream,
}

/// Bytes of the kernel part a pass hashes during `Step::Check` (three hashes; the serve loop stays responsive).
const CHECK_CHUNK: u32 = 32 * 1024;

/// What a signed update (#866) holds the C6 install to: the stage's signed hash (from the bundle's first window) and
/// the kernel part's (fed by the pre-read), both checked before the install's first erase.
pub(in crate::c6) struct SigCheck {
    stage: Image,
    kernel: StreamCheck,
}

impl SigCheck {
    pub(super) fn feed(&mut self, offset: u32, bytes: &[u8]) {
        self.kernel.feed(offset, bytes);
    }
}

/// The install's state, in the manager's PSRAM block.
pub(in crate::c6) struct Inst {
    src: Option<Source>,
    step: Step,
    target: Option<Target>,
    pub(super) feed: Feed,
    /// The bundle offset the stream waits for: set by the ROM write's source (`ops::RomIo::Stream`).
    pub(super) need: Option<u32>,
    /// How far into the kernel part the ROM write has asked for bytes (`sent`).
    pub(super) sent: u32,
    /// The window asked for and not arrived yet, and since when no byte of it came (`got`: the staged count then).
    asked: Option<u32>,
    since: u64,
    got: u32,
    /// Asked windows that went away without arriving.
    lost: u8,
    /// A window this install asked for was still being written when it ended (kept across the reset `end` does).
    orphan: bool,
    /// The last install's outcome, for `result` (kept across the reset `end` does).
    result: Option<Result<(u32, u8), &'static str>>,
    /// A card window that failed (`window_failed`), until the next pass reads it.
    failed: Option<i32>,
    /// A signed update's hashes (`start`'s `signed`); None for the sys-dev `c6up` words' own install.
    pub(super) sig: Option<SigCheck>,
    /// The manager's own repair (#938, `auto`): its lines are the manager's log, not a word's replies.
    auto: bool,
    /// The repair has said that it waits for the card (#951).
    waiting: bool,
    /// A repair's pre-read (`Step::Check`) while it runs, and the MD5 of what it read.
    check: Option<(PreRead, Md5)>,
    /// What the pre-read matched: `ops` streams a repair header last with it (M1). None: one stream (an install into
    /// the other slot).
    pub(super) read: Option<Checked>,
}

impl Inst {
    /// Back to `new` (one copy of the reset for `open` and `end`).
    #[inline(never)]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn reset(&mut self) {
        *self = Inst::new();
    }

    pub(super) const fn new() -> Inst {
        Inst {
            src: None,
            step: Step::Idle,
            target: None,
            feed: Feed::new(0, 0),
            need: None,
            sent: 0,
            asked: None,
            since: 0,
            got: 0,
            lost: 0,
            orphan: false,
            result: None,
            failed: None,
            sig: None,
            auto: false,
            waiting: false,
            check: None,
            read: None,
        }
    }
}

/// The manager's block, once it is running.
fn work() -> Option<&'static mut Work> {
    match WORK.load(Relaxed) {
        0 | super::FAILED => None,
        // SAFETY: the live kernel PSRAM block the manager's `start` built; core 0 only, and the console's dispatch and
        // the storage report that call this never run inside the manager's pass, so no other reference is live.
        a => Some(unsafe { &mut *(a as *mut Work) }),
    }
}

/// One `c6up ...` line of the dev console.
#[cfg(feature = "dev-c6up")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub(crate) fn word(line: &str) {
    if let Err(reason) = run(line) {
        kreplyln!("c6up err reason={reason}");
    }
}

#[cfg(feature = "dev-c6up")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn run(line: &str) -> Result<(), &'static str> {
    let cmd = c6upcmd::parse(line)?;
    let w = work().ok_or("no_manager")?;
    let now = crate::timebase::now_us();
    match cmd {
        C6Up::Status => {
            let d = w.s.mgr.diag();
            kreplyln!("c6up status step={} {d}", step_name(w.s.inst.step));
            Ok(())
        }
        C6Up::Abort => {
            if w.s.inst.src.is_none() {
                return Err("idle");
            }
            stop(w, now, "aborted");
            Ok(())
        }
        C6Up::Sd(path) => open(w, sd_source(path)?, false),
        C6Up::Usb(total) => open(w, Source::Usb { total }, false),
    }
}

/// Where a full C6 image comes from (the kernel-internal start, `start`): a bundle on the card, a USB upload of
/// `total` bytes whose windows the host sends when the badge asks (`c6up want`), or the copy the updater put in the
/// other P4 slot's tail (#989).
#[derive(Clone, Copy)]
#[allow(dead_code)] // until the updater (#640) calls it
pub(crate) enum InstallSource<'a> {
    Sd(&'a str),
    Usb { total: u32 },
    Slot,
}

/// Start a full C6 install from `src` into the C6 slot the other P4 slot pairs with, also with the C6 on c6rec (#988):
/// the `c6up` words' start, for the updater (#640). The refusals are the words' (`busy`,
/// `nofs`, `no_target`, `may_install`'s, `notready`); the outcome comes from `result`. The other P4 slot must not
/// change until then: its image is verified and its manifest read at the start.
#[allow(dead_code)] // until the updater (#640) calls it
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn start(src: InstallSource<'_>, signed: Option<(Image, Image)>) -> Result<(), &'static str> {
    let w = work().ok_or("no_manager")?;
    let src = match src {
        InstallSource::Sd(path) => sd_source(path)?,
        InstallSource::Usb { total } if total > 0 => Source::Usb { total },
        InstallSource::Usb { .. } => return Err("short"),
        InstallSource::Slot => slot_source(1 - (w.s.mgr.target().ok_or("no_target")?.slot & 1)),
    };
    open(w, src, signed.is_some())?;
    // the hashes the signed manifest named for this install (set after `open` armed it, before its first pass)
    w.s.inst.sig = signed.map(|(stage, kernel)| SigCheck { stage, kernel: StreamCheck::new(kernel) });
    Ok(())
}

/// Whether an update's install into the other C6 slot may start now (`Manager::update_slot`, on the rule `open` follows)
/// for a pair of link major `major`: the updater asks before its first P4 erase.
#[allow(dead_code)] // until the updater (#640) calls it
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn may_install_other(major: u16) -> Result<(), &'static str> {
    let w = work().ok_or("no_manager")?;
    // a card repair in its pre-read holds windows while the manager still rests (review-938b L5)
    if w.s.inst.src.is_some() {
        return Err("busy");
    }
    w.s.mgr.update_slot(major).map(|_| ())
}

/// Bytes of the running install's kernel part the C6 has been sent, for the updater's progress.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn sent() -> u32 {
    work().map_or(0, |w| w.s.inst.sent)
}

/// An install runs (the card repair included): the updater does not start beside it, from its manifest read on.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn running() -> bool {
    work().is_some_and(|w| w.s.inst.src.is_some())
}

/// The last install's outcome, once (the fw_id and C6 slot it wrote, or why not); None while one runs or none ended.
#[allow(dead_code)] // until the updater (#640) calls it
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn result() -> Option<Result<(u32, u8), &'static str>> {
    work()?.s.inst.result.take()
}

#[cfg_attr(not(feature = "dev-c6up"), allow(dead_code))]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn sd_source(path: &str) -> Result<Source, &'static str> {
    if crate::prod::blk::FS_PID.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return Err("nofs");
    }
    // the words' own path rule, for every caller (review-734 L3: the updater's path too)
    let path = lichen_kcore::jobpath::path_ok(path)?;
    let mut p = [0u8; JOB_PATH_MAX];
    p[..path.len()].copy_from_slice(path.as_bytes());
    Ok(Source::Sd { path: p, len: path.len() as u8 })
}

/// Begin an install: the manager at rest with a pair of its own, the staging memory ready. `update`: the new pair of a
/// signed update, which never goes to the working slot (`Manager::install_slot`).
#[cfg_attr(not(feature = "dev-c6up"), allow(dead_code))]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn open(w: &mut Work, src: Source, update: bool) -> Result<(), &'static str> {
    let d = w.s.mgr.diag();
    let at_rest = d.state == c6mgr::State::Running && matches!(w.s.op, super::ops::Op::Idle);
    if let Some(why) = lichen_kcore::c6upcmd::refusal(w.s.inst.src.is_some(), queue().window_open(), at_rest) {
        return Err(why);
    }
    let own = *w.s.mgr.target().ok_or("no_target")?;
    // the manager's refusals before anything is fetched (an unchecked C6, a P4 pair on trial)
    let slot = w.s.mgr.install_slot(update)?;
    let repair = slot == own.slot;
    if !stage_ready() {
        return Err("notready");
    }
    // an install that reads the card keeps every writer off it until `end` (#951); one from the slot's tail too, so
    // that no app install takes the job slot for its question between two windows (#984)
    if !matches!(src, Source::Usb { .. }) && queue().hold_card().is_err() {
        return Err("fs_busy");
    }
    let auto = core::mem::take(&mut w.s.inst.auto);
    w.s.inst.reset();
    (w.s.inst.src, w.s.inst.auto) = (Some(src), auto);
    if repair {
        // the working pair runs c6rec: its own image goes back into its own slot (the manager's repair), no scan
        (w.s.inst.target, w.s.inst.step) = (Some(own), Step::Header);
    } else {
        w.s.inst.step = Step::Scan;
    }
    say(auto, format_args!("begin slot={}{}", slot_name(slot), if repair { " repair" } else { "" }));
    Ok(())
}

/// One line of an install: a `c6up` word's reply, or the manager's log for its own repair (`auto`).
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn say(auto: bool, a: core::fmt::Arguments<'_>) {
    if auto {
        kprintln!("c6mgr: repair {a}");
    } else {
        kreplyln!("c6up {a}");
    }
}

/// The manager's own repair (#938, #984, `c6mgr::Manager::auto_repair`): at rest on c6rec, once the staging memory is
/// there, the working pair's bundle from the booted slot's tail, then from the card's files once the card is there too.
/// Each source once per boot: a refusal here, a missing bundle or a mismatch says its reason on the console (`end`) and
/// the next pass takes the next source; after the last the C6 stays on c6rec.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn auto(w: &mut Work, now: u64) {
    if w.s.inst.src.is_some() || queue().window_open() || !stage_ready() {
        return;
    }
    // nor beside a P4 update, from its manifest read to its end (asked before `auto_repair` spends the boot's one try)
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    if crate::p4up::busy() {
        return;
    }
    let Some(from) = w.s.mgr.auto_due() else { return };
    if !source_ready(w, from, now) {
        return;
    }
    let Some(r) = w.s.mgr.auto_repair() else { return };
    let r = r.and_then(|fw| {
        w.s.inst.auto = true;
        let src = auto_source(w, from, fw)?;
        open(w, src, false)
    });
    // a refusal (`card_failed`, `nofs`, ...): the next source, or the C6 stays on c6rec and the gate decides
    if let Err(e) = r {
        w.s.inst.auto = false;
        w.s.mgr.auto_over();
        say(true, format_args!("err reason={e}"));
    }
}

/// The tail of P4 slot `slot`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn slot_source(slot: u8) -> Source {
    Source::Slot { at: layout::KERNEL_SLOTS[usize::from(slot & 1)].offset + layout::SLOT_C6_OFFSET }
}

/// Where `from` has the bundle of `fw`, said on the console.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn auto_source(w: &Work, from: RepairSource, fw: u32) -> Result<Source, &'static str> {
    let path = c6mgr::card_path(fw);
    let path = match from {
        RepairSource::Slot => {
            let slot = w.s.mgr.target().ok_or("no_target")?.slot;
            say(true, format_args!("from slot={}", slot_name(slot)));
            return Ok(slot_source(slot));
        }
        RepairSource::System => core::str::from_utf8(&path).unwrap_or(""),
        RepairSource::Update => c6mgr::UPDATE_BUNDLE,
    };
    say(true, format_args!("from {path}"));
    sd_source(path)
}

/// Whether a repair may read `from` now: fs is there for a file, and the job slot is quiet.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn source_ready(w: &mut Work, from: RepairSource, now: u64) -> bool {
    // without the fs service by `AUTO_FS_US` the start ends at once (`nofs`)
    let fs_up = crate::prod::blk::FS_PID.load(core::sync::atomic::Ordering::Acquire) != 0;
    if from.on_card() && !fs_up && now < AUTO_FS_US {
        return false;
    }
    // not into an upload: the source's one try waits until the slot has been quiet (#951)
    let quiet = queue().settled(now);
    if !quiet && !core::mem::replace(&mut w.s.inst.waiting, true) {
        say(true, format_args!("wait reason=card_busy"));
    }
    quiet
}

/// A card window failed (`prod::jobs`): the next pass ends the install.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(crate) fn window_failed(status: i32) {
    if let Some(w) = work() {
        w.s.inst.failed = Some(status);
    }
}

/// One pass of the install, from the manager's pass.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn poll(w: &mut Work, now: u64) {
    match w.s.inst.step {
        // a window fs was still writing when this install stopped lands held: released then, and only that one
        // (the updater, #640, holds windows of its own across passes)
        Step::Idle => {
            if w.s.inst.orphan && queue().window().is_some() {
                queue().release();
                w.s.inst.orphan = false;
            }
        }
        Step::Scan => scan(w),
        Step::Header => header(w, now),
        Step::Check => check(w, now),
        Step::Stream => stream(w, now),
    }
}

/// The other P4 slot's manifest (`c6man::find_verified`): its image's SHA-256 verified first, then exactly one
/// manifest in the whole verified image, never from bytes that did not verify (#734 decision; review H1: this gate must
/// not fail open). One pass (the verify and the scan read the image once each, a few hundred KB); then the bundle's
/// first window is asked for.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn scan(w: &mut Work) {
    let Some(own) = w.s.mgr.target().map(|t| t.slot) else { return end(w, Err("no_target")) };
    let slot = 1 - own;
    let part = layout::KERNEL_SLOTS[usize::from(slot)];
    let Some(mut f) = SpiFlash::take() else { return }; // busy: the next pass
    let found = c6man::find_verified(&mut f, part.offset, part.size, &mut || {});
    drop(f);
    let m = match found {
        Ok(m) => m,
        Err(c6man::FindError::Image) => return end(w, Err("p4_image")),
        Err(c6man::FindError::None) => return end(w, Err("p4_no_manifest")),
        Err(c6man::FindError::Ambiguous) => return end(w, Err("p4_manifest_ambiguous")),
    };
    let part = |offset, i: &c6man::Image| Part { offset, len: i.len, crc32: i.crc32, md5: i.md5 };
    let (stage, kernel) = (part(c6::STAGE_AT, &m.stage), part(c6sel::SLOT_AT[usize::from(slot)], &m.kernel));
    match Target::new(slot, m.fw_id, m.link_major, stage, kernel) {
        Ok(t) => {
            kreplyln!("c6up p4 slot={} names fw={:08x} link={}", slot_name(slot), t.fw_id, t.link_major);
            (w.s.inst.target, w.s.inst.step) = (Some(t), Step::Header);
            ask(w, 0, crate::timebase::now_us());
        }
        Err(e) => end(w, Err(e.name())),
    }
}

/// The bundle's header, once its first window is held: exactly the paired manifest's image, or nothing is touched.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn header(w: &mut Work, now: u64) {
    if let Err(e) = arrival(w, now) {
        return end(w, Err(e));
    }
    let Some((0, len)) = queue().window() else {
        // not asked yet: the slot was busy with another job when it was
        if w.s.inst.asked.is_none() {
            ask(w, 0, now);
        }
        return;
    };
    let Some(t) = w.s.inst.target else { return end(w, Err("no_target")) };
    let avail = match w.s.inst.src {
        Some(Source::Usb { total }) => total,
        Some(Source::Slot { .. }) => layout::SLOT_C6_LEN,
        _ => c6img::BUNDLE_MAX,
    };
    let held = &staging()[..(len as usize).min(STAGE_LEN)];
    let b = match c6img::parse(held, avail) {
        Ok(b) => b,
        Err(_) => return end(w, Err("bundle_header")),
    };
    let Some((fw_id, s, k)) = b.lichen() else { return end(w, Err("bundle_layout")) };
    let part = |offset, p: &c6img::Part| Part { offset, len: p.len, crc32: p.crc32, md5: p.md5 };
    if let Err(e) = c6mgr::matches(&t, fw_id, part(c6::STAGE_AT, &s), part(t.kernel.offset, &k)) {
        return end(w, Err(e));
    }
    // the new stage, in case the install has to rewrite the C6's (it is ahead of the kernel, in this first window):
    // checked here, before the install can erase anything (the kernel slot comes first, review-938b M1)
    let stage = super::ops::stage(w);
    let body = held.get(s.data_offset as usize..(s.data_offset + s.len) as usize);
    let Some(body) = body.filter(|b| b.len() <= stage.len()) else { return end(w, Err("stage_window")) };
    if let Err(e) = stage_body(w.s.inst.sig.as_ref(), t.stage, body) {
        return end(w, Err(e));
    }
    stage[..body.len()].copy_from_slice(body);
    w.s.inst.feed = Feed::new(k.data_offset, k.len);
    w.s.inst.feed.set_window(Some((0, len)));
    // a repair rewrites the working slot, and a signed install's kernel hash is checked: either reads the kernel part
    // whole before anything is erased (the signed hash then before the erase too, review-938 HIGH-1 a)
    if w.s.inst.sig.is_some() || w.s.mgr.target().is_some_and(|own| own.slot == t.slot) {
        (w.s.inst.step, w.s.inst.check) = (Step::Check, Some((PreRead::new(t.kernel), Md5::new())));
        return check(w, now);
    }
    start_install(w, now);
}

/// The bundle's stage against the signed hash (a signed install's) and against the manifest.
#[inline(never)]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn stage_body(sig: Option<&SigCheck>, part: Part, body: &[u8]) -> Result<(), &'static str> {
    if let Some(sig) = sig {
        sig.stage.matches(body.len() as u32, &lichen_kcore::sha::sha256_parts(&[body])).map_err(|e| e.name())?;
    }
    let (mut read, mut md5) = (PreRead::new(part), Md5::new());
    read.update(body);
    md5.update(body);
    read.finish(md5.finalize()).map(|_| ()).map_err(|_| "stage_body")
}

/// The manager's install of the install's target, the bundle checked as far as it can be before an erase.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn start_install(w: &mut Work, now: u64) {
    let Some(t) = w.s.inst.target else { return end(w, Err("no_target")) };
    let len = t.kernel.len;
    match w.s.mgr.install(t) {
        Ok(a) => {
            w.s.inst.step = Step::Stream;
            say(w.s.inst.auto, format_args!("writing fw={:08x} slot={} len={len}", t.fw_id, slot_name(t.slot)));
            begin(w, a, now);
        }
        Err(e) => end(w, Err(e)),
    }
}

/// A repair's pre-read (review-938 HIGH-1 a): the kernel part's bytes from the windows in order, `CHECK_CHUNK` a pass,
/// into `PreRead` against the manifest the header matched. A body that does not match ends the repair before anything
/// is erased.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn check(w: &mut Work, now: u64) {
    if let Err(e) = arrival(w, now) {
        return end(w, Err(e));
    }
    let Some(k) = w.s.inst.target.map(|t| t.kernel) else { return end(w, Err("no_target")) };
    let Some(pos) = w.s.inst.check.as_ref().map(|(r, _)| r.pos()) else { return end(w, Err("check")) };
    if pos == k.len {
        return check_end(w, now);
    }
    // the part's next bytes through the install's own feed (`header` set it to the kernel part)
    let held = queue().window();
    w.s.inst.feed.set_window(held);
    let n = (k.len - pos).min(CHECK_CHUNK);
    let bytes = match w.s.inst.feed.range(pos, n) {
        Ok(r) => staging().get(r).unwrap_or(&[]),
        // the window that holds them is still to come: the held one goes back, the next is asked for
        Err(at) => {
            if w.s.inst.asked.is_none() {
                if held.is_some_and(|(h, _)| h == at) {
                    return end(w, Err("short"));
                }
                if held.is_some() {
                    queue().release();
                }
                ask(w, at, now);
            }
            return;
        }
    };
    if bytes.is_empty() {
        return end(w, Err("check_window"));
    }
    // the signed kernel hash, in order: the pre-read is its only feed
    if let Some(sig) = w.s.inst.sig.as_mut() {
        sig.feed(pos, bytes);
    }
    let Some((read, md5)) = w.s.inst.check.as_mut() else { return };
    read.update(bytes);
    md5.update(bytes);
}

/// The pre-read is complete: the part as the manifest names it, or the repair ends with nothing erased.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn check_end(w: &mut Work, now: u64) {
    let Some((read, md5)) = w.s.inst.check.take() else { return end(w, Err("check")) };
    let Ok(read) = read.finish(md5.finalize()) else { return end(w, Err("kernel_body")) };
    if let Err(e) = sig_final(w) {
        return end(w, Err(e));
    }
    w.s.inst.read = Some(read);
    // the stream starts from the part's first window again
    if queue().window().is_some() {
        queue().release();
    }
    w.s.inst.feed.set_window(None);
    start_install(w, now);
}

/// The stream: the window it waits for, until the manager's install is over.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn stream(w: &mut Work, now: u64) {
    if w.s.mgr.installing().is_none() {
        let d = w.s.mgr.diag();
        let r = if d.up == Up::Done { sig_final(w) } else { Err(d.up_reason.unwrap_or("install")) };
        return end(w, r);
    }
    if let Err(e) = arrival(w, now) {
        return stop(w, now, e);
    }
    let held = queue().window();
    w.s.inst.feed.set_window(held);
    let Some(at) = w.s.inst.need.filter(|_| w.s.inst.asked.is_none()) else { return };
    match held {
        // the window the stream asked for came and still lacks its block: the file or upload ends too soon
        Some((h, _)) if h == at => stop(w, now, "short"),
        Some(_) => {
            queue().release();
            w.s.inst.feed.set_window(None);
            ask(w, at, now);
        }
        None => ask(w, at, now),
    }
}

/// A signed install's kernel check: the kernel part the pre-read delivered is the signed image (#866), checked before
/// the erase (`check_end`). A mismatch ends the install with nothing erased, so the updater never sets TRIAL for it.
/// The stream's own end finds it taken: Ok.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn sig_final(w: &mut Work) -> Result<(), &'static str> {
    match w.s.inst.sig.take() {
        Some(s) => s.kernel.finish().map_err(|e| e.name()),
        None => Ok(()),
    }
}

/// A failed card window, or an upload that stopped bringing bytes; else the asked window's arrival.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn arrival(w: &mut Work, now: u64) -> Result<(), &'static str> {
    if let Some(status) = w.s.inst.failed.take() {
        // a missing file is its own reason (#938: the card repair's usual one)
        return Err(if status == lichen_abi::err::ENOENT as i32 { "no_file" } else { "sd_read" });
    }
    if let (Some(at), Some((held, _))) = (w.s.inst.asked, queue().window())
        && held == at
    {
        (w.s.inst.asked, w.s.inst.need) = (None, None);
    }
    // an asked window that is gone without arriving (an upload whose digest failed, review-734 L7): asked again, a
    // few times
    if w.s.inst.asked.is_some() && !queue().window_open() {
        if w.s.inst.lost >= WINDOW_TRIES {
            return Err("window_lost");
        }
        (w.s.inst.lost, w.s.inst.asked) = (w.s.inst.lost + 1, None);
    }
    // the idle time counts from the last bytes that came in, not from the ask: a window takes minutes over USB
    let got = queue().received();
    if got != w.s.inst.got {
        (w.s.inst.got, w.s.inst.since) = (got, now);
    }
    let (idle, why) = match w.s.inst.src {
        Some(Source::Usb { .. }) => (UPLOAD_IDLE_US, "upload_timeout"),
        _ => (SD_IDLE_US, "sd_timeout"),
    };
    if w.s.inst.asked.is_some() && now.saturating_sub(w.s.inst.since) > idle {
        return Err(why);
    }
    Ok(())
}

/// Ask the source for the window from bundle byte `at`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn ask(w: &mut Work, at: u32, now: u64) {
    let (q, staging) = slot();
    let asked = match w.s.inst.src {
        // read here: the window is held when the next pass looks (`arrival`)
        Some(Source::Slot { at: base }) => {
            let n = layout::SLOT_C6_LEN.saturating_sub(at).min(SLOT_WINDOW);
            let Some(mut f) = SpiFlash::take() else { return }; // busy: the next pass asks again
            q.read_window(staging, at, n, |b| f.read(base + at, b).is_ok())
        }
        Some(Source::Sd { path, len }) => {
            let path = core::str::from_utf8(&path[..usize::from(len)]).unwrap_or("");
            q.request_window(path, at)
        }
        Some(Source::Usb { total }) if at < total => {
            let n = (total - at).min(JOB_WINDOW);
            let r = q.begin_window_put(at, n, STAGE_LEN);
            if r.is_ok() {
                kreplyln!("c6up want off={at} len={n}");
            }
            r
        }
        Some(Source::Usb { .. }) => return stop(w, now, "short"),
        None => return,
    };
    match asked {
        Ok(()) => (w.s.inst.asked, w.s.inst.since) = (Some(at), now),
        // another job holds the slot (a console upload, an app load): the next pass asks again
        Err(Refusal::Busy) => {}
        Err(e) => stop(w, now, e.name()),
    }
}

/// End the install from outside the manager's own course: an install in progress gets the failure as its answer (the
/// C6 is released onto its working pair); before it began, the install just ends.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn stop(w: &mut Work, now: u64, why: &'static str) {
    match w.s.mgr.install_abort(why) {
        Some(a) => {
            // the pending action is answered here: whatever the action in progress was doing is over
            w.s.op = super::ops::Op::Idle;
            begin(w, a, now);
            end(w, Err(why));
        }
        None => end(w, Err(why)),
    }
}

/// The install is over: the window goes back, the result line goes out.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn end(w: &mut Work, r: Result<(), &'static str>) {
    let t = w.s.inst.target;
    let q = queue();
    q.release_card();
    if !q.drop_window() && q.window().is_some() {
        q.release();
    }
    // fs is still writing this install's window: it lands held later, and the idle pass releases it then
    let orphan = q.window_open();
    let auto = w.s.inst.auto;
    w.s.inst.reset();
    w.s.inst.orphan = orphan;
    // the card repair is the manager's own: its end is no outcome of the updater's or a word's (`result`)
    if auto {
        w.s.mgr.auto_over();
    } else {
        w.s.inst.result = Some(match (r, t) {
            (Ok(()), Some(t)) => Ok((t.fw_id, t.slot)),
            (Ok(()), None) => Err("no_target"),
            (Err(e), _) => Err(e),
        });
    }
    match (r, t) {
        (Ok(()), Some(t)) => say(auto, format_args!("ok fw={:08x} slot={}", t.fw_id, slot_name(t.slot))),
        (Ok(()), None) => say(auto, format_args!("err reason=no_target")),
        (Err(e), _) => say(auto, format_args!("err reason={e}")),
    }
}

#[cfg(feature = "dev-c6up")]
fn step_name(s: Step) -> &'static str {
    match s {
        Step::Idle => "idle",
        Step::Scan => "scan",
        Step::Header => "header",
        Step::Check => "check",
        Step::Stream => "stream",
    }
}
