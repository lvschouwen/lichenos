//! A hostile host and Bluetooth (#873): the controller runs only while a live host asks, and it is never given anything that
//! transmits, more than one command at a time, or a command of an earlier session.
use super::*;
use crate::ble::{BAD_PARAMS, DISALLOWED, Do, EVENT_MAX, EVENTS, START_PAUSE_MS};
use lichen_link::hci::{self, event, opcode};
use lichen_link::msg::bt_refusal;

/// What the controller may ever be told, kept apart from the list in `ble.rs`: opcode and parameter length.
pub const HARMLESS: [(u16, usize); 8] =
    [(0x0C03, 0), (0x1001, 0), (0x1003, 0), (0x1009, 0), (0x2002, 0), (0x2003, 0), (0x0C01, 8), (0x2001, 8)];

/// A controller that runs.
struct Controller {
    /// The session (its count) it was started in.
    session: u32,
    /// The command it has not answered.
    busy: Option<u16>,
}

/// The radio thread's Bluetooth part as the engine sees it, with a controller that would halt the chip where the real one
/// does: at a second command before the first is answered, and at a second start.
#[derive(Default)]
pub struct Thread {
    on: Option<Controller>,
    pub starts: u32,
    pub cmds: u32,
    /// There is no memory for a start.
    pub no_memory: bool,
    /// The controller does not answer.
    pub mute: bool,
}

impl Thread {
    pub fn on(&self) -> bool {
        self.on.is_some()
    }

    pub fn step(&mut self, s: &mut Sim) {
        while let Some(what) = s.eng.ble.take(true, s.now) {
            match what {
                Do::Start if self.no_memory => s.eng.ble.failed(bt_refusal::NO_MEMORY),
                Do::Start => {
                    assert!(self.on.is_none(), "a second controller");
                    self.on = Some(Controller { session: s.eng.stats.up, busy: None });
                    self.starts += 1;
                    s.eng.ble.started();
                }
                Do::Stop => {
                    self.on = None;
                    s.eng.ble.stopped();
                }
            }
        }
        if let Some(cmd) = s.eng.ble.take_cmd() {
            self.command(cmd.packet(), s.eng.stats.up);
        }
        if let Some(c) = &mut self.on
            && !self.mute
            && let Some(op) = c.busy.take()
        {
            s.eng.ble.from_controller(&complete(op, &[0]));
        }
        s.pump();
    }

    fn command(&mut self, packet: &[u8], session: u32) {
        let c = self.on.as_mut().expect("a command and no controller");
        assert_eq!(c.session, session, "a command for the controller of another session");
        let Ok(hci::Packet::Command { opcode, params }) = hci::decode(packet) else { panic!("{packet:?}") };
        assert!(HARMLESS.contains(&(opcode, params.len())), "{opcode:#06x} with {} B", params.len());
        assert_eq!(c.busy.replace(opcode), None, "a second command before the answer to the first");
        self.cmds += 1;
    }
}

fn event(code: u8, params: &[u8]) -> Vec<u8> {
    let mut b = [0u8; EVENT_MAX];
    let n = hci::encode_event(code, params, &mut b).unwrap();
    b[..n].to_vec()
}

fn complete(op: u16, ret: &[u8]) -> Vec<u8> {
    let [o0, o1] = op.to_le_bytes();
    event(event::COMMAND_COMPLETE, &[&[1, o0, o1], ret].concat())
}

fn refused(op: u16, why: u8) -> Vec<u8> {
    let [o0, o1] = op.to_le_bytes();
    event(event::COMMAND_STATUS, &[why, 1, o0, o1])
}

pub fn command(op: u16, params: &[u8]) -> Vec<u8> {
    let mut b = [0u8; 4 + 255];
    let n = hci::encode_command(op, params, &mut b).unwrap();
    b[..n].to_vec()
}

const RESET: &[u8] = &[1, 0x03, 0x0C, 0];

impl Bench {
    fn bt(&mut self, on: bool) {
        self.s.send_ctl(Control::BtSet { on });
        self.s.pump();
    }

