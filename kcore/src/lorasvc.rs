//! The radio service's logic (#637, `svc::lora`): what the kernel's lora service keeps between the apps and the C6's link
//! channel 3. Pure state; the link driver feeds it what the C6 says (`on_rx`, `on_ack`, `on_done`, `on_status`) and takes
//! the frames to send (`next_tx`), and the router calls `handle` for each request. It never decides whether a frame may go
//! on air: that is the C6's airtime policy (`lichen_link::airtime`), enforced against this very process if it were hostile.
//!
//! - **Apps send class 0 only**, and only with `cap::LORA` (checked here from the kernel-attested caps; inside the SD ceiling, granted with the user's approval at install, and distinct from the raw `cap::RADIO_TX`). Bulk is the update service's.
//! - **Frames arrive in parts** (a message holds 240 bytes, a frame 255): one assembly per connection, a part out of order
//!   drops it, a dead connection's assembly is dropped (`release`).
//! - **An all-zero service is a fresh one** (a kcore test pins it): the kernel keeps it in a zeroed PSRAM block, so no field
//!   has a zero that is not valid (slots carry a `used` flag, enums are stored as their wire byte).
//! - **Bounded everywhere:** a small transmit queue (`TXQ`, of which one process holds at most `TX_PER_PROC`, and the
//!   processes that wait take turns; full is `EBUSY`), a receive ring of the last `RXQ` frames with the
//!   loss counted per reader, the last `STATUSES` frame results kept for `TX_STATUS`, each
//!   told only to the process that sent the frame.
//! - **Airtime has an account per app** (`budget`, #974): a frame beyond what its app may send now ends `Airtime` without
//!   going to the C6, which keeps at most `HANDED_MAX` unanswered ones.
//! - **A radio that is not ready answers with its state**, never with a stale frame: off is `ENODEV`, a fault `EIO`, and
//!   losing the link empties the transmit queue and fails what was pending.
mod budget;

use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use budget::{cost_us, Accounts, Allowance, Charge, Meter};
use lichen_abi::err;
use lichen_abi::manifest::{cap, permits};
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::id;
use lichen_abi::svc::lora::{
    op, Budget, Info, Params, ParamsInfo, ParamsLast, ParamsRefusal, Prio, RadioState, Refusal, Reply, Request,
    SweepInfo, SweepLast, SweepRefusal, TxState, CHUNK, FRAME_MAX, SWEEP_STEPS_MAX,
};
use lichen_abi::svc::system::RadioState as Radio;
use lichen_abi::wire::{WireEnum, WireError};

/// How long a session's radio is kept from listening while the saved preset is applied (#936): a C6 that does not answer in
/// that time keeps the default and the radio listens.
pub const BOOT_WAIT_MS: u32 = 3_000;
/// How long the C6's answer to a sweep (#954) is waited for: the longest sweep is a quarter of a second.
pub const SWEEP_WAIT_MS: u32 = 2_000;
pub const RXQ: usize = 16;
pub const TXQ: usize = 4;
/// The places of `TXQ` one process may hold (#968), so that another can always queue a frame. MeshCore beside one other
/// sending app needs no more: a frame leaves the queue as soon as the link takes it.
pub const TX_PER_PROC: usize = 2;
const _: () = assert!(TX_PER_PROC < TXQ);
pub const STATUSES: usize = 16;
/// Frames the C6 has and has not answered for: what its queue holds, so it never refuses one as `Busy`. A second app
/// waits for one of them, or for both when the first had both places before it came (#974).
pub const HANDED_MAX: usize = 2;
/// What an answer may take beyond four of the longest frames at the preset in force (a sweep, the link).
const HANDED_SPARE_MS: u32 = 10_000;
/// Connections that may be assembling a frame at once.
pub const ASSEMBLERS: usize = 4;

#[derive(Clone, Copy)]
struct Frame {
    seq: u32,
    rssi_dbm: i16,
    snr_q4: i8,
    len: u8,
    data: [u8; FRAME_MAX],
}

const NO_ASM: Assembly = Assembly { used: false, pid: 0, prio: 0, total: 0, got: 0, data: [0; FRAME_MAX] };
const NO_FRAME: Frame = Frame { seq: 0, rssi_dbm: 0, snr_q4: 0, len: 0, data: [0; FRAME_MAX] };

#[derive(Clone, Copy)]
struct Assembly {
    used: bool,
    pid: u32,
    /// `Prio` as its wire byte.
    prio: u8,
    total: u8,
    got: u8,
    data: [u8; FRAME_MAX],
}

/// A frame for the C6.
#[derive(Clone, Copy)]
pub struct TxOut {
    used: bool,
    /// The id the C6 echoes in TX_ACK and TX_DONE (the link's `seq`).
    pub id: u16,
    /// The process that queued it.
    pid: u32,
    prio: u8,
    len: u8,
    data: [u8; FRAME_MAX],
}

const NO_TX: TxOut = TxOut { used: false, id: 0, pid: 0, prio: 0, len: 0, data: [0; FRAME_MAX] };

