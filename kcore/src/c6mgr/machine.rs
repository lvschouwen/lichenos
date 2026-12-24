//! The manager's step machine (C6-local A/B, #734): boot check, the boot-time install session (the selector flip and the
//! recovery image), the release rule, bounds, the GOOD record after the P4's own GOOD, runtime re-handshake, diag.
use super::plan::{Rescue, Target, NO_MANIFEST};
use super::record::{self, next_sector, Install, Record};
use super::{FAST_BAUD, REHANDSHAKE_GAP_MS, ROM_BAUD, SESSIONS_PER_FW, SESSIONS_TOTAL, TRIES_PER_BOOT};
use crate::c6gate::{Closed, Gate};
use crate::c6rom::Part;

mod auto;
mod install;

use auto::Auto;
pub use auto::{card_path, Recovery, RepairSource, CARD_PATH_LEN, UPDATE_BUNDLE};

/// What a running C6 said about itself: its link HELLO (fw_id and major only) or its UART ID line (boot-core
/// `c6::IdLine`: fw_id, major, whether it came up from a watchdog reset, its slot and selector state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ident {
    pub fw_id: u32,
    pub link_major: Option<u8>,
    pub watchdog: bool,
    pub slot: Option<u8>,
    pub trial: Option<bool>,
}

/// The selector as the ROM read it: the slot the C6 stage boots and whether its record is TRIAL. None: no valid record
/// and a corrupt one, so the stage parks.
pub type Sel = Option<(u8, bool)>;

/// What the kernel does next. Every action but `Idle` and `Hold` is answered by exactly one `Event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Let the C6 run its own flash: strap high, EN high; a C6 this boot put in its ROM loader is reset into its
    /// flash. Answer `Event::Released`. Only issued under the release rule.
    Release,
    /// Wait (bounded) for a link HELLO. Answer `Event::Hello`.
    Hello,
    /// Read the C6's UART ID line. Answer `Event::UartId`.
    UartId,
    /// Be in the C6's ROM loader with `Info` passed (a secured or foreign chip refused) at `baud`; `reset`: reset the C6
    /// into it first, otherwise only the rate changes. Answer `Event::Rom`.
    Rom { reset: bool, baud: u32 },
    /// Read both selector sectors (boot-core `c6sel`) through the ROM. Answer `Event::Selector`; the kernel keeps what it
    /// read for the next `WriteSelector` of this ROM session.
    ReadSelector,
    /// The ROM's MD5 of a part's flash range. Answer `Event::Md5`.
    Md5(Part),
    /// `c6rom::PartCheck` of the recovery bundle's stage and/or kernel from the P4's `c6rec`, against their CRC, before
    /// anything is erased. Answer `Event::Parts`.
    CheckRescue { stage: bool, kernel: bool },
    /// Erase and write `record` into the install record's `sector`, read it back. Answer `Event::Record`.
    WriteRecord { sector: u8, record: Record },
    /// `c6rom::Job::Write` of a recovery part (FLASH_BEGIN erases it), its ROM MD5 checked. Answer `Event::Done`.
    WritePart(Part),
    /// The stage rewritten in `c6rom::stage_writes` order (sector 0 blanked first, written last), each write's ROM MD5
    /// checked: from the recovery bundle (`rescue`) or from the full image the install brought. Answer `Event::Done`.
    WriteStage { part: Part, rescue: bool },
    /// A selector record naming `slot` (TRIAL or GOOD), into the sector not in use with the next seq
    /// (`c6sel::next_write` over this session's `ReadSelector`), its ROM MD5 checked. Answer `Event::Done`.
    WriteSelector { slot: u8, trial: bool },
    /// Write a full image's kernel part in one pass from the install source (`c6rom::Job::Stream`, #734): into a C6
    /// slot the selector does not name, its ROM MD5 checked. Answer `Event::Done`.
    Stream(Part),
    /// Keep the C6 in its ROM loader or reset (dark, no TX); reported. Nothing more this boot.
    Hold,
    /// Nothing to do: the C6 runs. `pair_good`, `c6_reset` and `tick` may start more.
    Idle,
}