    fn hci(&mut self, body: &[u8]) -> bool {
        let sent = self.s.send(Channel::Hci, body).is_ok();
        self.s.pump();
        sent
    }

    /// Asked for, started, and told so.
    fn bt_on() -> Bench {
        let mut b = Bench::up();
        b.bt(true);
        b.run(100, true);
        assert_eq!(b.said(), [Got::Ctl(Control::BtState(BtState::On))]);
        b
    }

    /// What the device said about Bluetooth since the last call.
    fn said(&mut self) -> Vec<Got> {
        let of_bt = |g: &Got| matches!(g, Got::Ctl(Control::BtState(_)) | Got::Data(Channel::Hci, _));
        self.s.take().into_iter().filter(of_bt).collect()
    }
}

fn state(s: BtState) -> Got {
    Got::Ctl(Control::BtState(s))
}

fn sent(b: Vec<u8>) -> Got {
    Got::Data(Channel::Hci, b)
}

#[test]
fn it_is_off_until_the_host_asks_and_off_again_when_it_says_so() {
    let mut b = Bench::up();
    assert!(b.hci(RESET), "the channel is there");
    b.run(1000, true);
    assert_eq!((b.r.bt.starts, b.s.eng.ble.count.off, b.said()), (0, 1, vec![]));
    for i in 1..=10 {
        b.bt(true);
        b.run(START_PAUSE_MS, true);
        assert_eq!(b.said(), [state(BtState::On)]);
        assert!(b.hci(RESET), "round {i}: the credit came back");
        b.run(100, true);
        assert_eq!(b.said(), [sent(complete(opcode::RESET, &[0]))]);
        b.bt(false);
        b.run(100, true);
        assert_eq!((b.said(), b.r.bt.on(), b.r.bt.starts), (vec![state(BtState::Off)], false, i));
    }
    b.bt(false);
    assert_eq!(b.said(), [state(BtState::Off)], "off is off");
}

#[test]
fn everything_that_transmits_or_listens_is_refused() {
    let mut b = Bench::bt_on();
    for op in 0..=u16::MAX {
        if HARMLESS.iter().any(|(o, _)| *o == op) {
            continue;
        }
        b.s.eng.ble.from_host(&command(op, &[1]));
        assert_eq!(b.s.eng.ble.peek(), Some(&refused(op, DISALLOWED)[..]), "{op:#06x}");
        b.s.eng.ble.sent();
    }
    assert_eq!(b.r.bt.cmds, 0);
    assert_eq!(b.s.eng.ble.count.refused, 0x1_0000 - 8);
    // and over the link, the answer carries the credit back
    for op in [opcode::LE_SET_ADV_ENABLE, 0x200C, 0x2042, 0x200D, 0x201E, 0x1009, 0xFC00] {
        assert!(b.hci(&command(op, &[1])));
        b.run(50, true);
        let why = if op == 0x1009 { BAD_PARAMS } else { DISALLOWED };
        assert_eq!(b.said(), [sent(refused(op, why))]);
    }
}

#[test]
fn a_length_that_is_not_the_commands_own_never_reaches_the_controller() {
    let mut b = Bench::bt_on();
    for (op, right) in HARMLESS {
        for n in 0..=255 {
            b.s.eng.ble.from_host(&command(op, &vec![0xFF; n]));
            if n == right {
                b.r.bt.step(&mut b.s);
            } else {
                assert_eq!(b.s.eng.ble.peek(), Some(&refused(op, BAD_PARAMS)[..]));
                b.s.eng.ble.sent();
            }
        }
    }
    assert_eq!(b.r.bt.cmds, HARMLESS.len() as u32);
}

