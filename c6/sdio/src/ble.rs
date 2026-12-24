//! Bluetooth on the C6 (#873, feature `ble`): when the controller runs, and what of the host's HCI reaches it. Pure state,
//! host-tested; the radio thread carries out [`BlePath::take`] and moves packets with [`BlePath::take_cmd`] and
//! [`BlePath::from_controller`].
//!
//! **On only for a live host that asked in this session.** The end of the session, a lost host and a QUIESCE end the wish at
//! once. A controller that runs or starts then belongs to nobody: it is stopped, and a wish of a later session waits for that
//! and gets a new controller, never what the old one was told.
//!
//! **The policy is enforced here**, against a hostile host: a command reaches the controller only when it is on the list
//! ([`params_len`]) with exactly its length. Nothing on the list transmits or listens; everything else is answered "command
//! disallowed". ACL data is dropped: without a connection there is nobody to send it to.
//!
//! **One command at a time.** The controller's library halts the chip when commands find it without a buffer. The host has one
//! credit on this channel, and it goes back with the answer to its command (or when the controller stops).
use crate::attempt::{JOIN_LIMIT_MS, SCAN_LIMIT_MS};
use crate::fifo::Fifo;
use crate::stats::Stats;
use lichen_link::BtState;
use lichen_link::hci::{self, Answer, Packet, event, opcode};
use lichen_link::msg::{BT_ANSWER_MS, bt_refusal};

/// The longest command on the list: indicator, opcode, length, an event mask.
pub const CMD_MAX: usize = 4 + MASK_LEN;
/// The longest event: indicator, code, length, parameters.
pub const EVENT_MAX: usize = 3 + hci::EVENT_PARAMS_MAX;
/// Events waiting for the host; the last place is kept for the answer to its command.
pub const EVENTS: usize = 4;
const MASK_LEN: usize = 8;

const READ_LOCAL_FEATURES: u16 = 0x1003;
const READ_BD_ADDR: u16 = 0x1009;
const LE_READ_BUFFER_SIZE: u16 = 0x2002;
const LE_READ_LOCAL_FEATURES: u16 = 0x2003;

/// HCI error codes of the C6's own refusals (Core Vol 1, Part F).
pub const DISALLOWED: u8 = 0x0C;
pub const BAD_PARAMS: u8 = 0x12;

/// The commands a host may give, and the length of their parameters.
pub fn params_len(op: u16) -> Option<usize> {
    match op {
        opcode::RESET
        | opcode::READ_LOCAL_VERSION
        | READ_LOCAL_FEATURES
        | READ_BD_ADDR
        | LE_READ_BUFFER_SIZE
        | LE_READ_LOCAL_FEATURES => Some(0),
        opcode::SET_EVENT_MASK | opcode::LE_SET_EVENT_MASK => Some(MASK_LEN),
        _ => None,
    }
}

/// What the radio thread is to do now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Do {
    /// Start the controller, then say [`BlePath::started`] or [`BlePath::failed`].
    Start,
    /// Drop the controller, then say [`BlePath::stopped`].
    Stop,
}

/// Between the end of a controller and the next start, so that a host that keeps switching does not hold up the radio thread,
/// which serves Wi-Fi too. A stop never waits.
pub const START_PAUSE_MS: u32 = 1_000;
/// A start waits for the join or the scan that runs, and for the pause; the host waits no longer than this.
const _: () = assert!(JOIN_LIMIT_MS + START_PAUSE_MS < BT_ANSWER_MS && SCAN_LIMIT_MS + START_PAUSE_MS < BT_ANSWER_MS);

/// The controller, as the radio thread last said.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctrl {
    Off,
    Starting,
    On,
}

/// A command for the controller, with its indicator.
#[derive(Clone, Copy)]
pub struct Cmd {
    opcode: u16,
    len: u8,
    data: [u8; CMD_MAX],
}