impl Action {
    /// Writes either flash, or keeps the C6 dark: where a report-only manager stops (#734 first bench image).
    pub const fn mutates(&self) -> bool {
        matches!(
            self,
            Action::WriteRecord { .. }
                | Action::WritePart(_)
                | Action::WriteStage { .. }
                | Action::WriteSelector { .. }
                | Action::Stream(_)
                | Action::Hold
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Released,
    Hello(Option<(u32, u8)>),
    UartId(Option<Ident>),
    Rom(Result<(), &'static str>),
    Selector(Result<Sel, &'static str>),
    Md5(Result<[u8; 16], &'static str>),
    Parts(Result<(), &'static str>),
    Record(bool),
    Done(Result<(), &'static str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Checking,
    Installing,
    Running,
    Held,
}

impl State {
    pub const fn name(self) -> &'static str {
        match self {
            State::Checking => "checking",
            State::Installing => "installing",
            State::Running => "running",
            State::Held => "held",
        }
    }
}

/// A full-image install into the other C6 slot (#734, `Manager::install`), as the diag reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Up {
    None,
    Writing,
    /// The slot holds the image and the ROM's MD5 matched: the paired P4 slot's trial boot selects it.
    Done,
    Failed,
}

impl Up {
    pub const fn name(self) -> &'static str {
        match self {
            Up::None => "none",
            Up::Writing => "writing",
            Up::Done => "done",
            Up::Failed => "failed",
        }
    }
}

/// How the running image was found to be the right one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// Not established: released without a check (no manifest, a refused ROM).
    Unchecked,
    Hello,
    Uart,
    /// Stage, slot and selector matched in the ROM.
    Md5,
    /// Written and verified this boot (a selector flip, or the recovery image).
    Installed,
}

impl Via {
    pub const fn name(self) -> &'static str {
        match self {
            Via::Unchecked => "unchecked",
            Via::Hello => "hello",
            Via::Uart => "uart",
            Via::Md5 => "md5",
            Via::Installed => "installed",
        }
    }
}

/// The C6 manager's diag (#642 §7: firmware identity, install and recovery state, attempt counters). `Display` is the
/// one-line `c6mgr key=value ...` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diag {
    pub state: State,
    pub via: Via,
    /// The target's fw_id (0 until a manifest).
    pub fw_id: u32,
    /// The C6 slot paired with the booted P4 slot.
    pub slot: u8,
    /// The fw_id the C6 last reported (HELLO or UART ID).
    pub seen: Option<u32>,
    pub link_up: bool,
    /// The C6 runs the recovery image (c6rec: screen and link, no radio); the full image comes from #640.
    pub rescue: bool,
    /// Stage, slot and selector matched in the ROM but the C6 gave no ID: the right image, hung. Never rewritten.
    pub hung: bool,
    /// The selector's GOOD record is due once the P4's pair is GOOD (`pair_good`).
    pub good_due: bool,
    pub reason: Option<&'static str>,
    pub rom_entries: u8,
    pub tries: u8,
    pub sessions: u8,
    pub written: u8,
    pub installs_ok: u16,
    pub installs_failed: u16,
    pub resets: u16,
    pub rehandshakes: u16,
    pub suppressed: u16,
    /// The last full-image install this boot: its state, the C6 slot, the fw_id and why it failed.
    pub up: Up,
    pub up_slot: u8,
    pub up_fw: u32,
    pub up_reason: Option<&'static str>,
}

impl core::fmt::Display for Diag {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "c6mgr state={} via={} fw=0x{:08x} slot={} seen=",
            self.state.name(),
            self.via.name(),
            self.fw_id,
            if self.slot == 0 { "a" } else { "b" }
        )?;
        match self.seen {
            Some(s) => write!(f, "0x{s:08x}")?,
            None => f.write_str("-")?,
        }
        write!(
            f,
            " link={} rescue={} hung={} good_due={} sessions={} tries={} rom={} written={} ok={} fail={} resets={} \
             rehs={} supp={} reason={}",
            self.link_up as u8,
            self.rescue as u8,
            self.hung as u8,
            self.good_due as u8,
            self.sessions,
            self.tries,
            self.rom_entries,
            self.written,
            self.installs_ok,
            self.installs_failed,
            self.resets,
            self.rehandshakes,
            self.suppressed,
            self.reason.unwrap_or("-")
        )?;
        if self.up != Up::None {
            write!(
                f,
                " up={} up_slot={} up_fw=0x{:08x} up_reason={}",
                self.up.name(),
                if self.up_slot == 0 { "a" } else { "b" },
                self.up_fw,
                self.up_reason.unwrap_or("-")
            )?;
        }
        Ok(())
    }
}

/// What the ROM check found and a session must write, one bit each.
const STAGE: u8 = 1;
const KERNEL: u8 = 2;
const SEL: u8 = 4;
const ALL: u8 = STAGE | KERNEL | SEL;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    BootRelease,
    Hello,
    UartId,
    CheckRom,
    ReadSel,
    Md5Stage,
    /// The stage's MD5 over the length of candidate `i` (`stage_candidates`): another length than those asked so far.
    Md5StageAlt(u8),
    Md5Kernel,
    Md5KernelRescue,
    Rescue,
    Begin,
    TryRom,
    Write(u8),
    Clear,
    Release(Via),
    ConfirmRelease(Via),
    ConfirmHello(Via),
    ConfirmUart(Via),
    Running,
    Rehandshake,
    GoodRom,
    GoodRead,
    GoodWrite,
    GoodRecord,
    GoodRelease,
    Held,
    UpRecord,
    UpRom,
    UpSel,
    UpStage,
    UpWrite,
    UpStageRecord,
    UpStageWrite,
    UpStageMd5,
    UpOwnMd5,
    UpStageClear,
    UpRelease,
}

pub struct Manager {
    phase: Phase,
    pending: Action,
    target: Option<Target>,
    /// The slot carries a manifest, but it gives no target: nothing to prove the C6 against (`gate`).
    unpaired: bool,
    rescue: Option<Rescue>,
    /// The P4's own bootstate is a trial this boot: a selector the manager writes is TRIAL, GOOD follows `pair_good`.
    p4_trial: bool,
    rec: Option<(u8, Record)>,
    /// Something on the C6 was erased or written this boot (from the moment the action is issued).
    erased: bool,
    /// Stage, slot and selector found right in the ROM, or verified after their write, this boot.
    verified: u8,
    /// What the session writes (STAGE, KERNEL from the recovery bundle, SEL), in that order.
    todo: u8,
    /// The slot holds the recovery image (found or written).
    rescue_in_slot: bool,
    /// `pair_good` ran this boot (one ROM entry per boot at most).
    good_tried: bool,
    /// The paired image showed itself this boot: the target's fw_id and link major, by HELLO or by an ID line not
    /// from a watchdog reset (the P4 GOOD gate, `gate`).
    proven: bool,
    sel: Sel,
    session: u8,
    total: u8,
    tries: u8,
    last_rehs: Option<u64>,
    rehs_due: bool,
    /// The full-image install in progress (`install`): the image the slot is to hold, and its ROM tries.
    up: Option<(Target, u8)>,
    /// The install repairs the working pair's own slot (the C6 runs c6rec there): record first, hold on failure.
    up_repair: bool,
    /// The repair's own stream began: the working slot is erased by this install (not by the boot's session).
    up_erased: bool,
    /// The install rewrites the stage after the kernel: the C6's is neither the new pair's nor the recovery bundle's.
    up_stage: bool,
    /// This boot wrote c6rec's stage, and no install has written another since: the recorded stage is gone (`rec_stage`).
    forget_stage: bool,
    /// The repair from the card (#938, `auto`): armed by a kernel that can read it, once per boot.
    auto: Auto,
    /// The fw_id whose card repair began and did not verify, and how often (the record's marker, #938): every record
    /// written carries it.
    card: Option<(u32, u8)>,
    diag: Diag,
}

