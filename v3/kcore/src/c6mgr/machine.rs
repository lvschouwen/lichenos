//! The manager's step machine: boot check, install session, release rule, bounds, runtime re-handshake, diag.
use super::plan::{Plan, MAX_PARTS};
use super::record::{next_sector, Install, Record};
use super::{FAST_BAUD, REHANDSHAKE_GAP_MS, ROM_BAUD, SESSIONS_PER_FW, SESSIONS_TOTAL, TRIES_PER_BOOT};
use crate::c6rom::Part;

/// What the kernel does next. Every action but `Idle` and `Hold` is answered by exactly one `Event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Let the C6 run its own flash: strap high, EN high; a C6 this boot put in its ROM loader is reset into its
    /// flash. Answer `Event::Released`. Only issued under the release rule.
    Release,
    /// Wait (bounded) for a link HELLO and answer `Event::Hello` with its build_id and major, None without one.
    Hello,
    /// Read the C6's one-line UART ID and answer `Event::UartId`, None without one.
    UartId,
    /// Be in the C6's ROM loader with `Info` passed (a secured or foreign chip refused) at `baud`. `reset`: reset the
    /// C6 into its ROM loader first; otherwise it is there already and only the rate changes (a failed change resyncs
    /// at `ROM_BAUD`). Answer `Event::Rom`.
    Rom { reset: bool, baud: u32 },
    /// The ROM's MD5 of a part's flash range. Answer `Event::Md5`.
    Md5(Part),
    /// `c6rom::PartCheck` every part in `mask` (bit = plan index) from the P4's flash. Answer `Event::Parts`.
    CheckParts { mask: u8 },
    /// Erase and write `record` into the install record's `sector`, read it back. Answer `Event::Record`.
    WriteRecord { sector: u8, record: Record },
    /// Erase the C6's first sector and see the ROM's MD5 of it erased. Answer `Event::Done`.
    EraseCommit,
    /// `c6rom::Job::Write` of a part (FLASH_BEGIN erases it), its ROM MD5 checked. Answer `Event::Done`.
    WritePart(Part),
    /// Keep the C6 in its ROM loader or reset (dark, no TX); reported. Nothing more until `Manager::install`.
    Hold,
    /// Nothing to do: the C6 runs. Runtime events (`c6_reset`, `tick`) may start a re-handshake.
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Released,
    Hello(Option<(u32, u8)>),
    UartId(Option<u32>),
    Rom(Result<(), &'static str>),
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

/// How the running image was found to be the right one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// Not established: the C6 was released onto its whole image without a check (a bad bundle, a refused ROM).
    Unchecked,
    Hello,
    Uart,
    /// Every part's ROM MD5 matched.
    Md5,
    /// Installed and verified this boot.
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

/// The C6 manager's diag (#642 §7: firmware identity, install and recovery status, attempt counters). `Display` is the
/// one-line `c6mgr key=value ...` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diag {
    pub state: State,
    pub via: Via,
    /// The paired bundle's fw_id (0 until the bundle checked).
    pub fw_id: u32,
    /// The fw_id the C6 last reported (HELLO or UART ID).
    pub seen: Option<u32>,
    /// A link HELLO with the plan's fw_id and major was seen (boot or last re-handshake).
    pub link_up: bool,
    /// Every part's ROM MD5 matched but the C6 gave no ID: the right image, hung. Reported, never reflashed.
    pub hung: bool,
    /// The last failure or refusal token.
    pub reason: Option<&'static str>,
    pub rom_entries: u8,
    pub tries: u8,
    /// Install sessions used for this fw_id, this one included.
    pub sessions: u8,
    pub mismatched: u8,
    pub written: u8,
    pub installs_ok: u16,
    pub installs_failed: u16,
    pub resets: u16,
    pub rehandshakes: u16,
    pub suppressed: u16,
}