impl TxOut {
    pub fn prio(&self) -> Prio {
        Prio::from_u8(self.prio).unwrap_or(Prio::Advert)
    }

    pub fn frame(&self) -> &[u8] {
        self.data.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

#[derive(Clone, Copy)]
struct Status {
    used: bool,
    id: u16,
    /// The process whose frame it is: nobody else is told of it (#968).
    pid: u32,
    /// 0 pending, 1 sent (`airtime_us`), 2 refused (`refusal`).
    kind: u8,
    airtime_us: u32,
    refusal: u8,
    /// Airtime booked that an answer of the C6 may still correct (#974).
    charge: Charge,
    /// The driver sent the frame to the C6, at `handed_ms`.
    handed: bool,
    handed_ms: u32,
}

const NO_STATUS: Status = Status {
    used: false,
    id: 0,
    pid: 0,
    kind: 0,
    airtime_us: 0,
    refusal: 0,
    charge: Charge::NONE,
    handed: false,
    handed_ms: 0,
};

impl Status {
    fn new(pid: u32, id: u16, state: TxState) -> Status {
        let (kind, airtime_us, refusal) = match state {
            TxState::Pending => (0, 0, 0),
            TxState::Sent { airtime_us } => (1, airtime_us, 0),
            TxState::Refused(r) => (2, 0, r as u8),
        };
        Status { used: true, id, pid, kind, airtime_us, refusal, ..NO_STATUS }
    }
    fn set(&mut self, state: TxState) {
        let Status { charge, handed, handed_ms, .. } = *self;
        *self = Status { charge, handed, handed_ms, ..Status::new(self.pid, self.id, state) };
    }
    fn state(&self) -> TxState {
        match self.kind {
            1 => TxState::Sent { airtime_us: self.airtime_us },
            2 => TxState::Refused(Refusal::from_u8(self.refusal).unwrap_or(Refusal::Policy)),
            _ => TxState::Pending,
        }
    }
}

pub struct LoraSvc {
    info: Info,
    rx: [Frame; RXQ],
    rx_count: usize,
    rx_head: usize,
    rx_seq: u32,
    asm: [Assembly; ASSEMBLERS],
    tx: [TxOut; TXQ],
    next_id: u16,
    /// The process whose frame the driver took last: the turn passes on from it.
    last_pid: u32,
    statuses: [Status; STATUSES],
    /// The parameters an app asked for, valid while `params_want`.
    wanted: Params,
    link_up: bool,
    /// The connections that hold the service (bit = connection slot, `ipc::CONN_MAX` of them, at most 64: see its assert): the radio receives only
    /// while there is one.
    holders: u64,
    /// The owner switched the radio off (#952: airplane mode or the LoRa switch). False, the fresh service's zero, is on:
    /// the kernel sets it at every access, before anything else.
    off: bool,
    /// Receive was just wanted and the C6 has not reported since: a TX is `EAGAIN`, not `ENODEV`.
    awaiting: bool,
    /// The radio parameters in force as the C6 last reported them (#936), and whether it has reported in this session: an
    /// older C6 never does, so `params` means nothing until `params_known`.
    params: Params,
    params_known: bool,
    /// An app's `SET_PARAMS` waits for the driver to send it (`want`) or for the C6's answer (`sent`).
    params_want: bool,
    params_sent: bool,
    /// How the last request ended: 0 none yet, 1 taken, 2 + a `ParamsRefusal`.
    params_last: u8,
    /// The preset saved from an earlier session, to be applied at the start of this one (`saved_valid`), the step of that
    /// (0 to do, 1 sent and awaited, 2 done: the zero value of a fresh service has nothing saved, so nothing to do), when the
    /// session started and the last clock the service was given.
    saved: Params,
    saved_valid: bool,
    boot: u8,
    boot_since: u32,
    now_ms: u32,
    /// `saved` holds a preset the C6 took for an app and `save_due` has not handed out yet; when it last handed one out
    /// (`saved_once`: the clock may be anything at the first).
    unsaved_due: bool,
    saved_once: bool,
    saved_at: u32,
    sweep: Sweep,
    air: Accounts,
}

/// The band sweep (#954): one at a time and one result, for every app.
struct Sweep {
    /// The C6 has said in this session that it knows sweeps.
    known: bool,
    /// An app's `SWEEP` waits for the driver to send it (`want`) or for the C6's answer (`sent`), since `since`.
    want: bool,
    sent: bool,
    since: u32,
    /// How the last request ended: 0 none yet, 1 done, 1 + a `SweepRefusal`.
    last: u8,
    /// The C6 takes no other one before `wait_ms` after `wait_from`.
    wait_ms: u16,
    wait_from: u32,
    /// The last measurement: `seq` 0 is none.
    seq: u32,
    took_ms: u16,
    start_khz: u32,
    step_khz: u16,
    count: u8,
    levels: [u8; SWEEP_STEPS_MAX],
}

const NO_SWEEP: Sweep = Sweep {
    known: false,
    want: false,
    sent: false,
    since: 0,
    last: 0,
    wait_ms: 0,
    wait_from: 0,
    seq: 0,
    took_ms: 0,
    start_khz: 0,
    step_khz: 0,
    count: 0,
    levels: [0; SWEEP_STEPS_MAX],
};

/// A finished measurement from the C6, for `on_sweep`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Measured<'a> {
    pub took_ms: u16,
    pub start_khz: u32,
    pub step_khz: u16,
    pub levels: &'a [u8],
}

/// The least time between two presets handed out for saving: an app asking for one after another must not wear the settings
/// flash. The first goes at once, and the last asked for is always the one saved.
const SAVE_EVERY_MS: u32 = 10_000;

/// What a PARAMS_STATUS from the C6 was, for the kernel's glue.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParamsOutcome {
    /// The session's own report, or one nobody here asked for.
    Report,
    /// The answer to the saved preset sent at the start of the session.
    Boot(Result<(), ParamsRefusal>),
    /// The answer to an app's `SET_PARAMS`: a preset the C6 took (`Ok`) is kept for `save_due`.
    App(Result<(), ParamsRefusal>),
}