impl Manager {
    /// A manager for this boot, from the install record in force (`record::current` of both sectors).
    pub fn new(rec: Option<(u8, Record)>) -> Manager {
        let diag = Diag {
            state: State::Checking,
            via: Via::Unchecked,
            fw_id: 0,
            slot: 0,
            seen: None,
            link_up: false,
            rescue: false,
            hung: false,
            good_due: rec.is_some_and(|(_, r)| r.good_pending),
            reason: None,
            rom_entries: 0,
            tries: 0,
            sessions: 0,
            written: 0,
            installs_ok: 0,
            installs_failed: 0,
            resets: 0,
            rehandshakes: 0,
            suppressed: 0,
            up: Up::None,
            up_slot: 0,
            up_fw: 0,
            up_reason: None,
        };
        Manager {
            phase: Phase::Start,
            pending: Action::Idle,
            target: None,
            unpaired: false,
            rescue: None,
            p4_trial: false,
            rec,
            erased: false,
            verified: 0,
            todo: 0,
            rescue_in_slot: false,
            good_tried: false,
            proven: false,
            sel: None,
            session: 0,
            total: 0,
            tries: 0,
            last_rehs: None,
            rehs_due: false,
            up: None,
            up_repair: false,
            up_erased: false,
            up_stage: false,
            forget_stage: false,
            auto: Auto::Off,
            card: rec.and_then(|(_, r)| r.card_tries),
            diag,
        }
    }

    /// Begin the boot check: the booted P4 slot's target (from its C6 manifest, or why there is none: `NO_MANIFEST` for
    /// a slot without one), the recovery
    /// bundle if `c6rec` holds a sound one, and whether the P4 itself boots on trial. The first action.
    pub fn start(&mut self, target: Result<Target, &'static str>, rescue: Option<Rescue>, p4_trial: bool) -> Action {
        if self.phase != Phase::Start {
            return self.pending;
        }
        // a recovery image that says it is the target could never be told from it (the C6's recovery build reports
        // the complement of its commit's id for that reason): without a distinct identity it is no rescue
        self.rescue = rescue.filter(|r| target.as_ref().ok().is_none_or(|t| t.fw_id != r.fw_id));
        self.p4_trial = p4_trial;
        match target {
            Err(t) => {
                self.unpaired = t != NO_MANIFEST;
                self.refused(t)
            }
            Ok(t) => {
                self.diag.fw_id = t.fw_id;
                self.diag.slot = t.slot;
                self.target = Some(t);
                if self.marker() {
                    self.enter_check_rom()
                } else {
                    self.go(Phase::BootRelease, Action::Release)
                }
            }
        }
    }

    pub fn diag(&self) -> Diag {
        self.diag
    }

    pub fn target(&self) -> Option<&Target> {
        self.target.as_ref()
    }

    pub fn rescue(&self) -> Option<&Rescue> {
        self.rescue.as_ref()
    }

    /// The fw_id a selector record written now names (informational in the record): the recovery image's once it is
    /// in the slot, otherwise the target's.
    pub fn slot_fw_id(&self) -> u32 {
        match (self.rescue_in_slot, self.rescue, self.target) {
            (true, Some(r), _) => r.fw_id,
            (_, _, Some(t)) => t.fw_id,
            _ => 0,
        }
    }

    /// The action the manager waits on an event for (or `Idle`/`Hold` at rest).
    pub fn pending(&self) -> Action {
        self.pending
    }