impl Cmd {
    pub fn packet(&self) -> &[u8] {
        self.data.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

#[derive(Clone, Copy)]
struct Ev {
    /// The host's credit goes back with it.
    answers: bool,
    len: u16,
    data: [u8; EVENT_MAX],
}

/// Counters for the log; they do not start again with a session.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Counts {
    /// Commands the controller got, events the host was sent.
    pub cmds: u32,
    pub events: u32,
    /// Commands not on the list or with a wrong length.
    pub refused: u32,
    /// ACL packets from the host.
    pub acl: u32,
    /// Packets that came while the controller was off.
    pub off: u32,
    /// Bodies that did not parse, from either side.
    pub bad: u32,
    /// Answers to no command in flight, and events without room.
    pub unasked: u32,
    pub lost: u32,
}

pub struct BlePath {
    ctrl: Ctrl,
    /// When the radio thread was last given something to do.
    did_ms: Option<u32>,
    /// The host of this session wants it on.
    wanted: bool,
    /// The controller that runs or starts was asked for by a wish that is over.
    void: bool,
    /// A QUIESCE came in this session: the host is about to reset the C6.
    closed: bool,
    /// This session has used the switch, so it is told when the controller stops.
    told: bool,
    report: Option<BtState>,
    cmd: Option<Cmd>,
    /// The command the controller has not answered.
    flight: Option<u16>,
    /// The host's credit is here; and it is to go back now.
    held: bool,
    due: bool,
    out: Fifo<Ev, EVENTS>,
    pub count: Counts,
}

impl BlePath {
    pub const fn new() -> BlePath {
        BlePath {
            ctrl: Ctrl::Off,
            did_ms: None,
            wanted: false,
            void: false,
            closed: false,
            told: false,
            report: None,
            cmd: None,
            flight: None,
            held: false,
            due: false,
            out: Fifo::new(),
            count: Counts { cmds: 0, events: 0, refused: 0, acl: 0, off: 0, bad: 0, unasked: 0, lost: 0 },
        }
    }

    // ---- the host's side ----

    /// The host's switch.
    pub fn set(&mut self, on: bool) {
        self.told = true;
        if !on {
            self.off();
            self.report = (self.ctrl == Ctrl::Off).then_some(BtState::Off);
        } else if self.closed {
            self.report = Some(BtState::Refused(bt_refusal::NO_LIVE_HOST));
        } else {
            self.wanted = true;
            self.report = self.runs().then_some(BtState::On);
        }
    }

    /// Nobody wants the controller any more, and nothing of the host's is still to reach it.
    fn off(&mut self) {
        self.wanted = false;
        self.void = self.ctrl != Ctrl::Off;
        self.report = None;
        self.cmd = None;
        self.flight = None;
        self.out.clear();
        if self.held {
            self.give_back();
        }
    }

    /// The session is over or its host is gone.
    pub fn session_reset(&mut self) {
        self.off();
        self.closed = false;
        self.told = false;
        // credits are counted anew in every session
        self.due = false;
    }

    /// A QUIESCE: off now, and off until the next session.
    pub fn switch_off(&mut self) {
        self.off();
        self.closed = true;
    }

    /// The controller is stopped and nothing starts one.
    pub fn is_quiet(&self) -> bool {
        self.ctrl == Ctrl::Off && !self.wanted
    }

    /// The host's packets are for this controller.
    fn runs(&self) -> bool {
        self.ctrl == Ctrl::On && self.wanted && !self.void
    }

    /// The state changed: what the host is to be told.
    pub fn take_report(&mut self) -> Option<BtState> {
        self.report.take()
    }

    fn give_back(&mut self) {
        self.held = false;
        self.due = true;
    }

    /// The host's credit goes back now.
    pub fn take_credit(&mut self) -> bool {
        core::mem::take(&mut self.due)
    }

    /// One body from the host. It took the credit, so there is no other one until that is given back.
    pub fn from_host(&mut self, body: &[u8]) {
        if self.held {
            // unreachable: the link takes no frame without a credit
            Stats::bump(&mut self.count.bad);
            return;
        }
        self.held = true;
        let answered = if self.runs() { self.packet(body) } else { drop_one(&mut self.count.off) };
        if !answered {
            self.give_back();
        }
    }

    /// True when an answer follows, and the credit with it.
    fn packet(&mut self, body: &[u8]) -> bool {
        match hci::decode(body) {
            Ok(Packet::Command { opcode, params }) => {
                let why = match params_len(opcode) {
                    None => DISALLOWED,
                    Some(n) if n != params.len() => BAD_PARAMS,
                    Some(_) => return self.command(opcode, body),
                };
                Stats::bump(&mut self.count.refused);
                let [o0, o1] = opcode.to_le_bytes();
                // Command Status: the reason, one command may follow, which command this is about
                let status = [hci::IND_EVENT, event::COMMAND_STATUS, 4, why, 1, o0, o1];
                self.queue(&status, true)
            }
            Ok(Packet::Acl { .. }) => drop_one(&mut self.count.acl),
            _ => drop_one(&mut self.count.bad),
        }
    }

    fn command(&mut self, opcode: u16, body: &[u8]) -> bool {
        let mut cmd = Cmd { opcode, len: body.len() as u8, data: [0; CMD_MAX] };
        let Some(d) = cmd.data.get_mut(..body.len()) else { return drop_one(&mut self.count.bad) };
        d.copy_from_slice(body);
        self.cmd = Some(cmd);
        true
    }