impl Default for LoraSvc {
    fn default() -> Self {
        LoraSvc::new()
    }
}

const OFF: Info = Info { state: RadioState::Off, region_cap_pm: 0, window_s: 0, used_ms: 0, left_ms: 0 };

impl LoraSvc {
    pub const fn new() -> Self {
        LoraSvc {
            info: OFF,
            rx: [NO_FRAME; RXQ],
            rx_count: 0,
            rx_head: 0,
            rx_seq: 0,
            asm: [NO_ASM; ASSEMBLERS],
            tx: [NO_TX; TXQ],
            next_id: 1,
            last_pid: 0,
            statuses: [NO_STATUS; STATUSES],
            wanted: Params { freq_khz: 0, bw_hz: 0, sf: 0, cr: 0, tx_dbm: 0 },
            link_up: false,
            holders: 0,
            off: false,
            awaiting: false,
            params: Params { freq_khz: 0, bw_hz: 0, sf: 0, cr: 0, tx_dbm: 0 },
            params_known: false,
            params_want: false,
            params_sent: false,
            params_last: 0,
            saved: Params { freq_khz: 0, bw_hz: 0, sf: 0, cr: 0, tx_dbm: 0 },
            saved_valid: false,
            boot: 0,
            boot_since: 0,
            now_ms: 0,
            unsaved_due: false,
            saved_once: false,
            saved_at: 0,
            sweep: NO_SWEEP,
            air: Accounts::new(),
        }
    }

    // ---- the radio mode ----

    /// Whether the radio should receive (`Radio { mode: Rx }`): somebody holds the service and it is not switched off.
    /// There is no transmit mode: a frame is its own request.
    pub fn wants_rx(&self) -> bool {
        self.holders != 0 && !self.off && !self.boot_holds()
    }

    /// The owner's switch (#952). Off: nothing is received or accepted, and what had not left fails now, whatever the C6
    /// last reported.
    pub fn set_off(&mut self, off: bool) {
        if off == self.off {
            return;
        }
        self.change_holding(|s| s.off = off);
        if off {
            self.awaiting = false;
            self.asm = [NO_ASM; ASSEMBLERS];
            // one already sent too: the C6's answer may be a session away, and nobody waits for it
            self.end_sweep(SweepRefusal::Off);
            self.fail_pending();
        }
    }

    /// The radio as RADIO_STATUS reports it (#952) and its frequency (0 unknown): switched off and no link are Off, a radio
    /// that may listen and has no listener is Idle.
    pub fn radio(&self) -> (Radio, u32) {
        let state = match self.info.state {
            _ if self.off || !self.link_up => Radio::Off,
            RadioState::Ready => Radio::Rx,
            RadioState::Fault => Radio::Fault,
            RadioState::Off => Radio::Idle,
        };
        (state, self.params_known().map_or(0, |p| p.freq_khz))
    }

    /// A connection made a request: it holds the service until it closes.
    fn hold(&mut self, conn: u8) {
        self.change_holding(|s| s.holders |= 1u64.checked_shl(u32::from(conn)).unwrap_or(0));
    }

    fn drop_hold(&mut self, conn: u8) {
        self.air.forget(conn);
        self.change_holding(|s| s.holders &= !1u64.checked_shl(u32::from(conn)).unwrap_or(0));
    }

    fn change_holding(&mut self, f: impl FnOnce(&mut Self)) {
        let was = self.wants_rx();
        f(self);
        match (was, self.wants_rx()) {
            (false, true) => self.awaiting = true,
            // nothing is sent with the radio off: what had not left fails now
            (true, false) => {
                self.awaiting = false;
                self.fail_pending();
            }
            _ => {}
        }
    }

    // ---- the link side ----