    /// The answer to the pending action. An event that does not answer it is ignored (a kernel bug, caught by the
    /// debug assertion) and the pending action stands.
    pub fn next(&mut self, ev: Event) -> Action {
        let a = match (self.phase, ev) {
            (Phase::BootRelease, Event::Released) => self.go(Phase::Hello, Action::Hello),
            (Phase::Hello, Event::Hello(h)) => self.on_hello(h),
            (Phase::UartId, Event::UartId(u)) => self.on_uart(u),
            (Phase::CheckRom, Event::Rom(r)) => self.on_rom(r),
            (Phase::ReadSel, Event::Selector(r)) => self.on_sel(r),
            (Phase::Md5Stage, Event::Md5(r)) => self.on_md5_stage(r, 0),
            (Phase::Md5StageAlt(i), Event::Md5(r)) => self.on_md5_stage(r, usize::from(i)),
            (Phase::Md5Kernel, Event::Md5(r)) => self.on_md5_kernel(r, false),
            (Phase::Md5KernelRescue, Event::Md5(r)) => self.on_md5_kernel(r, true),
            (Phase::Rescue, Event::Parts(r)) => self.on_rescue(r),
            (Phase::Begin, Event::Record(ok)) => self.on_begin(ok),
            (Phase::TryRom, Event::Rom(r)) => self.on_try_rom(r),
            (Phase::Write(w), Event::Done(r)) => self.on_write(w, r),
            (Phase::Clear, Event::Record(ok)) => self.on_clear(ok),
            (Phase::Release(via), Event::Released) => self.running(via),
            (Phase::ConfirmRelease(via), Event::Released) => self.go(Phase::ConfirmHello(via), Action::Hello),
            (Phase::ConfirmHello(via), Event::Hello(h)) => self.on_confirm_hello(via, h),
            (Phase::ConfirmUart(via), Event::UartId(u)) => self.on_confirm_uart(via, u),
            (Phase::Rehandshake, Event::Hello(h)) => self.on_rehandshake(h),
            (Phase::GoodRom, Event::Rom(r)) => self.on_good_rom(r),
            (Phase::GoodRead, Event::Selector(r)) => self.on_good_read(r),
            (Phase::GoodWrite, Event::Done(r)) => self.on_good_write(r),
            (Phase::GoodRecord, Event::Record(ok)) => self.on_good_record(ok),
            (Phase::GoodRelease, Event::Released) => self.go(Phase::ConfirmHello(self.diag.via), Action::Hello),
            (Phase::UpRecord, Event::Record(ok)) => self.on_up_record(ok),
            (Phase::UpRom, Event::Rom(r)) => self.on_up_rom(r),
            (Phase::UpSel, Event::Selector(r)) => self.on_up_sel(r),
            (Phase::UpStage, Event::Md5(r)) => self.on_up_stage(r),
            (Phase::UpWrite, Event::Done(r)) => self.on_up_write(r),
            (Phase::UpStageRecord, Event::Record(ok)) => self.on_up_stage_record(ok),
            (Phase::UpStageWrite, Event::Done(r)) => self.on_up_stage_write(r),
            (Phase::UpStageMd5, Event::Md5(r)) => self.on_up_stage_md5(r),
            (Phase::UpOwnMd5, Event::Md5(r)) => self.on_up_own_md5(r),
            (Phase::UpStageClear, Event::Record(ok)) => self.on_up_stage_clear(ok),
            (Phase::UpRelease, Event::Released) => self.go(Phase::ConfirmHello(self.diag.via), Action::Hello),
            _ => {
                debug_assert!(false, "c6mgr: {ev:?} does not answer {:?}", self.pending);
                return self.pending;
            }
        };
        self.pending = a;
        a
    }

    /// The P4 GOOD gate's verdict (`c6gate`, decision (A)): without a manifest the C6 is no condition; at rest, the
    /// pair is open only when the paired image proved itself (identity, link major, slot, answering, no watchdog
    /// reset) and is neither c6rec nor hung; held or anything else (a manifest without a target too) closes it; before
    /// rest, wait.
    pub fn gate(&self) -> Gate {
        if self.target.is_none() && !self.unpaired {
            return Gate::Open;
        }
        let d = &self.diag;
        match self.phase {
            Phase::Held => Gate::Closed(Closed::Held),
            Phase::Running if self.proven && !d.rescue && !d.hung => Gate::Open,
            // on c6rec with the card repair still to come or running (#938): its outcome decides
            Phase::Running if self.auto_waits() => Gate::Wait,
            Phase::Running => Gate::Closed(if d.rescue {
                Closed::Rescue
            } else if d.hung {
                Closed::Hung
            } else if d.via == Via::Unchecked {
                Closed::Unchecked
            } else {
                Closed::Identity
            }),
            _ => Gate::Wait,
        }
    }

    /// The P4's pair is GOOD (its bootstate confirmed, or already GOOD at boot): when the C6 selector still names its
    /// slot as TRIAL, write the GOOD record now (decision 2026-12-11: after the P4's GOOD, in the same boot; a cut
    /// between the two leaves TRIAL and the next boot's `pair_good` finishes it). Some(action) to carry out; None when
    /// nothing is due or the manager is busy. A ROM entry: the C6 resets, the link goes down and comes back.
    pub fn pair_good(&mut self) -> Option<Action> {
        if self.phase != Phase::Running || !self.diag.good_due || self.target.is_none() || self.good_tried {
            return None;
        }
        self.good_tried = true;
        self.diag.rom_entries = self.diag.rom_entries.saturating_add(1);
        Some(self.go(Phase::GoodRom, Action::Rom { reset: true, baud: ROM_BAUD }))
    }

    /// The C6 reset at runtime (the link saw it go away): a re-handshake, never a ROM entry or reflash, at most once
    /// per `REHANDSHAKE_GAP_MS`; one inside the gap runs once the gap has passed (`tick`).
    pub fn c6_reset(&mut self, now_ms: u64) -> Option<Action> {
        self.diag.resets = self.diag.resets.saturating_add(1);
        self.diag.link_up = false;
        if self.phase == Phase::Rehandshake {
            self.rehs_due = true;
            return None;
        }
        if self.phase != Phase::Running {
            return None;
        }
        if self.last_rehs.is_some_and(|l| now_ms < l.saturating_add(REHANDSHAKE_GAP_MS)) {
            self.diag.suppressed = self.diag.suppressed.saturating_add(1);
            self.rehs_due = true;
            return None;
        }
        Some(self.rehandshake(now_ms))
    }

    /// Time passes: a re-handshake held back by the gap runs now if the gap has passed.
    pub fn tick(&mut self, now_ms: u64) -> Option<Action> {
        let gap_over = self.last_rehs.is_none_or(|l| now_ms >= l.saturating_add(REHANDSHAKE_GAP_MS));
        (self.phase == Phase::Running && self.rehs_due && gap_over).then(|| self.rehandshake(now_ms))
    }

    fn go(&mut self, phase: Phase, a: Action) -> Action {
        self.phase = phase;
        self.pending = a;
        a
    }