    /// Room for an answer is always there: the other events leave the last place free, and there is one answer at a time.
    fn queue(&mut self, packet: &[u8], answers: bool) -> bool {
        // built in the queue's own slot: the SDIO thread's stack is small (#897)
        static BLANK: Ev = Ev { answers: false, len: 0, data: [0; EVENT_MAX] };
        let room = answers || self.out.len() < EVENTS.saturating_sub(1);
        let ok = room
            && packet.len() <= EVENT_MAX
            && self.out.push_with(&BLANK, |slot| {
                slot.answers = answers;
                slot.len = packet.len() as u16;
                if let Some(d) = slot.data.get_mut(..packet.len()) {
                    d.copy_from_slice(packet);
                }
            });
        if !ok {
            Stats::bump(&mut self.count.lost);
        }
        ok
    }

    /// The next event for the host; [`BlePath::sent`] consumes it.
    pub fn peek(&self) -> Option<&[u8]> {
        let e = self.out.peek_ref()?;
        e.data.get(..usize::from(e.len))
    }

    pub fn has_output(&self) -> bool {
        !self.out.is_empty()
    }

    /// The event `peek` showed is on its way.
    pub fn sent(&mut self) {
        if let Some(e) = self.out.pop() {
            Stats::bump(&mut self.count.events);
            if e.answers {
                self.give_back();
            }
        }
    }

    // ---- the radio thread's side ----

    /// What to do now. A start is given once, only when the thread `may_start` and [`START_PAUSE_MS`] after the last start or
    /// stop; a stop at once, and again until [`BlePath::stopped`].
    pub fn take(&mut self, may_start: bool, now_ms: u32) -> Option<Do> {
        let paused = self.did_ms.is_none_or(|at| now_ms.wrapping_sub(at) >= START_PAUSE_MS);
        let what = match self.ctrl {
            Ctrl::Off if self.wanted && may_start && paused => {
                self.ctrl = Ctrl::Starting;
                Do::Start
            }
            Ctrl::On if self.void => Do::Stop,
            _ => return None,
        };
        self.did_ms = Some(now_ms);
        Some(what)
    }

    /// The controller runs. When nobody wants it any more, the next [`BlePath::take`] stops it.
    pub fn started(&mut self) {
        self.ctrl = Ctrl::On;
        if self.runs() {
            self.report = Some(BtState::On);
        }
    }

    /// The controller did not start (one of `bt_refusal`), and nothing of it is left. It is not tried again until the host asks.
    pub fn failed(&mut self, why: u8) {
        let void = self.void;
        self.stopped();
        if !void {
            self.wanted = false;
            self.report = Some(BtState::Refused(why));
        }
    }

    /// The controller is gone.
    pub fn stopped(&mut self) {
        self.ctrl = Ctrl::Off;
        self.void = false;
        if !self.wanted && self.told {
            self.report = Some(BtState::Off);
        }
    }

    /// The host's command for the controller.
    pub fn take_cmd(&mut self) -> Option<Cmd> {
        let cmd = self.cmd.take()?;
        self.flight = Some(cmd.opcode);
        Stats::bump(&mut self.count.cmds);
        Some(cmd)
    }

    /// One packet of the controller, with its indicator. The host gets events; an answer only to the command in flight.
    pub fn from_controller(&mut self, packet: &[u8]) {
        if !self.runs() {
            // the last words of a controller that is about to be stopped
            return;
        }
        let Ok(Packet::Event { code, params }) = hci::decode(packet) else {
            return Stats::bump(&mut self.count.bad);
        };
        // for opcode 0 it answers no command: it only tells the host how many it may send
        if matches!((code, params), (event::COMMAND_COMPLETE, [_, 0, 0]) | (event::COMMAND_STATUS, [0, _, 0, 0])) {
            let _ = self.queue(packet, false);
            return;
        }
        match hci::answer(code, params) {
            Err(_) => Stats::bump(&mut self.count.bad),
            Ok(None) => {
                let _ = self.queue(packet, false);
            }
            Ok(Some(Answer::Complete { opcode, .. } | Answer::Status { opcode, .. })) => {
                if self.flight == Some(opcode) {
                    self.flight = None;
                    let _ = self.queue(packet, true);
                } else {
                    Stats::bump(&mut self.count.unasked);
                }
            }
        }
    }
}

fn drop_one(n: &mut u32) -> bool {
    Stats::bump(n);
    false
}

impl Default for BlePath {
    fn default() -> Self {
        BlePath::new()
    }
}