    /// The link to the C6 came up or went down. Down: the radio is not available, queued frames are dropped and what was
    /// pending is marked refused `Off`.
    pub fn set_link(&mut self, up: bool) {
        if up && !self.link_up {
            // the C6 starts `Off` in every session: the kernel says again what is wanted
            self.awaiting = self.wants_rx();
        }
        self.link_up = up;
        if !up {
            self.info = OFF;
            self.awaiting = false;
            // before `fail_pending`, which would call it switched off
            self.end_sweep(SweepRefusal::Lost);
            self.sweep.known = false;
            self.fail_pending();
            // the next session starts again at the C6's default, and a request that was out is lost with it
            self.params_known = false;
            self.refuse_params(ParamsRefusal::Lost);
            self.boot_end();
        }
    }

    // ---- the saved preset at the start of a session (#936) ----

    /// The link came up: this session starts at the C6's default. `saved` is the preset kept from before (None: the default),
    /// to be applied before the radio listens, for at most `BOOT_WAIT_MS`. One taken but not yet written is newer than `saved`.
    pub fn session_started(&mut self, now_ms: u32, saved: Option<Params>) {
        let saved = if self.unsaved_due { Some(self.saved) } else { saved };
        self.now_ms = now_ms;
        self.boot_since = now_ms;
        self.boot = 0;
        if let Some(p) = saved {
            self.saved = p;
        }
        self.saved_valid = saved.is_some();
        self.boot_settle();
    }

    /// The clock, once per pass. True when the wait for the saved preset just ran out (the glue logs it).
    pub fn tick(&mut self, now_ms: u32) -> bool {
        self.now_ms = now_ms;
        self.give_up(now_ms);
        if self.sweep.want && now_ms.wrapping_sub(self.sweep.since) >= SWEEP_WAIT_MS {
            self.end_sweep(SweepRefusal::Lost);
        }
        if self.boot != 2 && now_ms.wrapping_sub(self.boot_since) >= BOOT_WAIT_MS {
            let had = self.saved_valid;
            self.boot_end();
            return had;
        }
        false
    }

    /// A frame the C6 has not answered for in far longer than the two it holds take on air ends `Failed`, so that lost
    /// answers never stop the sending. It may have gone on air: its charge stays.
    fn give_up(&mut self, now_ms: u32) {
        let limit = self.cost(FRAME_MAX as u8) / 1000 * 4 + HANDED_SPARE_MS;
        let silent = |s: &&mut Status| s.used && s.handed && s.state() == TxState::Pending;
        for s in self.statuses.iter_mut().filter(silent) {
            if now_ms.wrapping_sub(s.handed_ms) >= limit {
                s.set(TxState::Refused(Refusal::Failed));
            }
        }
    }

    /// The radio is kept from listening until the saved preset has been applied or given up on.
    fn boot_holds(&self) -> bool {
        self.boot != 2 && self.saved_valid
    }

    fn boot_end(&mut self) {
        self.change_holding(|s| s.boot = 2);
    }

    /// Nothing saved, or what is saved is what the C6 runs: nothing to apply.
    fn boot_settle(&mut self) {
        if self.boot == 0 && (!self.saved_valid || (self.params_known && self.saved == self.params)) {
            self.boot_end();
        }
    }

    /// The saved preset is to be sent now: the C6 has reported, and runs something else.
    fn boot_wants_send(&self) -> bool {
        self.boot == 0 && self.saved_valid && self.params_known && self.saved != self.params
    }

    // ---- the radio parameters (#936) ----

    /// The parameters an app asked for, which the driver is to send to the C6 (until `took_params`).
    pub fn peek_params(&self) -> Option<Params> {
        if self.boot_wants_send() {
            return Some(self.saved);
        }
        (self.params_want && !self.params_sent).then_some(self.wanted)
    }

    /// The driver sent it: the C6's answer ends the request.
    pub fn took_params(&mut self) {
        if self.boot_wants_send() {
            self.boot = 1;
        } else if self.params_want {
            self.params_sent = true;
        }
    }

    /// The driver cannot send it (the values fail the band plan the kernel mirrors): the request ends refused.
    pub fn refuse_params(&mut self, why: ParamsRefusal) {
        if self.boot_wants_send() || self.boot == 1 {
            // the saved preset cannot go: the default stays, and the radio listens
            self.boot_end();
        } else if self.params_want {
            self.params_want = false;
            self.params_sent = false;
            self.params_last = 2 + why as u8;
        }
    }

    /// PARAMS_STATUS from the C6: the parameters in force now, and what it answered. The first one of a session is the report
    /// that tells the kernel the C6 knows parameters; it can end the wait for the saved preset (nothing to apply), or start it.
    pub fn on_params(&mut self, status: Result<(), ParamsRefusal>, params: Params) -> ParamsOutcome {
        self.params = params;
        self.params_known = true;
        if self.boot == 1 {
            // the saved preset's answer, whatever it was: the radio listens now
            self.boot_end();
            return ParamsOutcome::Boot(status);
        }
        let outcome = if self.params_sent {
            self.params_want = false;
            self.params_sent = false;
            self.params_last = match status {
                Ok(()) => 1,
                Err(r) => 2 + r as u8,
            };
            if status.is_ok() {
                self.saved = params;
                self.unsaved_due = true;
            }
            ParamsOutcome::App(status)
        } else {
            ParamsOutcome::Report
        };
        self.boot_settle();
        outcome
    }