    fn marker(&self) -> bool {
        self.rec.is_some_and(|(_, r)| r.installing())
    }

    fn fw_target(&self, id: u32, major: Option<u8>) -> bool {
        self.target.is_some_and(|t| t.fw_id == id && major.is_none_or(|m| m == t.link_major))
    }

    fn fw_rescue(&self, id: u32) -> bool {
        self.rescue.is_some_and(|r| r.fw_id == id)
    }

    fn slot_ok(&self, slot: Option<u8>) -> bool {
        self.target.is_some_and(|t| slot == Some(t.slot))
    }

    fn on_hello(&mut self, h: Option<(u32, u8)>) -> Action {
        match h {
            Some((id, major)) => {
                self.diag.seen = Some(id);
                // HELLO names no slot, and both can hold this image (a P4-only update): the ID line must name the
                // paired slot, or the ROM check moves the selector there
                if self.fw_target(id, Some(major)) || self.fw_rescue(id) {
                    self.diag.link_up = true;
                    return self.go(Phase::UartId, Action::UartId);
                }
                self.enter_check_rom()
            }
            None => self.go(Phase::UartId, Action::UartId),
        }
    }

    /// The UART ID (after a matching HELLO, or without any): the right image in the right slot, not from a watchdog
    /// reset, is enough; a TRIAL selector makes the GOOD record due. Anything else (no line, another fw, another slot, a watchdog reset) goes to the ROM check.
    fn on_uart(&mut self, u: Option<Ident>) -> Action {
        if let Some(i) = u {
            self.diag.seen = Some(i.fw_id);
            if !i.watchdog && self.slot_ok(i.slot) {
                if i.trial == Some(true) {
                    self.diag.good_due = true;
                }
                let via = if self.diag.link_up { Via::Hello } else { Via::Uart };
                if self.fw_target(i.fw_id, i.link_major) {
                    self.proven = i.link_major.is_some();
                    return self.running(via);
                }
                if self.fw_rescue(i.fw_id) {
                    self.diag.rescue = true;
                    return self.running(via);
                }
            }
        }
        self.diag.link_up = false;
        self.enter_check_rom()
    }

    fn enter_check_rom(&mut self) -> Action {
        self.diag.rom_entries = self.diag.rom_entries.saturating_add(1);
        self.go(Phase::CheckRom, Action::Rom { reset: true, baud: ROM_BAUD })
    }

    fn on_rom(&mut self, r: Result<(), &'static str>) -> Action {
        match r {
            Ok(()) => self.go(Phase::ReadSel, Action::ReadSelector),
            Err(t) => self.refused(t),
        }
    }

    fn on_sel(&mut self, r: Result<Sel, &'static str>) -> Action {
        let Some(t) = self.target else { return self.refused("no_target") };
        match r {
            Err(e) => self.failed(e),
            Ok(sel) => {
                self.sel = sel;
                if sel.is_some_and(|(s, _)| s == t.slot) {
                    self.verified |= SEL;
                } else {
                    self.verified &= !SEL;
                }
                self.go(Phase::Md5Stage, Action::Md5(t.stage))
            }
        }
    }

    /// The stages the boot check accepts for this pair: its manifest's, the recovery bundle's, and the stage this P4
    /// last wrote when it is of the pair's link major (`record::Stage`, review-734 M1: one stage boots every pair of
    /// its major, so a rollback does not rewrite it).
    fn stage_candidates(&self, t: &Target) -> [Option<(u32, [u8; 16])>; 3] {
        let recorded = self.rec_stage().filter(|st| st.link_major == t.link_major).map(|st| (st.len, st.md5));
        [Some((t.stage.len, t.stage.md5)), self.rescue.map(|x| (x.stage.len, x.stage.md5)), recorded]
    }

    /// The stage's MD5 over candidate `pass`'s length (the ROM's MD5 covers exactly the range asked: a stage is only
    /// recognised by an MD5 over its own length); a candidate of another length gets its own pass.
    fn on_md5_stage(&mut self, r: Result<[u8; 16], &'static str>, pass: usize) -> Action {
        let Some(t) = self.target else { return self.refused("no_target") };
        let m = match r {
            Err(e) => return self.failed(e),
            Ok(m) => m,
        };
        let c = self.stage_candidates(&t);
        let len = c[pass].map_or(t.stage.len, |(l, _)| l);
        let ok = c.iter().flatten().any(|&(l, md5)| l == len && md5 == m);
        self.mark(STAGE, ok);
        let asked = |l: u32| c[..=pass].iter().flatten().any(|&(x, _)| x == l);
        let next = (pass + 1..c.len()).find(|&k| c[k].is_some_and(|(l, _)| !asked(l)));
        match (ok, next) {
            (false, Some(k)) => {
                let (len, md5) = c[k].unwrap_or((t.stage.len, t.stage.md5));
                let part = Part { offset: 0, len, crc32: 0, md5 };
                self.go(Phase::Md5StageAlt(k as u8), Action::Md5(part))
            }
            _ => self.go(Phase::Md5Kernel, Action::Md5(t.kernel)),
        }
    }

    /// The stage the record names, unless this boot's session wrote c6rec's over it.
    pub(super) fn rec_stage(&self) -> Option<record::Stage> {
        if self.forget_stage {
            return None;
        }
        self.rec.and_then(|(_, r)| r.stage)
    }