impl core::fmt::Display for Diag {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "c6mgr state={} via={} fw=0x{:08x} seen=", self.state.name(), self.via.name(), self.fw_id)?;
        match self.seen {
            Some(s) => write!(f, "0x{s:08x}")?,
            None => f.write_str("-")?,
        }
        write!(
            f,
            " link={} hung={} sessions={} tries={} rom={} mismatch={} written={} ok={} fail={} resets={} rehs={} \
             supp={} reason={}",
            self.link_up as u8,
            self.hung as u8,
            self.sessions,
            self.tries,
            self.rom_entries,
            self.mismatched,
            self.written,
            self.installs_ok,
            self.installs_failed,
            self.resets,
            self.rehandshakes,
            self.suppressed,
            self.reason.unwrap_or("-")
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    BootRelease,
    Hello,
    UartId,
    CheckRom,
    Md5(usize),
    Parts,
    Begin,
    TryRom,
    Erase,
    Write(usize),
    Clear,
    Release(Via),
    /// Released onto an image verified in the ROM (installed, or every part matched): ask the booted image for its
    /// ID, so link, seen and hung describe it.
    ConfirmRelease(Via),
    ConfirmHello(Via),
    ConfirmUart(Via),
    Running,
    Rehandshake,
    Held,
}

pub struct Manager {
    phase: Phase,
    pending: Action,
    plan: Option<Plan>,
    /// The install record in force and its sector.
    rec: Option<(u8, Record)>,
    /// Skip the cheap checks and the session bound (`install`).
    force: bool,
    /// Something on the C6 was erased this boot (counted from the moment the action is issued).
    erased: bool,
    /// Plan parts whose ROM MD5 matched or that verified after their write, since they were last erased.
    verified: u8,
    mismatch: u8,
    /// The parts a try writes, the commit part last.
    order: [u8; MAX_PARTS],
    order_n: usize,
    /// Sessions the record will hold once the session's record is written.
    session: u8,
    /// Sessions the record will hold across fw_ids (`SESSIONS_TOTAL`).
    total: u8,
    tries: u8,
    last_rehs: Option<u64>,
    rehs_due: bool,
    diag: Diag,
}

impl Manager {
    /// A manager for this boot, from the install record in force (`record::current` of both sectors).
    pub fn new(rec: Option<(u8, Record)>) -> Manager {
        let diag = Diag {
            state: State::Checking,
            via: Via::Unchecked,
            fw_id: 0,
            seen: None,
            link_up: false,
            hung: false,
            reason: None,
            rom_entries: 0,
            tries: 0,
            sessions: 0,
            mismatched: 0,
            written: 0,
            installs_ok: 0,
            installs_failed: 0,
            resets: 0,
            rehandshakes: 0,
            suppressed: 0,
        };
        Manager {
            phase: Phase::Start,
            pending: Action::Idle,
            plan: None,
            rec,
            force: false,
            erased: false,
            verified: 0,
            mismatch: 0,
            order: [0; MAX_PARTS],
            order_n: 0,
            session: 0,
            total: 0,
            tries: 0,
            last_rehs: None,
            rehs_due: false,
            diag,
        }
    }

    /// Begin the boot check with the booted slot's paired bundle, as the kernel found it: its header's hash checked
    /// (the bundle is outside the stage's SHA) and turned into a plan, or the refusal token. The first action.
    pub fn start(&mut self, bundle: Result<Plan, &'static str>) -> Action {
        if self.phase != Phase::Start {
            return self.pending;
        }
        self.on_bundle(bundle)
    }

    pub fn diag(&self) -> Diag {
        self.diag
    }

    pub fn plan(&self) -> Option<&Plan> {
        self.plan.as_ref()
    }

    /// The action the manager waits on an event for (or `Idle`/`Hold` at rest).
    pub fn pending(&self) -> Action {
        self.pending
    }