    /// The preset to write now, once: the latest the C6 took for an app, no sooner than `SAVE_EVERY_MS` after the last one.
    /// The link may be down.
    pub fn save_due(&mut self, now_ms: u32) -> Option<Params> {
        if !self.unsaved_due || (self.saved_once && now_ms.wrapping_sub(self.saved_at) < SAVE_EVERY_MS) {
            return None;
        }
        self.unsaved_due = false;
        self.saved_once = true;
        self.saved_at = now_ms;
        Some(self.saved)
    }

    /// Whether the C6 has reported its parameters in this session, and what they are.
    pub fn params_known(&self) -> Option<Params> {
        self.params_known.then_some(self.params)
    }

    // ---- the band sweep (#954) ----

    /// A sweep an app asked for is to be sent to the C6 now (until `took_sweep`). Never to one that has not said it knows
    /// sweeps, nor to a radio that is not listening.
    pub fn wants_sweep(&self) -> bool {
        self.sweep.want && !self.sweep.sent && self.sweep.known && self.info.state == RadioState::Ready
    }

    pub fn took_sweep(&mut self) {
        self.sweep.sent = true;
    }

    fn end_sweep(&mut self, why: SweepRefusal) {
        if self.sweep.want {
            self.sweep.want = false;
            self.sweep.sent = false;
            self.sweep.last = 1 + why as u8;
        }
    }

    /// SWEEP_STATUS from the C6, which also says that it knows sweeps: `None` is that alone, else how one ended. A
    /// measurement whose request was given up on is kept all the same: it is the newest.
    pub fn on_sweep(&mut self, end: Option<Result<Measured<'_>, SweepRefusal>>, wait_ms: u16) {
        self.sweep.known = true;
        self.sweep.wait_ms = wait_ms;
        self.sweep.wait_from = self.now_ms;
        match end {
            None => {}
            Some(Err(why)) => self.end_sweep(why),
            Some(Ok(m)) => {
                let n = m.levels.len().min(SWEEP_STEPS_MAX);
                let s = &mut self.sweep;
                s.levels[..n].copy_from_slice(&m.levels[..n]);
                s.count = n as u8;
                (s.took_ms, s.start_khz, s.step_khz) = (m.took_ms, m.start_khz, m.step_khz);
                s.seq = s.seq.wrapping_add(1).max(1);
                (s.want, s.sent, s.last) = (false, false, 1);
            }
        }
    }

    fn sweep_wait(&self) -> u16 {
        let since = self.now_ms.wrapping_sub(self.sweep.wait_from);
        self.sweep.wait_ms.saturating_sub(u16::try_from(since).unwrap_or(u16::MAX))
    }