    /// The target's slot: its MD5 over the target's length, then (if that differs) over the recovery kernel's.
    fn on_md5_kernel(&mut self, r: Result<[u8; 16], &'static str>, rescue_pass: bool) -> Action {
        let Some(t) = self.target else { return self.refused("no_target") };
        let m = match r {
            Err(e) => return self.failed(e),
            Ok(m) => m,
        };
        let same_len = self.rescue.is_none_or(|x| x.kernel.len == t.kernel.len);
        let target = !rescue_pass && m == t.kernel.md5;
        let rescue = self.rescue.is_some_and(|x| m == x.kernel.md5 && (rescue_pass || same_len));
        if !target
            && !rescue
            && !rescue_pass
            && !same_len
            && let Some(x) = self.rescue
        {
            return self.go(Phase::Md5KernelRescue, Action::Md5(x.kernel));
        }
        self.rescue_in_slot = rescue;
        self.mark(KERNEL, target || rescue);
        self.todo = ALL & !self.verified;
        if self.tries > 0 {
            return self.after_recheck();
        }
        if self.todo == 0 {
            // the right image in the right slot, selected: a set record only needs its clear; otherwise the image is
            // the right one and gave no ID (or came up from a watchdog): reported, never rewritten
            if self.marker() {
                return self.clear();
            }
            self.diag.hung = true;
            return self.confirm(Via::Md5);
        }
        self.begin_session()
    }

    fn mark(&mut self, bit: u8, ok: bool) {
        if ok {
            self.verified |= bit;
        } else {
            self.verified &= !bit;
        }
    }

    /// A session writes what `todo` names: the recovery stage, the recovery kernel into the target's slot (never the
    /// other one), then the selector. A stage or kernel write needs a sound recovery bundle; without one the C6 keeps
    /// what it has (released under the rule, or held) and the full image comes from #640.
    fn begin_session(&mut self) -> Action {
        let Some(t) = self.target else { return self.refused("no_target") };
        if self.todo & (STAGE | KERNEL) != 0 && self.rescue.is_none() {
            return self.refused("no_rescue");
        }
        let (used, total) = match self.rec {
            Some((_, r)) if r.installing() => (if r.fw_id == t.fw_id { r.sessions } else { 0 }, r.total),
            _ => (0, 0),
        };
        self.diag.sessions = used;
        if used >= SESSIONS_PER_FW {
            return self.hold("exhausted");
        }
        if total >= SESSIONS_TOTAL {
            return self.hold("exhausted_total");
        }
        self.session = used + 1;
        self.total = total + 1;
        let (stage, kernel) = (self.todo & STAGE != 0, self.todo & KERNEL != 0);
        if stage || kernel {
            return self.go(Phase::Rescue, Action::CheckRescue { stage, kernel });
        }
        self.write_begin()
    }

    fn on_rescue(&mut self, r: Result<(), &'static str>) -> Action {
        match r {
            Ok(()) if self.tries > 0 => self.write_next(),
            Ok(()) => self.write_begin(),
            Err(t) => self.refused(t),
        }
    }

    /// The install record, written and read back before the session's first erase: a cut session is finished (or
    /// held) by the next boot, which goes straight to the ROM check.
    fn write_begin(&mut self) -> Action {
        let Some(t) = self.target else { return self.refused("no_target") };
        let good_pending = self.rec.is_some_and(|(_, r)| r.good_pending);
        let record = self.record(Install::Installing, t.fw_id, (self.session, self.total), good_pending);
        self.diag.state = State::Installing;
        self.put(Phase::Begin, record)
    }

    fn on_begin(&mut self, ok: bool) -> Action {
        let Action::WriteRecord { sector, record } = self.pending else { return self.refused("record") };
        if !ok {
            self.diag.state = State::Checking;
            return self.refused("record");
        }
        self.rec = Some((sector, record));
        self.diag.sessions = self.session;
        self.start_try()
    }

    fn start_try(&mut self) -> Action {
        self.tries += 1;
        self.diag.tries = self.tries;
        let rom = if self.tries == 1 {
            Action::Rom { reset: false, baud: FAST_BAUD }
        } else {
            self.diag.rom_entries = self.diag.rom_entries.saturating_add(1);
            Action::Rom { reset: true, baud: ROM_BAUD }
        };
        self.go(Phase::TryRom, rom)
    }

    /// The first try is already in the ROM (and read the selector there); a later try starts from a fresh ROM entry
    /// and checks everything again, so it writes only what differs now.
    fn on_try_rom(&mut self, r: Result<(), &'static str>) -> Action {
        if let Err(t) = r {
            return self.try_failed(t);
        }
        if self.tries > 1 {
            return self.go(Phase::ReadSel, Action::ReadSelector);
        }
        self.write_next()
    }

    fn after_recheck(&mut self) -> Action {
        if self.todo == 0 {
            return self.clear();
        }
        let (stage, kernel) = (self.todo & STAGE != 0, self.todo & KERNEL != 0);
        if (stage || kernel) && self.rescue.is_none() {
            return self.try_failed("no_rescue");
        }
        if stage || kernel {
            return self.go(Phase::Rescue, Action::CheckRescue { stage, kernel });
        }
        self.write_next()
    }

    fn write_next(&mut self) -> Action {
        let (Some(t), rescue) = (self.target, self.rescue) else { return self.try_failed("no_target") };
        for bit in [STAGE, KERNEL, SEL] {
            if self.todo & bit == 0 {
                continue;
            }
            self.erased = true;
            self.verified &= !bit;
            let a = match (bit, rescue) {
                (STAGE, Some(r)) => Action::WriteStage { part: r.stage, rescue: true },
                (KERNEL, Some(r)) => Action::WritePart(r.kernel),
                (SEL, _) => Action::WriteSelector { slot: t.slot, trial: self.p4_trial },
                _ => return self.try_failed("no_rescue"),
            };
            return self.go(Phase::Write(bit), a);
        }
        self.diag.installs_ok = self.diag.installs_ok.saturating_add(1);
        self.clear()
    }