#[test]
fn a_packet_that_is_no_command_costs_nothing_but_a_count() {
    let mut b = Bench::bt_on();
    let long = [&[1u8, 3, 12, 255][..], &[0; 255]].concat();
    let acl = [&[2u8, 0, 0, 251, 0][..], &[0; 251]].concat();
    let bad: [&[u8]; 9] =
        [&[1], &[0], &[1, 3, 12, 1], &[1, 3, 12, 0, 0], &[3, 0, 0, 0], &[4, 0x10, 1, 0], &[255; 1400], &acl, &long];
    for p in bad {
        assert!(b.hci(p), "the credit of the one before is back: {p:?}");
        b.run(50, true);
    }
    assert_eq!(b.said(), [sent(refused(opcode::RESET, BAD_PARAMS))], "only the one that is a command is answered");
    assert_eq!((b.r.bt.cmds, b.s.eng.ble.count.bad, b.s.eng.ble.count.acl), (0, 7, 1));
}

#[test]
fn the_next_command_waits_for_the_answer_to_the_one_before() {
    let mut b = Bench::bt_on();
    b.r.bt.mute = true;
    assert!(b.hci(RESET));
    b.run(500, true);
    assert!(!b.hci(RESET), "no credit");
    // a host that sends without one is refused by the link: `Fuzz::craft` does that
    b.r.bt.mute = false;
    b.run(50, true);
    assert!(b.hci(RESET));
    b.run(50, true);
    assert_eq!(b.r.bt.cmds, 2);
}

#[test]
fn a_controller_that_does_not_answer_can_be_switched_off_and_on() {
    let mut b = Bench::bt_on();
    b.r.bt.mute = true;
    assert!(b.hci(RESET));
    b.run(500, true);
    b.bt(false);
    b.run(50, true);
    assert_eq!(b.said(), [state(BtState::Off)]);
    b.r.bt.mute = false;
    b.bt(true);
    b.run(START_PAUSE_MS, true);
    assert!(b.hci(RESET));
    b.run(50, true);
    assert_eq!(b.said(), [state(BtState::On), sent(complete(opcode::RESET, &[0]))]);
}

#[test]
fn off_and_on_again_before_the_thread_looks_makes_a_new_controller() {
    let mut b = Bench::bt_on();
    b.bt(false);
    b.bt(true);
    b.run(START_PAUSE_MS + 50, true);
    assert_eq!((b.said(), b.r.bt.starts), (vec![state(BtState::On)], 2));
}

#[test]
fn a_host_that_keeps_switching_gets_one_start_a_pause_and_every_stop_at_once() {
    let mut b = Bench::bt_on();
    let from = b.s.now;
    for i in 0..400 {
        b.bt(i % 2 == 1);
        b.run(50, true);
        assert!(i % 2 == 1 || !b.r.bt.on(), "off is off");
    }
    let most = 1 + b.s.now.wrapping_sub(from) / START_PAUSE_MS;
    assert!((2..=1 + most).contains(&b.r.bt.starts), "{} starts, at most {most}", b.r.bt.starts);
    // and the wish that is left is served
    b.run(START_PAUSE_MS + 50, true);
    assert!(b.r.bt.on());
}

#[test]
fn without_memory_the_host_is_told_and_nothing_is_tried_again() {
    let mut b = Bench::up();
    b.r.bt.no_memory = true;
    b.bt(true);
    b.run(1000, true);
    assert_eq!(b.said(), [state(BtState::Refused(bt_refusal::NO_MEMORY))]);
    b.r.bt.no_memory = false;
    b.run(1000, true);
    assert_eq!((b.said(), b.r.bt.starts), (vec![], 0));
    b.bt(true);
    b.run(50, true);
    assert_eq!(b.said(), [state(BtState::On)]);
}

// ---- the host is gone, or another one is there ----

#[test]
fn it_ends_with_its_session_at_once_and_with_a_silent_host() {
    let mut b = Bench::bt_on();
    b.resync();
    b.run(50, false);
    assert!(!b.r.bt.on(), "no 5 s as for the station: a new host has nothing to go on with");
    let mut b = Bench::bt_on();
    b.s.hello();
    b.run(50, true);
    assert!(!b.r.bt.on());
    assert_eq!(b.said(), [], "the new session has not asked");
    let mut b = Bench::bt_on();
    b.run(LOSS_MS + 100, false);
    assert!(!b.r.bt.on());
}