    /// `SWEEP`: queued for the driver; one that is already out serves this caller too. The C6 keeps the pace in earnest, the
    /// kernel only mirrors it to answer early.
    fn ask_sweep(&mut self) -> Result<Reply<'static>, isize> {
        if !self.link_up {
            return Err(err::ENODEV);
        }
        self.ready()?;
        if !self.sweep.known {
            return Err(err::EAGAIN);
        }
        if self.sweep.want {
            return Ok(Reply::SweepQueued);
        }
        if self.sweep_wait() != 0 {
            return Err(err::EBUSY);
        }
        (self.sweep.want, self.sweep.sent, self.sweep.since) = (true, false, self.now_ms);
        Ok(Reply::SweepQueued)
    }

    fn sweep_info(&self) -> SweepInfo<'_> {
        let s = &self.sweep;
        SweepInfo {
            known: s.known,
            pending: s.want,
            last: match s.last {
                0 => SweepLast::None,
                1 => SweepLast::Done,
                n => SweepLast::Refused(SweepRefusal::from_u8(n - 1).unwrap_or(SweepRefusal::Lost)),
            },
            seq: s.seq,
            wait_ms: self.sweep_wait(),
            took_ms: s.took_ms,
            start_khz: s.start_khz,
            step_khz: s.step_khz,
            levels: s.levels.get(..usize::from(s.count)).unwrap_or(&[]),
        }
    }

    /// Everything queued or pending is refused `Off`: the radio is not available, and the C6 has no body that says a frame it
    /// dropped was dropped.
    fn fail_pending(&mut self) {
        // one the C6 has is ended by its own answer
        if !self.sweep.sent {
            self.end_sweep(SweepRefusal::Off);
        }
        {
            for i in 0..TXQ {
                if self.tx[i].used {
                    let id = self.tx[i].id;
                    self.tx[i] = NO_TX;
                    // it never left, so it costs nothing
                    self.settle(id, TxState::Refused(Refusal::Off), Some(0));
                }
            }
            // one the C6 has may have gone on air: its charge stays unless the C6 says otherwise
            for s in self.statuses.iter_mut().filter(|s| s.used && s.state() == TxState::Pending) {
                s.set(TxState::Refused(Refusal::Off));
            }
        }
    }

    /// AIRTIME_STATUS from the C6 (mesh class).
    /// A radio that is not `Ready` (switched off, airplane mode, a fault) drops what it had accepted without saying which frames:
    /// what was queued here or pending is refused `Off`, so no status stays pending for ever.
    pub fn on_status(&mut self, info: Info) {
        self.info = info;
        if info.state != RadioState::Off || !self.wants_rx() {
            self.awaiting = false;
        }
        if info.state != RadioState::Ready {
            self.fail_pending();
        }
    }

    /// A frame the C6 heard. The oldest is dropped when the ring is full.
    pub fn on_rx(&mut self, rssi_dbm: i16, snr_q4: i8, frame: &[u8]) -> bool {
        if frame.is_empty() || frame.len() > FRAME_MAX {
            return false;
        }
        self.rx_seq = self.rx_seq.wrapping_add(1);
        let mut f = Frame { seq: self.rx_seq, rssi_dbm, snr_q4, len: frame.len() as u8, data: [0; FRAME_MAX] };
        f.data[..frame.len()].copy_from_slice(frame);
        if self.rx_count == RXQ {
            self.rx_head = (self.rx_head + 1) % RXQ;
            self.rx_count -= 1;
        }
        self.rx[(self.rx_head + self.rx_count) % RXQ] = f;
        self.rx_count += 1;
        true
    }

    /// The next frame for the C6, if any (it stays queued until `took_tx`; one is in flight to the C6 at a time is the
    /// driver's choice). The processes that wait take turns (#968), by rising pid from the last one served; a priority
    /// only orders one process's own frames.
    pub fn peek_tx(&self) -> Option<&TxOut> {
        let with_c6 = |s: &&Status| s.used && s.handed && s.state() == TxState::Pending;
        if self.statuses.iter().filter(with_c6).count() >= HANDED_MAX {
            return None;
        }
        let turn = self.last_pid.wrapping_add(1);
        self.tx.iter().filter(|t| t.used).min_by_key(|t| (t.pid.wrapping_sub(turn), t.prio, t.id))
    }

    /// The driver sent the frame `id` over the link: it leaves the queue (the C6 now owns it).
    pub fn took_tx(&mut self, id: u16) {
        for slot in self.tx.iter_mut().filter(|t| t.used && t.id == id) {
            self.last_pid = slot.pid;
            *slot = NO_TX;
        }
        if let Some(s) = self.statuses.iter_mut().find(|s| s.used && s.id == id) {
            s.handed = true;
            s.handed_ms = self.now_ms;
        }
    }

    /// TX_ACK from the C6.
    pub fn on_ack(&mut self, id: u16, status: Result<(), Refusal>) {
        if let Err(r) = status {
            self.settle(id, TxState::Refused(r), Some(0));
        }
    }

    /// TX_DONE from the C6.
    pub fn on_done(&mut self, id: u16, airtime_us: u32) {
        self.settle(id, TxState::Sent { airtime_us }, Some(airtime_us));
        // the C6's next status says the same; until it comes, what is left counts this frame
        let ms = airtime_us.div_ceil(1000);
        self.info.left_ms = self.info.left_ms.saturating_sub(ms);
        self.info.used_ms = self.info.used_ms.saturating_add(ms);
    }

    /// How frame `id` ended, or nothing when it is no longer remembered; `airtime_us` is what it turned out to cost.
    fn settle(&mut self, id: u16, state: TxState, airtime_us: Option<u32>) {
        let Some(s) = self.statuses.iter_mut().find(|s| s.used && s.id == id) else { return };
        if let Some(us) = airtime_us.filter(|_| s.charge.us != 0) {
            self.air.adjust(&s.charge, us);
            s.charge = Charge::NONE;
        }
        s.set(state);
    }

    /// Remembers a frame. When all are taken, one that has ended goes before one that waits, and of those the oldest of
    /// the process that has the most, so that one that sends much forgets its own before another's (#968). An id is 16
    /// bits and comes round again: an older entry under it goes first.
    fn remember(&mut self, entry: Status) {
        let pid = entry.pid;
        if let Some(s) = self.statuses.iter_mut().find(|s| s.used && s.id == entry.id) {
            *s = NO_STATUS;
        }
        let held = |p: u32| self.statuses.iter().filter(|s| s.used && s.pid == p).count() + usize::from(p == pid);
        let slot = self.statuses.iter().position(|s| !s.used).or_else(|| {
            let ended = |s: &Status| s.state() != TxState::Pending;
            let rank = |s: &Status| (ended(s), held(s.pid), self.next_id.wrapping_sub(s.id));
            (0..STATUSES).max_by_key(|&i| rank(&self.statuses[i]))
        });
        if let Some(s) = slot.and_then(|i| self.statuses.get_mut(i)) {
            *s = entry;
        }
    }

    /// A connection ended: its half-assembled frame goes.
    pub fn release(&mut self, pid: u32) {
        for a in self.asm.iter_mut().filter(|a| a.used && a.pid == pid) {
            *a = NO_ASM;
        }
    }

    // ---- the apps' side ----

    fn ready(&self) -> Result<(), isize> {
        match self.info.state {
            _ if self.off => Err(err::ENODEV),
            RadioState::Ready => Ok(()),
            RadioState::Off if self.awaiting || self.boot_holds() => Err(err::EAGAIN),
            RadioState::Off => Err(err::ENODEV),
            RadioState::Fault => Err(err::EIO),
        }
    }

    /// One request from connection `pid` with the kernel-attested `out_caps`. `Err` is the errno of the reply.
    pub fn handle<'a>(&'a mut self, pid: u32, out_caps: u32, req: &Request<'_>) -> Result<Reply<'a>, isize> {
        let o = match req {
            Request::Info => op::INFO,
            Request::Tx { .. } => op::TX,
            Request::Rx { .. } => op::RX,
            Request::TxStatus { .. } => op::TX_STATUS,
            Request::SetParams(_) => op::SET_PARAMS,
            Request::GetParams => op::GET_PARAMS,
            Request::Sweep => op::SWEEP,
            Request::GetSweep => op::GET_SWEEP,
            Request::Budget { .. } => op::BUDGET,
        };
        permits(out_caps, id::LORA, o, None)?;
        match *req {
            Request::Info if self.off => Ok(Reply::Info(Info { state: RadioState::Off, ..self.info })),
            // to an app that may send, what is left is what it may send
            Request::Info if out_caps & cap::LORA != 0 => {
                let free = self.allowance(pid).free_us / 1000;
                let left_ms = self.info.left_ms.min(u32::try_from(free).unwrap_or(u32::MAX));
                Ok(Reply::Info(Info { left_ms, ..self.info }))
            }
            Request::Info => Ok(Reply::Info(self.info)),
            Request::Tx { prio, total, off, part } => self.tx_part(pid, prio, total, off, part),
            Request::Rx { after, off } => self.rx_frame(after, off),
            Request::TxStatus { id } => {
                let own = |s: &&Status| s.used && s.id == id && s.pid == pid;
                let s = self.statuses.iter().find(own).ok_or(err::ENOENT)?;
                Ok(Reply::TxStatus(s.state()))
            }
            Request::SetParams(p) => self.set_params(p),
            Request::Sweep => self.ask_sweep(),
            Request::GetSweep => Ok(Reply::Sweep(self.sweep_info())),
            Request::Budget { len } => self.budget(pid, len),
            Request::GetParams => Ok(Reply::Params(ParamsInfo {
                known: self.params_known,
                pending: self.params_want,
                last: match self.params_last {
                    0 => ParamsLast::None,
                    1 => ParamsLast::Taken,
                    n => ParamsLast::Refused(ParamsRefusal::from_u8(n - 2).unwrap_or(ParamsRefusal::Lost)),
                },
                params: self.params,
            })),
        }
    }

    /// `SET_PARAMS`: queued for the driver, one at a time. The C6 decides; the kernel only mirrors its check to answer early.
    fn set_params(&mut self, p: Params) -> Result<Reply<'static>, isize> {
        if !self.link_up {
            return Err(err::ENODEV);
        }
        // the C6 has not said it knows parameters: just up, or too old to
        if !self.params_known {
            return Err(err::EAGAIN);
        }
        // the saved preset is being applied (the radio has not started listening): the same one-at-a-time rule
        if self.params_want || self.boot_holds() {
            return Err(err::EBUSY);
        }
        self.wanted = p;
        self.params_want = true;
        self.params_sent = false;
        Ok(Reply::ParamsQueued)
    }

    fn tx_part(&mut self, pid: u32, prio: Prio, total: u8, off: u8, part: &[u8]) -> Result<Reply<'static>, isize> {
        self.ready()?;
        let i = match self.asm.iter().position(|a| a.used && a.pid == pid) {
            Some(i) => i,
            None => self.asm.iter().position(|a| !a.used).ok_or(err::EBUSY)?,
        };
        let mut a = match self.asm[i] {
            a if a.used && off != 0 => a,
            _ => Assembly { used: true, pid, prio: prio as u8, total, got: 0, data: [0; FRAME_MAX] },
        };
        // the part must continue exactly where the last one ended, in the same frame
        if a.total != total || a.prio != prio as u8 || a.got != off {
            self.asm[i] = NO_ASM;
            return Err(err::EINVAL);
        }
        a.data[usize::from(off)..usize::from(off) + part.len()].copy_from_slice(part);
        a.got = off + part.len() as u8;
        if a.got < a.total {
            self.asm[i] = a;
            return Ok(Reply::TxMore);
        }
        self.asm[i] = NO_ASM;
        if self.tx.iter().filter(|t| t.used && t.pid == pid).count() >= TX_PER_PROC {
            return Err(err::EBUSY);
        }
        let slot = self.tx.iter().position(|t| !t.used).ok_or(err::EBUSY)?;
        // a zeroed service starts at 0: ids are never 0
        let id = self.next_id.max(1);
        self.next_id = id.wrapping_add(1).max(1);
        let cost = self.cost(a.total);
        if u64::from(cost) > self.allowance(pid).free_us {
            // answered as the C6 would, which every app already reads
            self.remember(Status::new(pid, id, TxState::Refused(Refusal::Airtime)));
            return Ok(Reply::TxQueued { id });
        }
        let charge = self.air.charge(pid, cost);
        self.tx[slot] = TxOut { used: true, id, pid, prio: a.prio, len: a.total, data: a.data };
        self.remember(Status { charge, ..Status::new(pid, id, TxState::Pending) });
        Ok(Reply::TxQueued { id })
    }

    // ---- airtime per app (#974) ----

    /// The kernel's clock, at every access: the accounts' hour moves with it, link or no link.
    pub fn set_clock(&mut self, now_ms: u32) {
        self.air.tick(now_ms);
    }

    /// Connection `conn` of process `pid` holds `cap::LORA`; `name` is its app's as the launch booked it, when it did.
    pub fn sender(&mut self, conn: u8, pid: u32, name: Option<&str>) {
        self.air.sender(conn, pid, name);
    }

    /// A frame's time on air at the preset in force (every C6 session starts at the default).
    fn cost(&self, len: u8) -> u32 {
        let d = lichen_link::lora::RadioParams::DEFAULT;
        let default = Params { freq_khz: d.freq_khz, bw_hz: d.bw_hz, sf: d.sf, cr: d.cr, tx_dbm: d.tx_dbm };
        cost_us(len, &self.params_known().unwrap_or(default))
    }

    /// The C6's figures less what is queued or on its way.
    fn meter(&self) -> Meter {
        let waiting = self.statuses.iter().filter(|s| s.used && s.state() == TxState::Pending);
        let pending: u64 = waiting.map(|s| u64::from(s.charge.us)).sum();
        let (used, left) = (u64::from(self.info.used_ms) * 1000, u64::from(self.info.left_ms) * 1000);
        Meter { left_us: left.saturating_sub(pending), budget_us: used + left, used_us: used }
    }

    fn allowance(&self, pid: u32) -> Allowance {
        self.air.allowance(pid, self.meter())
    }

    fn budget(&self, pid: u32, len: u8) -> Result<Reply<'static>, isize> {
        self.ready()?;
        let a = self.allowance(pid);
        let wait = self.air.wait_s(pid, self.meter(), u64::from(self.cost(len)));
        let ms = |us: u64| u32::try_from(us / 1000).unwrap_or(u32::MAX);
        Ok(Reply::Budget(Budget {
            share_ms: ms(a.share_us),
            used_ms: ms(a.used_us),
            free_ms: ms(a.free_us),
            wait_s: wait.unwrap_or(u16::MAX),
        }))
    }

    fn rx_frame(&self, after: u32, off: u8) -> Result<Reply<'_>, isize> {
        // the first frame heard after `after`, by wrapping order
        let f = (0..self.rx_count)
            .map(|i| &self.rx[(self.rx_head + i) % RXQ])
            .find(|f| f.seq.wrapping_sub(after).wrapping_sub(1) < u32::MAX / 2)
            .ok_or(err::EAGAIN)?;
        let (len, off) = (usize::from(f.len), usize::from(off));
        if off >= len {
            return Err(err::EINVAL);
        }
        let end = len.min(off + CHUNK);
        let lost = f.seq.wrapping_sub(after).wrapping_sub(1);
        Ok(Reply::Frame {
            seq: f.seq,
            lost,
            rssi_dbm: f.rssi_dbm,
            snr_q4: f.snr_q4,
            total: f.len,
            off: off as u8,
            part: &f.data[off..end],
        })
    }
}

/// The router's side: decode, then `handle` with the connection's kernel-attested caps (`ConnInfo.caps`), then encode. A request
/// never reaches `handle` except through the decoder, which bounds every part's offset and length against its total.
impl Services for LoraSvc {
    fn exists(&self, service: u16) -> bool {
        service == id::LORA
    }

    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        let Some(msg) = buf.get(..len) else { return SvcOut::Fail(err::EINVAL) };
        let (h, req) = match decode::<Request>(msg) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        // listening needs no capability, so any well-formed request holds the service
        self.hold(c.conn);
        if c.caps & cap::LORA != 0 {
            self.air.sender(c.conn, c.pid, None);
        }
        let rep = match self.handle(c.pid, c.caps, &req) {
            Ok(r) => r,
            Err(e) => return SvcOut::Fail(e),
        };
        match encode_at(&rep, h.version, h.txn, buf) {
            Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            Err(_) => SvcOut::Fail(err::EINVAL),
        }
    }

    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, c: &ConnInfo) {
        self.release(c.pid);
        self.drop_hold(c.conn);
    }

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}

#[cfg(test)]
mod tests;