    fn on_write(&mut self, bit: u8, r: Result<(), &'static str>) -> Action {
        if let Err(t) = r {
            return self.try_failed(t);
        }
        self.verified |= bit;
        self.todo &= !bit;
        self.diag.written = self.diag.written.saturating_add(1);
        match bit {
            // c6rec's stage over whatever the record named: accepted for every pair anyway
            STAGE => self.forget_stage = true,
            KERNEL => self.rescue_in_slot = true,
            SEL => {
                self.sel = self.target.map(|t| (t.slot, self.p4_trial));
                if self.p4_trial {
                    self.diag.good_due = true;
                }
            }
            _ => {}
        }
        self.write_next()
    }

    fn try_failed(&mut self, t: &'static str) -> Action {
        self.diag.reason = Some(t);
        if self.tries < TRIES_PER_BOOT {
            self.verified = 0;
            return self.start_try();
        }
        self.diag.installs_failed = self.diag.installs_failed.saturating_add(1);
        self.hold(t)
    }

    /// A failure while checking (no session yet): released onto the old flash where the rule allows it, else held.
    fn failed(&mut self, t: &'static str) -> Action {
        if self.tries > 0 {
            return self.try_failed(t);
        }
        self.refused(t)
    }

    fn clear(&mut self) -> Action {
        let Some(t) = self.target else { return self.refused("no_target") };
        // the ROM check found the pair's own kernel in its slot: the card's tries for it are over (#938)
        if !self.rescue_in_slot && self.verified & KERNEL != 0 && self.card.is_some_and(|(fw, _)| fw == t.fw_id) {
            self.card = None;
        }
        let record = self.record(Install::Clean, t.fw_id, (0, 0), self.diag.good_due);
        self.put(Phase::Clear, record)
    }

    /// A record of this boot's state (the next seq, the recorded stage, the card marker every record carries, #938).
    #[inline(never)]
    pub(super) fn record(
        &self,
        install: Install,
        fw_id: u32,
        (sessions, total): (u8, u8),
        good_pending: bool,
    ) -> Record {
        let seq = self.rec.map_or(1, |(_, r)| r.seq.wrapping_add(1));
        let (stage, card_tries) = (self.rec_stage(), self.card);
        Record { seq, install, fw_id, sessions, total, good_pending, stage, card_tries }
    }

    /// Write `record` into the sector not in use, as `phase`'s action.
    fn put(&mut self, phase: Phase, record: Record) -> Action {
        self.go(phase, Action::WriteRecord { sector: next_sector(self.rec), record })
    }

    /// A failed clear leaves the record set: the C6 still runs (everything verified this boot), and the next boot
    /// checks it again in the ROM and clears then.
    fn on_clear(&mut self, ok: bool) -> Action {
        match (ok, self.pending) {
            (true, Action::WriteRecord { sector, record }) => self.rec = Some((sector, record)),
            _ => self.diag.reason = Some("record_clear"),
        }
        let via = if self.diag.written > 0 { Via::Installed } else { Via::Md5 };
        self.confirm(via)
    }

    /// Release onto what the ROM check verified, then ask the booted image who it is.
    fn confirm(&mut self, via: Via) -> Action {
        self.diag.rescue = self.rescue_in_slot;
        match self.release(via) {
            Action::Release => self.go(Phase::ConfirmRelease(via), Action::Release),
            a => a,
        }
    }

    fn on_confirm_hello(&mut self, via: Via, h: Option<(u32, u8)>) -> Action {
        match h {
            Some((id, major)) => {
                self.diag.seen = Some(id);
                self.diag.link_up = self.fw_target(id, Some(major)) || self.fw_rescue(id);
                self.proven = self.fw_target(id, Some(major));
                self.diag.hung = false;
                self.running(via)
            }
            None => self.go(Phase::ConfirmUart(via), Action::UartId),
        }
    }

    /// No HELLO from the image just verified: without a UART ID either, it is hung. Reported, never rewritten.
    fn on_confirm_uart(&mut self, via: Via, u: Option<Ident>) -> Action {
        if let Some(i) = u {
            self.diag.seen = Some(i.fw_id);
        }
        self.diag.hung = u.is_none_or(|i| i.watchdog);
        self.proven = u.is_some_and(|i| {
            !i.watchdog && i.link_major.is_some() && self.fw_target(i.fw_id, i.link_major) && self.slot_ok(i.slot)
        });
        self.running(via)
    }

    /// The check ended without a verified pair: released onto the C6's own flash when the rule allows it (nothing
    /// written this boot, no record set), else held.
    fn refused(&mut self, t: &'static str) -> Action {
        self.diag.reason = Some(t);
        if (self.marker() || self.erased) && self.verified != ALL {
            return self.hold(t);
        }
        self.release(Via::Unchecked)
    }

    /// Every release goes through the rule: nothing written this boot and no record set, or stage, slot and selector
    /// all verified.
    fn release(&mut self, via: Via) -> Action {
        let rule = (!self.erased && !self.marker()) || self.verified == ALL;
        if !rule {
            return self.hold("unverified");
        }
        self.go(Phase::Release(via), Action::Release)
    }

    fn running(&mut self, via: Via) -> Action {
        self.diag.state = State::Running;
        self.diag.via = via;
        self.go(Phase::Running, Action::Idle)
    }

    fn hold(&mut self, t: &'static str) -> Action {
        self.diag.reason = Some(t);
        self.diag.state = State::Held;
        self.go(Phase::Held, Action::Hold)
    }