#[test]
fn nothing_of_a_session_reaches_the_controller_of_the_next() {
    let mut b = Bench::bt_on();
    // a command and an event that nobody has taken
    b.s.eng.ble.from_host(RESET);
    b.s.eng.ble.from_controller(&event(0xFF, &[1]));
    b.s.hello();
    b.bt(true);
    b.run(START_PAUSE_MS + 50, true);
    assert_eq!((b.said(), b.r.bt.starts, b.r.bt.cmds), (vec![state(BtState::On)], 2, 0));
    assert!(b.hci(RESET), "and the new session has its credit");
}

#[test]
fn a_start_that_ends_after_its_host_is_gone_is_undone() {
    let mut b = Bench::up();
    b.bt(true);
    assert_eq!(b.s.eng.ble.take(false, 0), None, "Wi-Fi is busy");
    assert_eq!(b.s.eng.ble.take(true, 0), Some(Do::Start));
    b.resync();
    b.s.eng.ble.started();
    assert_eq!(b.s.eng.ble.take(true, 1), Some(Do::Stop), "a stop does not wait");
    b.s.eng.ble.stopped();
    assert_eq!(b.s.eng.ble.take(true, START_PAUSE_MS + 1), None);
}

#[test]
fn a_quiesce_is_acked_when_the_controller_is_gone_and_refuses_a_new_start() {
    let mut b = Bench::bt_on();
    b.s.send_ctl(Control::Quiesce { reason: QuiesceReason::Reset, token: 5 });
    for _ in 0..20 {
        b.s.now += 50;
        b.s.pump();
    }
    assert!(!b.acked(5), "it still runs");
    b.run(50, true);
    assert!(b.acked(5) && !b.r.bt.on());
    b.bt(true);
    b.run(50, true);
    assert_eq!(b.said(), [state(BtState::Refused(bt_refusal::NO_LIVE_HOST))]);
    assert!(!b.r.bt.on());
    b.s.hello();
    b.bt(true);
    b.run(START_PAUSE_MS, true);
    assert!(b.r.bt.on());
}

// ---- the controller's side ----

#[test]
fn a_flood_of_events_leaves_room_for_the_answer() {
    let mut b = Bench::bt_on();
    b.s.eng.ble.from_host(RESET);
    let cmd = b.s.eng.ble.take_cmd().unwrap();
    assert_eq!(cmd.packet(), RESET);
    let noise = event(0xFF, &[0xAA; 255]);
    for _ in 0..100 {
        b.s.eng.ble.from_controller(&noise);
    }
    b.s.eng.ble.from_controller(&complete(opcode::RESET, &[0]));
    b.run(50, true);
    let got = b.said();
    assert_eq!(got.len(), EVENTS);
    assert_eq!(got.last(), Some(&sent(complete(opcode::RESET, &[0]))));
    assert_eq!(b.s.eng.ble.count.lost, 100 - (EVENTS as u32 - 1));
}

#[test]
fn an_answer_to_no_command_and_bytes_that_are_no_event_stop_at_the_c6() {
    let mut b = Bench::bt_on();
    assert!(b.hci(RESET));
    assert!(b.s.eng.ble.take_cmd().is_some());
    let ble = &mut b.s.eng.ble;
    ble.from_controller(&complete(opcode::READ_LOCAL_VERSION, &[0]));
    ble.from_controller(&complete(0, &[]));
    ble.from_controller(&refused(0, 0));
    ble.from_controller(&[]);
    ble.from_controller(&[4, 0x0E, 9, 1]);
    ble.from_controller(&event(event::COMMAND_COMPLETE, &[1]));
    ble.from_controller(&[2, 0, 0, 1, 0, 9]);
    ble.from_controller(&complete(opcode::RESET, &[0]));
    ble.from_controller(&complete(opcode::RESET, &[0]));
    assert_eq!((ble.count.unasked, ble.count.bad), (2, 4));
    b.run(50, true);
    // opcode 0 is no answer: it gives the host command credits
    assert_eq!(b.said(), [sent(complete(0, &[])), sent(refused(0, 0)), sent(complete(opcode::RESET, &[0]))]);
}