    /// The `c6 install` command: a fresh session that skips the cheap checks and the per-fw_id bound. Only at rest
    /// (running or held); None while the manager is busy.
    pub fn install(&mut self, bundle: Result<Plan, &'static str>) -> Option<Action> {
        if !matches!(self.phase, Phase::Running | Phase::Held) {
            return None;
        }
        self.force = true;
        // A flash this boot erased and then verified whole, with the record clear, is as good as one never touched:
        // a refused `c6 install` may release it again (rev-734 L3).
        if !self.marker() && self.all_verified() {
            self.erased = false;
        }
        self.verified = 0;
        self.diag.written = 0;
        self.mismatch = 0;
        self.tries = 0;
        self.diag.state = State::Checking;
        self.diag.reason = None;
        self.diag.hung = false;
        Some(self.on_bundle(bundle))
    }

    /// The answer to the pending action. An event that does not answer it is ignored (a kernel bug, caught by the
    /// debug assertion) and the pending action stands.
    pub fn next(&mut self, ev: Event) -> Action {
        let a = match (self.phase, ev) {
            (Phase::BootRelease, Event::Released) => self.go(Phase::Hello, Action::Hello),
            (Phase::Hello, Event::Hello(h)) => self.on_hello(h),
            (Phase::UartId, Event::UartId(u)) => self.on_uart(u),
            (Phase::CheckRom, Event::Rom(r)) => self.on_check_rom(r),
            (Phase::Md5(i), Event::Md5(r)) => self.on_md5(i, r),
            (Phase::Parts, Event::Parts(r)) => self.on_parts(r),
            (Phase::Begin, Event::Record(ok)) => self.on_begin(ok),
            (Phase::TryRom, Event::Rom(r)) => self.on_try_rom(r),
            (Phase::Erase, Event::Done(r)) => self.on_erase(r),
            (Phase::Write(pos), Event::Done(r)) => self.on_write(pos, r),
            (Phase::Clear, Event::Record(ok)) => self.on_clear(ok),
            (Phase::Release(via), Event::Released) => self.running(via),
            (Phase::ConfirmRelease(via), Event::Released) => self.go(Phase::ConfirmHello(via), Action::Hello),
            (Phase::ConfirmHello(via), Event::Hello(h)) => self.on_confirm_hello(via, h),
            (Phase::ConfirmUart(via), Event::UartId(u)) => self.on_confirm_uart(via, u),
            (Phase::Rehandshake, Event::Hello(h)) => self.on_rehandshake(h),
            _ => {
                debug_assert!(false, "c6mgr: {ev:?} does not answer {:?}", self.pending);
                return self.pending;
            }
        };
        self.pending = a;
        a
    }