    fn rehandshake(&mut self, now_ms: u64) -> Action {
        self.last_rehs = Some(now_ms);
        self.rehs_due = false;
        self.diag.rehandshakes = self.diag.rehandshakes.saturating_add(1);
        self.go(Phase::Rehandshake, Action::Hello)
    }

    /// The re-handshake's answer is reported only: a wrong or missing HELLO at runtime never enters the ROM.
    fn on_rehandshake(&mut self, h: Option<(u32, u8)>) -> Action {
        if let Some((id, _)) = h {
            self.diag.seen = Some(id);
        }
        self.diag.link_up = h.is_some_and(|(id, major)| self.fw_target(id, Some(major)) || self.fw_rescue(id));
        self.go(Phase::Running, Action::Idle)
    }

    fn on_good_rom(&mut self, r: Result<(), &'static str>) -> Action {
        match r {
            Ok(()) => self.go(Phase::GoodRead, Action::ReadSelector),
            Err(t) => self.good_end(Some(t)),
        }
    }

    /// The GOOD record only for the slot the selector still names: anything else (a corrupt selector, another slot)
    /// is not this step's to change, and the next boot's check deals with it.
    fn on_good_read(&mut self, r: Result<Sel, &'static str>) -> Action {
        let Some(t) = self.target else { return self.good_end(Some("no_target")) };
        match r {
            Ok(Some((s, true))) if s == t.slot => {
                self.go(Phase::GoodWrite, Action::WriteSelector { slot: t.slot, trial: false })
            }
            Ok(Some((s, false))) if s == t.slot => self.good_record(),
            Ok(_) => self.good_end(Some("good_not_selected")),
            Err(e) => self.good_end(Some(e)),
        }
    }

    fn on_good_write(&mut self, r: Result<(), &'static str>) -> Action {
        match r {
            Ok(()) => {
                self.sel = self.sel.map(|(s, _)| (s, false));
                self.good_record()
            }
            Err(t) => self.good_end(Some(t)),
        }
    }

    fn good_record(&mut self) -> Action {
        self.diag.good_due = false;
        let Some(t) = self.target else { return self.good_end(Some("no_target")) };
        match self.rec {
            Some((_, r)) if r.good_pending => {
                let record = self.record(r.install, t.fw_id, (r.sessions, r.total), false);
                self.put(Phase::GoodRecord, record)
            }
            _ => self.good_end(None),
        }
    }

    fn on_good_record(&mut self, ok: bool) -> Action {
        match (ok, self.pending) {
            (true, Action::WriteRecord { sector, record }) => self.rec = Some((sector, record)),
            _ => self.diag.reason = Some("record_good"),
        }
        self.good_end(None)
    }

    /// Back to the C6's own flash after the GOOD step: a selector write never leaves an image half-written, so the
    /// release needs no verify; the booted image is asked who it is.
    fn good_end(&mut self, t: Option<&'static str>) -> Action {
        if t.is_some() {
            self.diag.reason = t;
        }
        self.go(Phase::GoodRelease, Action::Release)
    }
}

/// The hardware edges, one method per action (the kernel's implementation runs each over as many serve passes as it
/// needs and feeds `Manager::next` itself; this trait is the blocking shim `drive` and the tests use).
pub trait Edges {
    fn release(&mut self);
    fn hello(&mut self) -> Option<(u32, u8)>;
    fn uart_id(&mut self) -> Option<Ident>;
    fn rom(&mut self, reset: bool, baud: u32) -> Result<(), &'static str>;
    fn read_selector(&mut self) -> Result<Sel, &'static str>;
    fn md5(&mut self, part: Part) -> Result<[u8; 16], &'static str>;
    fn check_rescue(&mut self, stage: bool, kernel: bool) -> Result<(), &'static str>;
    fn write_record(&mut self, sector: u8, record: &Record) -> bool;
    fn write_part(&mut self, part: Part) -> Result<(), &'static str>;
    fn write_stage(&mut self, part: Part, rescue: bool) -> Result<(), &'static str>;
    fn write_selector(&mut self, slot: u8, trial: bool) -> Result<(), &'static str>;
    fn stream(&mut self, part: Part) -> Result<(), &'static str>;
    fn hold(&mut self);
}

/// Carry out one action; the event that answers it (None for `Idle` and `Hold`).
pub fn exec(e: &mut impl Edges, a: Action) -> Option<Event> {
    Some(match a {
        Action::Release => {
            e.release();
            Event::Released
        }
        Action::Hello => Event::Hello(e.hello()),
        Action::UartId => Event::UartId(e.uart_id()),
        Action::Rom { reset, baud } => Event::Rom(e.rom(reset, baud)),
        Action::ReadSelector => Event::Selector(e.read_selector()),
        Action::Md5(p) => Event::Md5(e.md5(p)),
        Action::CheckRescue { stage, kernel } => Event::Parts(e.check_rescue(stage, kernel)),
        Action::WriteRecord { sector, record } => Event::Record(e.write_record(sector, &record)),
        Action::WritePart(p) => Event::Done(e.write_part(p)),
        Action::WriteStage { part, rescue } => Event::Done(e.write_stage(part, rescue)),
        Action::WriteSelector { slot, trial } => Event::Done(e.write_selector(slot, trial)),
        Action::Stream(p) => Event::Done(e.stream(p)),
        Action::Hold => {
            e.hold();
            return None;
        }
        Action::Idle => return None,
    })
}

/// Run `a` and what follows it until the manager rests (`Idle` or `Hold`); at most `max` actions. The resting action.
pub fn drive(m: &mut Manager, e: &mut impl Edges, mut a: Action, max: usize) -> Action {
    for _ in 0..max {
        match exec(e, a) {
            Some(ev) => a = m.next(ev),
            None => return a,
        }
    }
    a
}