    /// The C6 reset at runtime (the link saw it go away): a re-handshake, never a ROM entry or reflash, at most once
    /// per `REHANDSHAKE_GAP_MS`; one inside the gap is counted and runs once the gap has passed (`tick`).
    /// Some(Hello) to carry out; None: nothing new (busy, held, or inside the gap).
    pub fn c6_reset(&mut self, now_ms: u64) -> Option<Action> {
        self.diag.resets = self.diag.resets.saturating_add(1);
        self.diag.link_up = false;
        if self.phase == Phase::Rehandshake {
            // the C6 reset again while its HELLO is awaited: that answer may be lost, so run another after the gap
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

    fn all_parts(&self) -> u8 {
        self.plan.map_or(0, |p| ((1u16 << p.len()) - 1) as u8)
    }

    /// Every part's ROM MD5 matched, or verified after its write, this boot.
    fn all_verified(&self) -> bool {
        let all = self.all_parts();
        all != 0 && self.verified & all == all
    }

    fn fw_matches(&self, id: u32, major: Option<u8>) -> bool {
        self.plan.is_some_and(|p| p.fw_id == id && major.is_none_or(|m| m == p.link_major))
    }

    fn on_bundle(&mut self, r: Result<Plan, &'static str>) -> Action {
        match r {
            Err(t) => self.refused(t),
            Ok(plan) => {
                self.diag.fw_id = plan.fw_id;
                self.plan = Some(plan);
                if self.marker() || self.force {
                    self.enter_check_rom()
                } else {
                    self.go(Phase::BootRelease, Action::Release)
                }
            }
        }
    }

    fn on_hello(&mut self, h: Option<(u32, u8)>) -> Action {
        match h {
            Some((id, major)) => {
                self.diag.seen = Some(id);
                if self.fw_matches(id, Some(major)) {
                    self.diag.link_up = true;
                    return self.running(Via::Hello);
                }
                self.enter_check_rom()
            }
            None => self.go(Phase::UartId, Action::UartId),
        }
    }

    fn on_uart(&mut self, u: Option<u32>) -> Action {
        if let Some(id) = u {
            self.diag.seen = Some(id);
            if self.fw_matches(id, None) {
                return self.running(Via::Uart);
            }
        }
        self.enter_check_rom()
    }

    fn enter_check_rom(&mut self) -> Action {
        self.diag.rom_entries = self.diag.rom_entries.saturating_add(1);
        self.go(Phase::CheckRom, Action::Rom { reset: true, baud: ROM_BAUD })
    }

    fn on_check_rom(&mut self, r: Result<(), &'static str>) -> Action {
        match (r, self.plan) {
            (Ok(()), Some(p)) => self.go(Phase::Md5(0), Action::Md5(p.part(0))),
            (Err(t), _) => self.refused(t),
            (Ok(()), None) => self.refused("no_plan"),
        }
    }

    fn on_md5(&mut self, i: usize, r: Result<[u8; 16], &'static str>) -> Action {
        let Some(plan) = self.plan else { return self.refused("no_plan") };
        match r {
            Err(t) => self.refused(t),
            Ok(m) => {
                if m == plan.part(i).md5 {
                    self.verified |= 1 << i;
                } else {
                    self.mismatch |= 1 << i;
                }
                if i + 1 < plan.len() {
                    self.go(Phase::Md5(i + 1), Action::Md5(plan.part(i + 1)))
                } else {
                    self.md5_done(&plan)
                }
            }
        }
    }

    /// Every part's ROM MD5 is in: nothing to write (clear a set record, or report the hung right image), or begin a
    /// session for the mismatched parts plus the commit part.
    fn md5_done(&mut self, plan: &Plan) -> Action {
        self.diag.mismatched = self.mismatch.count_ones() as u8;
        if self.tries > 0 {
            return self.recheck_done(plan);
        }
        if self.mismatch == 0 {
            if self.marker() {
                return self.clear();
            }
            return self.confirm(Via::Md5);
        }
        let (used, total) = match self.rec {
            _ if self.force => (0, 0),
            Some((_, r)) if r.installing() => (if r.fw_id == plan.fw_id { r.sessions } else { 0 }, r.total),
            _ => (0, 0),
        };
        self.diag.sessions = used;
        if used >= SESSIONS_PER_FW {
            return self.hold("exhausted");
        }
        // a P4 flipping between slots with different pairs resets the per-fw_id count; this one it does not
        if total >= SESSIONS_TOTAL {
            return self.hold("exhausted_total");
        }
        self.session = used + 1;
        self.total = total + 1;
        self.set_order(plan);
        self.go(Phase::Parts, Action::CheckParts { mask: self.mismatch | (1 << plan.commit()) })
    }

    /// The parts a try writes: the mismatched ones in plan order, then the commit part.
    fn set_order(&mut self, plan: &Plan) {
        self.order_n = 0;
        let commit = plan.commit();
        for i in (0..plan.len()).filter(|&i| i != commit && self.mismatch & (1 << i) != 0) {
            self.order[self.order_n] = i as u8;
            self.order_n += 1;
        }
        self.order[self.order_n] = commit as u8;
        self.order_n += 1;
    }

    /// A later try's MD5 pass (from its fresh ROM entry) is in: everything matching needs only the clear; otherwise
    /// the try writes what differs now, so a part the first try wrote and verified is not written again. What
    /// differs now is checked against the P4's copy first, as the first try's set was (rev-734 L4).
    fn recheck_done(&mut self, plan: &Plan) -> Action {
        if self.mismatch == 0 {
            return self.clear();
        }
        self.set_order(plan);
        self.go(Phase::Parts, Action::CheckParts { mask: self.mismatch | (1 << plan.commit()) })
    }

    /// Release onto an image verified in the ROM, then ask the freshly booted image for its ID: link, seen and hung
    /// describe what runs now (a C6 a P4 reset left in its ROM loader gave none before the release).
    fn confirm(&mut self, via: Via) -> Action {
        match self.release(via) {
            Action::Release => self.go(Phase::ConfirmRelease(via), Action::Release),
            a => a,
        }
    }

    fn on_confirm_hello(&mut self, via: Via, h: Option<(u32, u8)>) -> Action {
        match h {
            Some((id, major)) => {
                self.diag.seen = Some(id);
                self.diag.link_up = self.fw_matches(id, Some(major));
                self.running(via)
            }
            None => self.go(Phase::ConfirmUart(via), Action::UartId),
        }
    }

    /// No HELLO from the image just verified: without a UART ID either, it is hung. Reported, never reflashed.
    fn on_confirm_uart(&mut self, via: Via, u: Option<u32>) -> Action {
        if let Some(id) = u {
            self.diag.seen = Some(id);
        }
        self.diag.hung = u.is_none();
        self.running(via)
    }

    fn on_parts(&mut self, r: Result<(), &'static str>) -> Action {
        let (Ok(()), Some(plan)) = (r, self.plan) else { return self.refused(r.err().unwrap_or("no_plan")) };
        if self.tries > 0 {
            return self.erase_commit(&plan);
        }
        let seq = self.rec.map_or(1, |(_, r)| r.seq.wrapping_add(1));
        let record =
            Record { seq, install: Install::Installing, fw_id: plan.fw_id, sessions: self.session, total: self.total };
        self.diag.state = State::Installing;
        self.go(Phase::Begin, Action::WriteRecord { sector: next_sector(self.rec), record })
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

    fn on_try_rom(&mut self, r: Result<(), &'static str>) -> Action {
        if let Err(t) = r {
            return self.try_failed(t);
        }
        let Some(plan) = self.plan else { return self.try_failed("no_plan") };
        if self.tries > 1 {
            return self.go(Phase::Md5(0), Action::Md5(plan.part(0)));
        }
        self.erase_commit(&plan)
    }

    fn erase_commit(&mut self, plan: &Plan) -> Action {
        self.erased = true;
        self.verified &= !(1 << plan.commit());
        self.go(Phase::Erase, Action::EraseCommit)
    }

    fn on_erase(&mut self, r: Result<(), &'static str>) -> Action {
        match r {
            Err(t) => self.try_failed(t),
            Ok(()) => self.write_at(0),
        }
    }

    fn write_at(&mut self, pos: usize) -> Action {
        let Some(plan) = self.plan else { return self.try_failed("no_plan") };
        let i = usize::from(self.order[pos]);
        self.verified &= !(1 << i);
        self.go(Phase::Write(pos), Action::WritePart(plan.part(i)))
    }

    fn on_write(&mut self, pos: usize, r: Result<(), &'static str>) -> Action {
        if let Err(t) = r {
            return self.try_failed(t);
        }
        self.verified |= 1 << self.order[pos];
        self.diag.written = self.diag.written.saturating_add(1);
        if pos + 1 < self.order_n {
            return self.write_at(pos + 1);
        }
        self.diag.installs_ok = self.diag.installs_ok.saturating_add(1);
        self.clear()
    }

    /// A try failed: the next try from a fresh ROM entry, or after the last one the C6 held (its record stays set,
    /// so the next boot goes to the ROM MD5s and counts another session).
    fn try_failed(&mut self, t: &'static str) -> Action {
        self.diag.reason = Some(t);
        if self.tries < TRIES_PER_BOOT {
            // the next try trusts nothing this one saw: it MD5s every part again from its fresh ROM entry
            self.verified = 0;
            self.mismatch = 0;
            return self.start_try();
        }
        self.diag.installs_failed = self.diag.installs_failed.saturating_add(1);
        self.hold(t)
    }

    fn clear(&mut self) -> Action {
        let Some(plan) = self.plan else { return self.refused("no_plan") };
        let seq = self.rec.map_or(1, |(_, r)| r.seq.wrapping_add(1));
        let record = Record { seq, install: Install::Clean, fw_id: plan.fw_id, sessions: 0, total: 0 };
        self.go(Phase::Clear, Action::WriteRecord { sector: next_sector(self.rec), record })
    }

    /// A failed clear leaves the record set: the C6 still runs (every part verified this boot), and the next boot
    /// verifies it again in the ROM and clears then.
    fn on_clear(&mut self, ok: bool) -> Action {
        match (ok, self.pending) {
            (true, Action::WriteRecord { sector, record }) => self.rec = Some((sector, record)),
            _ => self.diag.reason = Some("record_clear"),
        }
        let via = if self.diag.written > 0 { Via::Installed } else { Via::Md5 };
        self.confirm(via)
    }

    /// The check or session ended without a verified image: release the C6 onto its old, whole flash where the
    /// release rule allows it (nothing erased this boot, no record set), else hold it.
    fn refused(&mut self, t: &'static str) -> Action {
        self.diag.reason = Some(t);
        if (self.marker() || self.erased) && !self.all_verified() {
            return self.hold(t);
        }
        self.release(Via::Unchecked)
    }

    /// Every release goes through the rule; a path that reached here without it holds instead.
    fn release(&mut self, via: Via) -> Action {
        let rule = (!self.erased && !self.marker()) || self.all_verified();
        if !rule {
            return self.hold("unverified");
        }
        self.go(Phase::Release(via), Action::Release)
    }

    fn running(&mut self, via: Via) -> Action {
        self.diag.state = State::Running;
        self.diag.via = via;
        self.force = false;
        self.go(Phase::Running, Action::Idle)
    }

    fn hold(&mut self, t: &'static str) -> Action {
        self.diag.reason = Some(t);
        self.diag.state = State::Held;
        self.force = false;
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
        self.diag.link_up = h.is_some_and(|(id, major)| self.fw_matches(id, Some(major)));
        self.go(Phase::Running, Action::Idle)
    }
}

/// The hardware edges, one method per action (the kernel's implementation runs each over as many serve passes as it
/// needs and feeds `Manager::next` itself; this trait is the blocking shim `drive` and the tests use).
pub trait Edges {
    fn release(&mut self);
    fn hello(&mut self) -> Option<(u32, u8)>;
    fn uart_id(&mut self) -> Option<u32>;
    fn rom(&mut self, reset: bool, baud: u32) -> Result<(), &'static str>;
    fn md5(&mut self, part: Part) -> Result<[u8; 16], &'static str>;
    fn check_parts(&mut self, plan: &Plan, mask: u8) -> Result<(), &'static str>;
    fn write_record(&mut self, sector: u8, record: &Record) -> bool;
    fn erase_commit(&mut self) -> Result<(), &'static str>;
    fn write_part(&mut self, part: Part) -> Result<(), &'static str>;
    fn hold(&mut self);
}

/// Carry out one action; the event that answers it (None for `Idle` and `Hold`).
pub fn exec(e: &mut impl Edges, plan: Option<&Plan>, a: Action) -> Option<Event> {
    Some(match a {
        Action::Release => {
            e.release();
            Event::Released
        }
        Action::Hello => Event::Hello(e.hello()),
        Action::UartId => Event::UartId(e.uart_id()),
        Action::Rom { reset, baud } => Event::Rom(e.rom(reset, baud)),
        Action::Md5(p) => Event::Md5(e.md5(p)),
        Action::CheckParts { mask } => Event::Parts(plan.map_or(Err("no_plan"), |p| e.check_parts(p, mask))),
        Action::WriteRecord { sector, record } => Event::Record(e.write_record(sector, &record)),
        Action::EraseCommit => Event::Done(e.erase_commit()),
        Action::WritePart(p) => Event::Done(e.write_part(p)),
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
        let plan = m.plan;
        match exec(e, plan.as_ref(), a) {
            Some(ev) => a = m.next(ev),
            None => return a,
        }
    }
    a
}
